package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"
)

const storeCatalogSchemaVersion = 1

type storeCatalog struct {
	SchemaVersion int                `json:"schemaVersion"`
	UpdatedAt     string             `json:"updatedAt"`
	Plugins       []storePluginEntry `json:"plugins"`
}

type storePluginEntry struct {
	ID          string               `json:"id"`
	Name        string               `json:"name"`
	Description string               `json:"description"`
	Homepage    string               `json:"homepage,omitempty"`
	Versions    []storePluginVersion `json:"versions"`
}

type storePluginVersion struct {
	Version                string                 `json:"version"`
	PublishedAt            string                 `json:"publishedAt"`
	SchedulerCompatibility string                 `json:"schedulerCompatibility"`
	ProtocolVersion        int                    `json:"protocolVersion"`
	Capabilities           map[string]any         `json:"capabilities"`
	UpstreamCompatibility  *upstreamCompatibility `json:"upstreamCompatibility,omitempty"`
	Artifacts              []storeArtifact        `json:"artifacts"`
}

type storeArtifact struct {
	OS        string `json:"os"`
	Arch      string `json:"arch"`
	URL       string `json:"url"`
	SHA256    string `json:"sha256"`
	SizeBytes uint64 `json:"sizeBytes"`
}

type parsedSemver struct {
	major int
	minor int
	patch int
	pre   string
}

func buildStoreIndex(crates []pluginCrate, artifactsDir, indexPath, repoSlug string, force bool) error {
	if strings.TrimSpace(repoSlug) == "" || !strings.Contains(repoSlug, "/") {
		return fmt.Errorf("invalid --repo value %q (expected owner/repo)", repoSlug)
	}
	nowUTC := time.Now().UTC().Format(time.RFC3339)

	catalog, err := loadExistingCatalog(indexPath)
	if err != nil {
		return err
	}
	entryMap := make(map[string]storePluginEntry, len(catalog.Plugins))
	for _, entry := range catalog.Plugins {
		entryMap[entry.ID] = entry
	}

	for _, crate := range crates {
		artifacts, checksumLines, err := collectPluginArtifacts(crate, artifactsDir, repoSlug)
		if err != nil {
			return fmt.Errorf("plugin %s: %w", crate.Manifest.ID, err)
		}
		sumsPath := filepath.Join(artifactsDir, fmt.Sprintf("%s-v%s-SHA256SUMS.txt", crate.Manifest.ID, crate.Manifest.Version))
		if err := os.WriteFile(sumsPath, []byte(strings.Join(checksumLines, "\n")+"\n"), 0o644); err != nil {
			return fmt.Errorf("write %s: %w", sumsPath, err)
		}

		versionEntry := storePluginVersion{
			Version:                crate.Manifest.Version,
			PublishedAt:            nowUTC,
			SchedulerCompatibility: crate.Manifest.SchedulerCompatibility,
			ProtocolVersion:        crate.Manifest.ProtocolVersion,
			Capabilities:           nonNilCapabilities(crate.Manifest.Capabilities),
			UpstreamCompatibility:  crate.Manifest.UpstreamCompatibility,
			Artifacts:              artifacts,
		}

		existing := entryMap[crate.Manifest.ID]
		mergedVersions, err := mergePluginVersion(existing.Versions, versionEntry, force)
		if err != nil {
			return fmt.Errorf("plugin %s: %w", crate.Manifest.ID, err)
		}
		entryMap[crate.Manifest.ID] = storePluginEntry{
			ID:          crate.Manifest.ID,
			Name:        crate.Manifest.Name,
			Description: crate.Manifest.Description,
			Homepage:    fmt.Sprintf("https://github.com/%s/tree/main/plugins/%s", repoSlug, crate.Name),
			Versions:    mergedVersions,
		}
	}

	outPlugins := make([]storePluginEntry, 0, len(entryMap))
	for _, entry := range entryMap {
		outPlugins = append(outPlugins, entry)
	}
	sort.Slice(outPlugins, func(i, j int) bool { return outPlugins[i].ID < outPlugins[j].ID })

	outCatalog := storeCatalog{
		SchemaVersion: storeCatalogSchemaVersion,
		UpdatedAt:     nowUTC,
		Plugins:       outPlugins,
	}
	return writeCatalogFile(indexPath, outCatalog)
}

func loadExistingCatalog(indexPath string) (storeCatalog, error) {
	raw, err := os.ReadFile(indexPath)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return storeCatalog{SchemaVersion: storeCatalogSchemaVersion}, nil
		}
		return storeCatalog{}, fmt.Errorf("read existing index %s: %w", indexPath, err)
	}
	var cat storeCatalog
	if err := json.Unmarshal(raw, &cat); err != nil {
		return storeCatalog{}, fmt.Errorf("parse existing index %s: %w", indexPath, err)
	}
	if cat.SchemaVersion != storeCatalogSchemaVersion {
		return storeCatalog{}, fmt.Errorf("unsupported existing index schemaVersion %d", cat.SchemaVersion)
	}
	return cat, nil
}

type discoveredArtifact struct {
	OS        string
	Arch      string
	FileName  string
	AbsPath   string
	SHA256    string
	SizeBytes uint64
}

func collectPluginArchiveFiles(crate pluginCrate, artifactsDir string) ([]discoveredArtifact, error) {
	absArtDir, err := filepath.Abs(artifactsDir)
	if err != nil {
		return nil, fmt.Errorf("resolve artifacts dir %s: %w", artifactsDir, err)
	}
	entries, err := os.ReadDir(absArtDir)
	if err != nil {
		return nil, fmt.Errorf("read artifacts dir %s: %w", absArtDir, err)
	}
	prefix := fmt.Sprintf("%s-%s-", crate.Manifest.ID, crate.Manifest.Version)

	var found []discoveredArtifact
	for _, entry := range entries {
		if entry.IsDir() {
			continue
		}
		name := entry.Name()
		if !strings.HasPrefix(name, prefix) || !strings.HasSuffix(name, ".zip") {
			continue
		}
		targetPart := strings.TrimSuffix(strings.TrimPrefix(name, prefix), ".zip")
		osName, archName, ok := strings.Cut(targetPart, "-")
		if !ok || osName == "" || archName == "" {
			return nil, fmt.Errorf("cannot parse os-arch from archive name %q", name)
		}
		fullPath := filepath.Join(absArtDir, name)
		info, err := os.Stat(fullPath)
		if err != nil {
			return nil, err
		}
		if info.Size() <= 0 {
			return nil, fmt.Errorf("empty archive %s", name)
		}
		sum, err := sha256File(fullPath)
		if err != nil {
			return nil, err
		}
		found = append(found, discoveredArtifact{
			OS:        osName,
			Arch:      archName,
			FileName:  name,
			AbsPath:   fullPath,
			SHA256:    sum,
			SizeBytes: uint64(info.Size()),
		})
	}
	if len(found) == 0 {
		return nil, fmt.Errorf("no packaged ZIP artifacts found matching %s*.zip in %s", prefix, absArtDir)
	}
	sort.Slice(found, func(i, j int) bool {
		if found[i].OS != found[j].OS {
			return found[i].OS < found[j].OS
		}
		return found[i].Arch < found[j].Arch
	})
	return found, nil
}

func collectPluginArtifacts(crate pluginCrate, artifactsDir, repoSlug string) ([]storeArtifact, []string, error) {
	found, err := collectPluginArchiveFiles(crate, artifactsDir)
	if err != nil {
		return nil, nil, err
	}
	tag := fmt.Sprintf("%s-v%s", crate.Manifest.ID, crate.Manifest.Version)
	artifacts := make([]storeArtifact, 0, len(found))
	checksumLines := make([]string, 0, len(found))
	for _, item := range found {
		artifacts = append(artifacts, storeArtifact{
			OS:        item.OS,
			Arch:      item.Arch,
			URL:       fmt.Sprintf("https://github.com/%s/releases/download/%s/%s", repoSlug, tag, item.FileName),
			SHA256:    item.SHA256,
			SizeBytes: item.SizeBytes,
		})
		checksumLines = append(checksumLines, fmt.Sprintf("%s  %s", item.SHA256, item.FileName))
	}
	return artifacts, checksumLines, nil
}

func mergePluginVersion(existing []storePluginVersion, incoming storePluginVersion, force bool) ([]storePluginVersion, error) {
	newSemver, err := parseSemver(incoming.Version)
	if err != nil {
		return nil, fmt.Errorf("invalid incoming version %q: %w", incoming.Version, err)
	}
	out := make([]storePluginVersion, 0, len(existing)+1)
	replaced := false
	for _, v := range existing {
		oldSemver, err := parseSemver(v.Version)
		if err != nil {
			return nil, fmt.Errorf("invalid existing version %q: %w", v.Version, err)
		}
		cmp := compareSemver(newSemver, oldSemver)
		if cmp == 0 {
			if !force {
				return nil, fmt.Errorf("version %s already exists in index (pass --force to overwrite)", incoming.Version)
			}
			out = append(out, incoming)
			replaced = true
			continue
		}
		if cmp < 0 && !force {
			return nil, fmt.Errorf("version %s is older than existing published version %s", incoming.Version, v.Version)
		}
		out = append(out, v)
	}
	if !replaced {
		out = append(out, incoming)
	}
	sort.Slice(out, func(i, j int) bool {
		a, _ := parseSemver(out[i].Version)
		b, _ := parseSemver(out[j].Version)
		return compareSemver(a, b) < 0
	})
	return out, nil
}

func parseSemver(raw string) (parsedSemver, error) {
	core, pre, _ := strings.Cut(strings.TrimSpace(raw), "-")
	parts := strings.Split(core, ".")
	if len(parts) != 3 {
		return parsedSemver{}, fmt.Errorf("expected X.Y.Z semver, got %q", raw)
	}
	major, err := strconv.Atoi(parts[0])
	if err != nil || major < 0 {
		return parsedSemver{}, fmt.Errorf("invalid major in %q", raw)
	}
	minor, err := strconv.Atoi(parts[1])
	if err != nil || minor < 0 {
		return parsedSemver{}, fmt.Errorf("invalid minor in %q", raw)
	}
	patch, err := strconv.Atoi(parts[2])
	if err != nil || patch < 0 {
		return parsedSemver{}, fmt.Errorf("invalid patch in %q", raw)
	}
	return parsedSemver{major: major, minor: minor, patch: patch, pre: pre}, nil
}

func compareSemver(a, b parsedSemver) int {
	if a.major != b.major {
		return cmpInt(a.major, b.major)
	}
	if a.minor != b.minor {
		return cmpInt(a.minor, b.minor)
	}
	if a.patch != b.patch {
		return cmpInt(a.patch, b.patch)
	}
	if a.pre == b.pre {
		return 0
	}
	if a.pre == "" {
		return 1
	}
	if b.pre == "" {
		return -1
	}
	return strings.Compare(a.pre, b.pre)
}

func cmpInt(a, b int) int {
	if a < b {
		return -1
	}
	return 1
}

func nonNilCapabilities(caps map[string]any) map[string]any {
	if caps == nil {
		return map[string]any{}
	}
	return caps
}

func writeCatalogFile(indexPath string, cat storeCatalog) error {
	if err := os.MkdirAll(filepath.Dir(indexPath), 0o755); err != nil {
		return fmt.Errorf("create index parent dir: %w", err)
	}
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", "  ")
	if err := enc.Encode(cat); err != nil {
		return fmt.Errorf("encode catalog JSON: %w", err)
	}
	return os.WriteFile(indexPath, buf.Bytes(), 0o644)
}
