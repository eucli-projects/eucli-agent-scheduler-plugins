package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

type emitSpecsOptions struct {
	ArtifactsDir   string
	SpecsDir       string
	ReleaseRepo    string
	IndexRepo      string
	IndexBranch    string
	IndexFile      string
	RequireTargets []string
}

type layer1IndexTarget struct {
	Mode                 string `json:"mode"`
	Repo                 string `json:"repo"`
	Branch               string `json:"branch"`
	File                 string `json:"file"`
	ArrayField           string `json:"arrayField"`
	IDField              string `json:"idField"`
	VersionsField        string `json:"versionsField"`
	VersionField         string `json:"versionField"`
	SortBy               string `json:"sortBy"`
	TimestampField       string `json:"timestampField"`
	RequireExistingIndex bool   `json:"requireExistingIndex"`
}

type layer1ItemMetaTemplate struct {
	ID          string `json:"id"`
	Name        string `json:"name"`
	Description string `json:"description"`
	Homepage    string `json:"homepage"`
}

type layer1ArtifactTemplate struct {
	OS        string `json:"os"`
	Arch      string `json:"arch"`
	URL       string `json:"url"`
	SHA256    string `json:"sha256"`
	SizeBytes string `json:"sizeBytes"`
}

type layer1EntryTemplate struct {
	Version                string                   `json:"version"`
	PublishedAt            string                   `json:"publishedAt"`
	SchedulerCompatibility string                   `json:"schedulerCompatibility"`
	ProtocolVersion        int                      `json:"protocolVersion"`
	Capabilities           map[string]any           `json:"capabilities"`
	UpstreamCompatibility  *upstreamCompatibility   `json:"upstreamCompatibility,omitempty"`
	Artifacts              []layer1ArtifactTemplate `json:"artifacts"`
}

type layer1PublishSpec struct {
	ReleaseRepo      string                 `json:"releaseRepo"`
	ID               string                 `json:"id"`
	Version          string                 `json:"version"`
	TagTemplate      string                 `json:"tagTemplate"`
	Name             string                 `json:"name"`
	Body             string                 `json:"body"`
	Assets           []string               `json:"assets"`
	Index            layer1IndexTarget      `json:"index"`
	ItemMetaTemplate layer1ItemMetaTemplate `json:"itemMetaTemplate"`
	EntryTemplate    layer1EntryTemplate    `json:"entryTemplate"`
}

func emitReleaseSpecs(crates []pluginCrate, opts emitSpecsOptions) ([]string, error) {
	normalized, err := normalizeEmitSpecsOptions(opts)
	if err != nil {
		return nil, err
	}
	checksumsDir := filepath.Join(normalized.SpecsDir, "checksums")
	if err := os.MkdirAll(checksumsDir, 0o755); err != nil {
		return nil, fmt.Errorf("create specs checksums dir: %w", err)
	}

	emitted := make([]string, 0, len(crates))
	for _, crate := range crates {
		specPath, err := emitSinglePluginSpec(crate, normalized, checksumsDir)
		if err != nil {
			return nil, fmt.Errorf("plugin %s: %w", crate.Manifest.ID, err)
		}
		emitted = append(emitted, specPath)
	}
	return emitted, nil
}

func normalizeEmitSpecsOptions(opts emitSpecsOptions) (emitSpecsOptions, error) {
	if strings.TrimSpace(opts.SpecsDir) == "" {
		return emitSpecsOptions{}, errors.New("--specs-dir is required for emit-specs")
	}
	absSpecsDir, err := filepath.Abs(opts.SpecsDir)
	if err != nil {
		return emitSpecsOptions{}, fmt.Errorf("resolve --specs-dir: %w", err)
	}
	if err := validateRepoSlug(opts.ReleaseRepo, "--repo"); err != nil {
		return emitSpecsOptions{}, err
	}
	indexRepo := strings.TrimSpace(opts.IndexRepo)
	if indexRepo == "" {
		indexRepo = strings.TrimSpace(opts.ReleaseRepo)
	}
	if err := validateRepoSlug(indexRepo, "--index-repo"); err != nil {
		return emitSpecsOptions{}, err
	}
	indexBranch := strings.TrimSpace(opts.IndexBranch)
	if indexBranch == "" {
		indexBranch = "main"
	}
	indexFile, err := normalizeRepoRelativeFile(opts.IndexFile)
	if err != nil {
		return emitSpecsOptions{}, err
	}
	return emitSpecsOptions{
		ArtifactsDir:   opts.ArtifactsDir,
		SpecsDir:       absSpecsDir,
		ReleaseRepo:    strings.TrimSpace(opts.ReleaseRepo),
		IndexRepo:      indexRepo,
		IndexBranch:    indexBranch,
		IndexFile:      indexFile,
		RequireTargets: opts.RequireTargets,
	}, nil
}

func emitSinglePluginSpec(crate pluginCrate, opts emitSpecsOptions, checksumsDir string) (string, error) {
	if err := validateCrateForRelease(crate); err != nil {
		return "", err
	}
	found, err := collectPluginArchiveFiles(crate, opts.ArtifactsDir)
	if err != nil {
		return "", err
	}
	if err := verifyRequiredTargets(found, opts.RequireTargets); err != nil {
		return "", err
	}

	tag := fmt.Sprintf("%s-v%s", crate.Manifest.ID, crate.Manifest.Version)
	sumsPath := filepath.Join(checksumsDir, tag+"-SHA256SUMS.txt")
	checksumLines := make([]string, 0, len(found))
	assetPaths := make([]string, 0, len(found)+1)
	artifactTemplates := make([]layer1ArtifactTemplate, 0, len(found))
	targetLabels := make([]string, 0, len(found))

	for idx, item := range found {
		checksumLines = append(checksumLines, fmt.Sprintf("%s  %s", item.SHA256, item.FileName))
		assetPaths = append(assetPaths, item.AbsPath)
		targetLabels = append(targetLabels, item.OS+"-"+item.Arch)
		artifactTemplates = append(artifactTemplates, layer1ArtifactTemplate{
			OS:        item.OS,
			Arch:      item.Arch,
			URL:       fmt.Sprintf("{{assets[%d].downloadUrl}}", idx),
			SHA256:    fmt.Sprintf("{{assets[%d].sha256}}", idx),
			SizeBytes: fmt.Sprintf("{{assets[%d].sizeBytes}}", idx),
		})
	}
	if err := os.WriteFile(sumsPath, []byte(strings.Join(checksumLines, "\n")+"\n"), 0o644); err != nil {
		return "", fmt.Errorf("write %s: %w", sumsPath, err)
	}
	assetPaths = append(assetPaths, sumsPath)

	spec := layer1PublishSpec{
		ReleaseRepo: opts.ReleaseRepo,
		ID:          crate.Manifest.ID,
		Version:     crate.Manifest.Version,
		TagTemplate: "{id}-v{version}",
		Name:        tag,
		Body:        fmt.Sprintf("Official eucli-agent-scheduler plugin release %s (%s).", tag, strings.Join(targetLabels, ", ")),
		Assets:      assetPaths,
		Index: layer1IndexTarget{
			Mode:                 "aggregate-history",
			Repo:                 opts.IndexRepo,
			Branch:               opts.IndexBranch,
			File:                 opts.IndexFile,
			ArrayField:           "plugins",
			IDField:              "id",
			VersionsField:        "versions",
			VersionField:         "version",
			SortBy:               "id",
			TimestampField:       "updatedAt",
			RequireExistingIndex: false,
		},
		ItemMetaTemplate: layer1ItemMetaTemplate{
			ID:          "{{id}}",
			Name:        crate.Manifest.Name,
			Description: crate.Manifest.Description,
			Homepage:    fmt.Sprintf("{{releaseRepoUrl}}/tree/main/plugins/%s", crate.Name),
		},
		EntryTemplate: layer1EntryTemplate{
			Version:                "{{version}}",
			PublishedAt:            "{{generatedAt}}",
			SchedulerCompatibility: crate.Manifest.SchedulerCompatibility,
			ProtocolVersion:        crate.Manifest.ProtocolVersion,
			Capabilities:           nonNilCapabilities(crate.Manifest.Capabilities),
			UpstreamCompatibility:  crate.Manifest.UpstreamCompatibility,
			Artifacts:              artifactTemplates,
		},
	}

	specPath := filepath.Join(opts.SpecsDir, crate.Manifest.ID+".json")
	if err := writeJSONNoEscape(specPath, spec); err != nil {
		return "", err
	}
	return specPath, nil
}

func validateCrateForRelease(crate pluginCrate) error {
	if err := validateStrictSemver3(crate.Manifest.Version); err != nil {
		return err
	}
	if strings.TrimSpace(crate.Manifest.Name) == "" {
		return errors.New("manifest missing non-empty name")
	}
	if crate.Manifest.ProtocolVersion <= 0 {
		return fmt.Errorf("manifest protocolVersion must be positive, got %d", crate.Manifest.ProtocolVersion)
	}
	if strings.TrimSpace(crate.Manifest.SchedulerCompatibility) == "" {
		return errors.New("manifest missing non-empty schedulerCompatibility")
	}
	return nil
}

func validateStrictSemver3(raw string) error {
	trimmed := strings.TrimSpace(raw)
	parts := strings.Split(trimmed, ".")
	if len(parts) != 3 {
		return fmt.Errorf("version %q must be strict x.y.z SemVer for Layer-1 publishing", raw)
	}
	for _, seg := range parts {
		if seg == "" || (len(seg) > 1 && seg[0] == '0') {
			return fmt.Errorf("version %q must be strict x.y.z SemVer without leading zeroes", raw)
		}
		for i := 0; i < len(seg); i++ {
			if seg[i] < '0' || seg[i] > '9' {
				return fmt.Errorf("version %q must be strict x.y.z SemVer (numeric segments only)", raw)
			}
		}
	}
	return nil
}

func verifyRequiredTargets(found []discoveredArtifact, required []string) error {
	if len(required) == 0 {
		return nil
	}
	present := make(map[string]bool, len(found))
	for _, item := range found {
		present[item.OS+"-"+item.Arch] = true
	}
	var missing []string
	for _, target := range required {
		if !present[target] {
			missing = append(missing, target)
		}
	}
	if len(missing) > 0 {
		return fmt.Errorf("missing required platform artifacts: %s", strings.Join(missing, ", "))
	}
	return nil
}

func validateRepoSlug(raw, flagName string) error {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" || strings.Contains(trimmed, "://") || strings.Contains(trimmed, "@") {
		return fmt.Errorf("invalid %s value %q (expected owner/repo)", flagName, raw)
	}
	owner, repo, ok := strings.Cut(trimmed, "/")
	if !ok || owner == "" || repo == "" || strings.Contains(repo, "/") {
		return fmt.Errorf("invalid %s value %q (expected owner/repo)", flagName, raw)
	}
	return nil
}

func normalizeRepoRelativeFile(raw string) (string, error) {
	trimmed := strings.ReplaceAll(strings.TrimSpace(raw), `\`, "/")
	if trimmed == "" {
		return "", errors.New("--index must be a non-empty repo-relative path")
	}
	if strings.HasPrefix(trimmed, "/") || (len(trimmed) >= 2 && trimmed[1] == ':') {
		return "", fmt.Errorf("--index must be a repo-relative path, got %q", raw)
	}
	for _, seg := range strings.Split(trimmed, "/") {
		if seg == "" || seg == "." || seg == ".." {
			return "", fmt.Errorf("--index contains unsafe path segment: %q", raw)
		}
	}
	return trimmed, nil
}

func parseCommaList(raw string) []string {
	var out []string
	for _, part := range strings.Split(raw, ",") {
		if trimmed := strings.TrimSpace(part); trimmed != "" {
			out = append(out, trimmed)
		}
	}
	return out
}

func writeJSONNoEscape(dest string, value any) error {
	if err := os.MkdirAll(filepath.Dir(dest), 0o755); err != nil {
		return fmt.Errorf("create parent dir for %s: %w", dest, err)
	}
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	enc.SetIndent("", "  ")
	if err := enc.Encode(value); err != nil {
		return fmt.Errorf("encode JSON %s: %w", dest, err)
	}
	return os.WriteFile(dest, buf.Bytes(), 0o644)
}
