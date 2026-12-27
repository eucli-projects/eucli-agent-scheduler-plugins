package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestBuildStoreIndexAggregatesPlatformsAndPreservesHistory(t *testing.T) {
	root := t.TempDir()
	artifactsDir := t.TempDir()
	indexPath := filepath.Join(root, "registry", "index.json")

	crate := pluginCrate{
		Dir:     filepath.Join(root, "plugins", "demo"),
		Name:    "demo",
		BinName: "eucli-plugin-demo",
		Manifest: pluginManifest{
			ProtocolVersion:        1,
			ID:                     "demo",
			Name:                   "Demo Plugin",
			Description:            "Demo description",
			Version:                "0.1.0",
			SchedulerCompatibility: ">=0.2.0, <1.0.0",
			Capabilities:           map[string]any{"resume": true, "usage": true},
			UpstreamCompatibility: &upstreamCompatibility{
				Target:          "demo-cli",
				Protocol:        "demo-v1",
				VerifiedVersion: "1.0.0",
				TestedRange:     ">=1.0.0, <1.1.0",
				Policy:          "warn-on-untested",
			},
		},
	}

	if err := os.WriteFile(filepath.Join(artifactsDir, "demo-0.1.0-windows-x86_64.zip"), []byte("win-zip"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(artifactsDir, "demo-0.1.0-linux-x86_64.zip"), []byte("lin-zip"), 0o644); err != nil {
		t.Fatal(err)
	}

	if err := buildStoreIndex([]pluginCrate{crate}, artifactsDir, indexPath, "eucli-projects/demo-plugins", false); err != nil {
		t.Fatalf("buildStoreIndex v0.1.0 failed: %v", err)
	}

	raw, err := os.ReadFile(indexPath)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(raw), `\u003`) {
		t.Fatalf("catalog JSON must not HTML-escape < or >: %s", string(raw))
	}
	var cat storeCatalog
	if err := json.Unmarshal(raw, &cat); err != nil {
		t.Fatal(err)
	}
	if cat.SchemaVersion != 1 || len(cat.Plugins) != 1 || len(cat.Plugins[0].Versions) != 1 {
		t.Fatalf("unexpected catalog: %+v", cat)
	}
	v1 := cat.Plugins[0].Versions[0]
	if len(v1.Artifacts) != 2 || v1.Artifacts[0].OS != "linux" || v1.Artifacts[1].OS != "windows" {
		t.Fatalf("expected sorted linux+windows artifacts, got %+v", v1.Artifacts)
	}
	if !strings.HasSuffix(v1.Artifacts[1].URL, "/releases/download/demo-v0.1.0/demo-0.1.0-windows-x86_64.zip") {
		t.Fatalf("unexpected release URL: %s", v1.Artifacts[1].URL)
	}
	if len(v1.Artifacts[0].SHA256) != 64 || v1.Artifacts[0].SizeBytes != 7 {
		t.Fatalf("unexpected hash/size: %+v", v1.Artifacts[0])
	}

	// Duplicate same version without force must fail.
	if err := buildStoreIndex([]pluginCrate{crate}, artifactsDir, indexPath, "eucli-projects/demo-plugins", false); err == nil {
		t.Fatal("expected duplicate version rejection without --force")
	}

	// Same version with --force succeeds.
	if err := buildStoreIndex([]pluginCrate{crate}, artifactsDir, indexPath, "eucli-projects/demo-plugins", true); err != nil {
		t.Fatalf("expected --force overwrite to succeed: %v", err)
	}

	// Newer version 0.2.0 appends while preserving 0.1.0 history.
	crate.Manifest.Version = "0.2.0"
	if err := os.WriteFile(filepath.Join(artifactsDir, "demo-0.2.0-windows-x86_64.zip"), []byte("win-zip-v2"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := buildStoreIndex([]pluginCrate{crate}, artifactsDir, indexPath, "eucli-projects/demo-plugins", false); err != nil {
		t.Fatalf("buildStoreIndex v0.2.0 failed: %v", err)
	}
	raw2, err := os.ReadFile(indexPath)
	if err != nil {
		t.Fatal(err)
	}
	var cat2 storeCatalog
	if err := json.Unmarshal(raw2, &cat2); err != nil {
		t.Fatal(err)
	}
	if len(cat2.Plugins[0].Versions) != 2 || cat2.Plugins[0].Versions[0].Version != "0.1.0" || cat2.Plugins[0].Versions[1].Version != "0.2.0" {
		t.Fatalf("expected preserved sorted history [0.1.0, 0.2.0], got %+v", cat2.Plugins[0].Versions)
	}

	// Downgrade 0.1.5 without --force must fail.
	crate.Manifest.Version = "0.1.5"
	if err := os.WriteFile(filepath.Join(artifactsDir, "demo-0.1.5-windows-x86_64.zip"), []byte("old"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := buildStoreIndex([]pluginCrate{crate}, artifactsDir, indexPath, "eucli-projects/demo-plugins", false); err == nil {
		t.Fatal("expected downgrade rejection")
	}
}
