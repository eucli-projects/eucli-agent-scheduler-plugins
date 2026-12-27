package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func makeDemoPluginRepo(t *testing.T, version string) (string, pluginCrate) {
	t.Helper()
	root := t.TempDir()
	pluginDir := filepath.Join(root, "plugins", "demo")
	if err := os.MkdirAll(pluginDir, 0o755); err != nil {
		t.Fatal(err)
	}
	manifest := pluginManifest{
		ProtocolVersion:        1,
		ID:                     "demo",
		Name:                   "Demo Plugin",
		Description:            "Demo description with >=0.2.0, <1.0.0 compatibility",
		Version:                version,
		SchedulerCompatibility: ">=0.2.0, <1.0.0",
		Binaries: []binarySpec{
			{OS: "linux", Arch: "x86_64", Path: "bin/eucli-plugin-demo"},
			{OS: "macos", Arch: "aarch64", Path: "bin/eucli-plugin-demo"},
			{OS: "windows", Arch: "x86_64", Path: "bin/eucli-plugin-demo.exe"},
		},
		Capabilities: map[string]any{"resume": true, "usage": true},
		UpstreamCompatibility: &upstreamCompatibility{
			Target:          "demo-cli",
			Protocol:        "demo-v1",
			VerifiedVersion: "1.0.0",
			TestedRange:     ">=1.0.0, <1.1.0",
			Policy:          "warn-on-untested",
		},
	}
	rawManifest, err := json.MarshalIndent(manifest, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pluginDir, "manifest.json"), rawManifest, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pluginDir, "config.json"), []byte(`{"command":"demo"}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pluginDir, "Cargo.toml"), []byte("[package]\nname = \"eucli-plugin-demo\"\nversion = \""+version+"\"\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	crates, err := discoverPlugins(root, "demo")
	if err != nil || len(crates) != 1 {
		t.Fatalf("discoverPlugins failed: crates=%v err=%v", crates, err)
	}
	return root, crates[0]
}

func writeFakePlatformZips(t *testing.T, artifactsDir, id, version string, targets map[string]string) {
	t.Helper()
	for target, body := range targets {
		name := id + "-" + version + "-" + target + ".zip"
		if err := os.WriteFile(filepath.Join(artifactsDir, name), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
}

func TestEmitReleaseSpecsGeneratesValidLayer1SpecsAndChecksums(t *testing.T) {
	_, crate := makeDemoPluginRepo(t, "0.1.0")
	artifactsDir := t.TempDir()
	specsDir := t.TempDir()
	writeFakePlatformZips(t, artifactsDir, "demo", "0.1.0", map[string]string{
		"windows-x86_64": "win-zip-bytes",
		"linux-x86_64":   "linux-zip-bytes",
		"macos-aarch64":  "mac-zip-bytes",
	})

	opts := emitSpecsOptions{
		ArtifactsDir:   artifactsDir,
		SpecsDir:       specsDir,
		ReleaseRepo:    "eucli-projects/demo-plugins",
		IndexRepo:      "eucli-projects/demo-plugins",
		IndexBranch:    "main",
		IndexFile:      "registry/index.json",
		RequireTargets: []string{"linux-x86_64", "macos-aarch64", "windows-x86_64"},
	}
	emitted, err := emitReleaseSpecs([]pluginCrate{crate}, opts)
	if err != nil {
		t.Fatalf("emitReleaseSpecs failed: %v", err)
	}
	if len(emitted) != 1 {
		t.Fatalf("expected 1 emitted spec, got %d", len(emitted))
	}

	// Verify artifactsDir was NOT polluted with SHA256SUMS.txt.
	if fileExists(filepath.Join(artifactsDir, "demo-v0.1.0-SHA256SUMS.txt")) {
		t.Fatal("emitReleaseSpecs must not write SHA256SUMS.txt into artifactsDir")
	}

	specPath := filepath.Join(specsDir, "demo.json")
	raw, err := os.ReadFile(specPath)
	if err != nil {
		t.Fatalf("read emitted spec: %v", err)
	}
	if strings.Contains(string(raw), `\u003`) {
		t.Fatalf("emitted spec JSON must not HTML-escape < or >: %s", string(raw))
	}

	var spec layer1PublishSpec
	if err := json.Unmarshal(raw, &spec); err != nil {
		t.Fatalf("parse emitted spec: %v", err)
	}
	if spec.ReleaseRepo != "eucli-projects/demo-plugins" || spec.ID != "demo" || spec.Version != "0.1.0" {
		t.Fatalf("unexpected spec identity: %+v", spec)
	}
	if spec.TagTemplate != "{id}-v{version}" || spec.Name != "demo-v0.1.0" {
		t.Fatalf("unexpected tag/name: %+v", spec)
	}
	if spec.Index.Mode != "aggregate-history" ||
		spec.Index.Repo != "eucli-projects/demo-plugins" ||
		spec.Index.Branch != "main" ||
		spec.Index.File != "registry/index.json" ||
		spec.Index.ArrayField != "plugins" ||
		spec.Index.IDField != "id" ||
		spec.Index.VersionsField != "versions" ||
		spec.Index.VersionField != "version" ||
		spec.Index.SortBy != "id" ||
		spec.Index.TimestampField != "updatedAt" ||
		spec.Index.RequireExistingIndex {
		t.Fatalf("unexpected Layer-1 index target: %+v", spec.Index)
	}

	// Assets must be 3 sorted platform ZIPs + checksum file (all absolute paths).
	if len(spec.Assets) != 4 {
		t.Fatalf("expected 4 assets (3 zips + SHA256SUMS), got %v", spec.Assets)
	}
	wantBases := []string{
		"demo-0.1.0-linux-x86_64.zip",
		"demo-0.1.0-macos-aarch64.zip",
		"demo-0.1.0-windows-x86_64.zip",
		"demo-v0.1.0-SHA256SUMS.txt",
	}
	for i, p := range spec.Assets {
		if !filepath.IsAbs(p) {
			t.Fatalf("asset[%d] must be absolute path, got %q", i, p)
		}
		if filepath.Base(p) != wantBases[i] {
			t.Fatalf("asset[%d] base = %q, want %q", i, filepath.Base(p), wantBases[i])
		}
	}

	// Verify SHA256SUMS.txt contents match the 3 platform ZIPs exactly.
	sumsRaw, err := os.ReadFile(spec.Assets[3])
	if err != nil {
		t.Fatalf("read checksums: %v", err)
	}
	lines := strings.Split(strings.TrimSpace(string(sumsRaw)), "\n")
	if len(lines) != 3 {
		t.Fatalf("expected 3 checksum lines, got %d: %q", len(lines), string(sumsRaw))
	}
	for i := 0; i < 3; i++ {
		wantSum, err := sha256File(spec.Assets[i])
		if err != nil {
			t.Fatal(err)
		}
		wantLine := wantSum + "  " + wantBases[i]
		if lines[i] != wantLine {
			t.Fatalf("checksum line %d = %q, want %q", i, lines[i], wantLine)
		}
	}

	// Verify itemMetaTemplate & entryTemplate exact parity with index.go schema.
	if spec.ItemMetaTemplate.ID != "{{id}}" ||
		spec.ItemMetaTemplate.Name != "Demo Plugin" ||
		spec.ItemMetaTemplate.Description != crate.Manifest.Description ||
		spec.ItemMetaTemplate.Homepage != "{{releaseRepoUrl}}/tree/main/plugins/demo" {
		t.Fatalf("unexpected itemMetaTemplate: %+v", spec.ItemMetaTemplate)
	}
	if spec.EntryTemplate.Version != "{{version}}" ||
		spec.EntryTemplate.PublishedAt != "{{generatedAt}}" ||
		spec.EntryTemplate.SchedulerCompatibility != ">=0.2.0, <1.0.0" ||
		spec.EntryTemplate.ProtocolVersion != 1 ||
		spec.EntryTemplate.UpstreamCompatibility == nil ||
		spec.EntryTemplate.UpstreamCompatibility.Target != "demo-cli" {
		t.Fatalf("unexpected entryTemplate: %+v", spec.EntryTemplate)
	}
	if len(spec.EntryTemplate.Artifacts) != 3 {
		t.Fatalf("expected 3 artifact templates, got %d", len(spec.EntryTemplate.Artifacts))
	}
	wantTargets := [][2]string{{"linux", "x86_64"}, {"macos", "aarch64"}, {"windows", "x86_64"}}
	for i, art := range spec.EntryTemplate.Artifacts {
		if art.OS != wantTargets[i][0] || art.Arch != wantTargets[i][1] {
			t.Fatalf("artifact[%d] target = %s/%s, want %s/%s", i, art.OS, art.Arch, wantTargets[i][0], wantTargets[i][1])
		}
		idxToken := string(rune('0' + i))
		if art.URL != "{{assets["+idxToken+"].downloadUrl}}" ||
			art.SHA256 != "{{assets["+idxToken+"].sha256}}" ||
			art.SizeBytes != "{{assets["+idxToken+"].sizeBytes}}" {
			t.Fatalf("artifact[%d] placeholders = %+v", i, art)
		}
	}
}

func TestEmitReleaseSpecsValidationAndErrorPaths(t *testing.T) {
	_, crate := makeDemoPluginRepo(t, "0.1.0")
	artifactsDir := t.TempDir()
	specsDir := t.TempDir()
	writeFakePlatformZips(t, artifactsDir, "demo", "0.1.0", map[string]string{
		"linux-x86_64":   "lin",
		"windows-x86_64": "win",
	})

	// Missing required target macos-aarch64 must fail fast.
	_, err := emitReleaseSpecs([]pluginCrate{crate}, emitSpecsOptions{
		ArtifactsDir:   artifactsDir,
		SpecsDir:       specsDir,
		ReleaseRepo:    "eucli-projects/demo-plugins",
		IndexBranch:    "main",
		IndexFile:      "registry/index.json",
		RequireTargets: []string{"linux-x86_64", "macos-aarch64", "windows-x86_64"},
	})
	if err == nil || !strings.Contains(err.Error(), "macos-aarch64") {
		t.Fatalf("expected missing target error for macos-aarch64, got: %v", err)
	}

	// Non-strict 3-segment SemVer (prerelease) must fail fast to match Layer-1 strict SemVer.
	prereleaseCrate := crate
	prereleaseCrate.Manifest.Version = "0.1.0-beta.1"
	writeFakePlatformZips(t, artifactsDir, "demo", "0.1.0-beta.1", map[string]string{
		"linux-x86_64": "lin",
	})
	if _, err := emitReleaseSpecs([]pluginCrate{prereleaseCrate}, emitSpecsOptions{
		ArtifactsDir: artifactsDir,
		SpecsDir:     specsDir,
		ReleaseRepo:  "eucli-projects/demo-plugins",
		IndexBranch:  "main",
		IndexFile:    "registry/index.json",
	}); err == nil {
		t.Fatal("expected prerelease version to be rejected by strict Layer-1 SemVer validation")
	}

	// Unsafe index file path traversal must fail fast.
	if _, err := emitReleaseSpecs([]pluginCrate{crate}, emitSpecsOptions{
		ArtifactsDir: artifactsDir,
		SpecsDir:     specsDir,
		ReleaseRepo:  "eucli-projects/demo-plugins",
		IndexBranch:  "main",
		IndexFile:    "../registry/index.json",
	}); err == nil {
		t.Fatal("expected traversal index path to be rejected")
	}

	// Missing specsDir must fail fast.
	if _, err := emitReleaseSpecs([]pluginCrate{crate}, emitSpecsOptions{
		ArtifactsDir: artifactsDir,
		SpecsDir:     "",
		ReleaseRepo:  "eucli-projects/demo-plugins",
		IndexBranch:  "main",
		IndexFile:    "registry/index.json",
	}); err == nil {
		t.Fatal("expected empty specsDir to be rejected")
	}
}

func TestEmitSpecsCLIAndSchemaParityWithBuildStoreIndex(t *testing.T) {
	root, crate := makeDemoPluginRepo(t, "0.2.0")
	artifactsDir := t.TempDir()
	specsDir := t.TempDir()
	indexPath := filepath.Join(t.TempDir(), "index.json")
	writeFakePlatformZips(t, artifactsDir, "demo", "0.2.0", map[string]string{
		"linux-x86_64":   "lin-v2",
		"macos-aarch64":  "mac-v2",
		"windows-x86_64": "win-v2",
	})

	exitCode := run([]string{
		"--root", root,
		"--artifacts", artifactsDir,
		"--specs-dir", specsDir,
		"--index", "registry/index.json",
		"--index-branch", "main",
		"--repo", "eucli-projects/demo-plugins",
		"--require-targets", "linux-x86_64,macos-aarch64,windows-x86_64",
		"emit-specs",
	})
	if exitCode != 0 {
		t.Fatalf("plugin-ops emit-specs exited %d, want 0", exitCode)
	}

	if err := buildStoreIndex([]pluginCrate{crate}, artifactsDir, indexPath, "eucli-projects/demo-plugins", false); err != nil {
		t.Fatalf("buildStoreIndex failed: %v", err)
	}

	rawCatalog, err := os.ReadFile(indexPath)
	if err != nil {
		t.Fatal(err)
	}
	var cat storeCatalog
	if err := json.Unmarshal(rawCatalog, &cat); err != nil {
		t.Fatal(err)
	}
	rawSpec, err := os.ReadFile(filepath.Join(specsDir, "demo.json"))
	if err != nil {
		t.Fatal(err)
	}
	var spec layer1PublishSpec
	if err := json.Unmarshal(rawSpec, &spec); err != nil {
		t.Fatal(err)
	}

	// Compare rendered fields between buildStoreIndex and emitted Layer-1 template.
	wantPlugin := cat.Plugins[0]
	wantVer := wantPlugin.Versions[0]
	if spec.ItemMetaTemplate.Name != wantPlugin.Name ||
		spec.ItemMetaTemplate.Description != wantPlugin.Description ||
		strings.ReplaceAll(spec.ItemMetaTemplate.Homepage, "{{releaseRepoUrl}}", "https://github.com/eucli-projects/demo-plugins") != wantPlugin.Homepage {
		t.Fatalf("itemMeta mismatch: spec=%+v catalog=%+v", spec.ItemMetaTemplate, wantPlugin)
	}
	if spec.EntryTemplate.SchedulerCompatibility != wantVer.SchedulerCompatibility ||
		spec.EntryTemplate.ProtocolVersion != wantVer.ProtocolVersion ||
		len(spec.EntryTemplate.Artifacts) != len(wantVer.Artifacts) {
		t.Fatalf("entryTemplate mismatch: spec=%+v catalog=%+v", spec.EntryTemplate, wantVer)
	}
}

func TestCommittedRegistryIndexMatchesStoreCatalogSchema(t *testing.T) {
	indexPath := filepath.Join("..", "..", "..", "registry", "index.json")
	cat, err := loadExistingCatalog(indexPath)
	if err != nil {
		t.Fatalf("loadExistingCatalog(%s) failed: %v", indexPath, err)
	}
	if cat.SchemaVersion != storeCatalogSchemaVersion {
		t.Fatalf("schemaVersion = %d, want %d", cat.SchemaVersion, storeCatalogSchemaVersion)
	}
	if cat.Plugins == nil {
		t.Fatal("registry/index.json plugins field must be a JSON array, not null")
	}
	for _, p := range cat.Plugins {
		if strings.TrimSpace(p.ID) == "" || len(p.Versions) == 0 {
			t.Fatalf("invalid plugin entry in registry/index.json: %+v", p)
		}
		for _, v := range p.Versions {
			if err := validateStrictSemver3(v.Version); err != nil {
				t.Fatalf("plugin %s has non-strict version %q: %v", p.ID, v.Version, err)
			}
			if len(v.Artifacts) == 0 {
				t.Fatalf("plugin %s v%s has empty artifacts", p.ID, v.Version)
			}
		}
	}
}
