package main

import (
	"archive/zip"
	"os"
	"path/filepath"
	"testing"
)

func TestExtractPrimaryBinName(t *testing.T) {
	cases := []struct {
		name string
		toml string
		want string
	}{
		{
			name: "explicit bin overrides package",
			toml: "[package]\nname = \"pkg-name\"\n\n[[bin]]\nname = \"eucli-plugin-demo\"\npath = \"src/main.rs\"\n",
			want: "eucli-plugin-demo",
		},
		{
			name: "falls back to package name",
			toml: "[package]\nname = \"eucli-box-plugin\" # comment\nversion = \"0.1.0\"\n",
			want: "eucli-box-plugin",
		},
	}
	for _, tc := range cases {
		got, err := extractPrimaryBinName(tc.toml)
		if err != nil {
			t.Fatalf("%s: unexpected error: %v", tc.name, err)
		}
		if got != tc.want {
			t.Fatalf("%s: got %q, want %q", tc.name, got, tc.want)
		}
	}
}

func TestDiscoverPluginsAndDeterministicZip(t *testing.T) {
	root := t.TempDir()
	pluginDir := filepath.Join(root, "plugins", "demo")
	if err := os.MkdirAll(pluginDir, 0o755); err != nil {
		t.Fatal(err)
	}
	manifest := `{"id":"demo","version":"0.1.0","binaries":[{"os":"windows","arch":"x86_64","path":"bin/demo.exe"},{"os":"linux","arch":"x86_64","path":"bin/demo"}],"upstreamCompatibility":{"target":"demo-cli","protocol":"demo-v1","verifiedVersion":"1.0.0","testedRange":">=1.0.0, <1.1.0","policy":"warn-on-untested"}}`
	if err := os.WriteFile(filepath.Join(pluginDir, "manifest.json"), []byte(manifest), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pluginDir, "config.json"), []byte(`{"command":"demo"}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pluginDir, "Cargo.toml"), []byte("[package]\nname = \"demo\"\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	crates, err := discoverPlugins(root, "")
	if err != nil {
		t.Fatalf("discoverPlugins failed: %v", err)
	}
	if len(crates) != 1 || crates[0].Manifest.ID != "demo" || crates[0].BinName != "demo" {
		t.Fatalf("unexpected crates: %+v", crates)
	}

	fakeBin := filepath.Join(t.TempDir(), "demo.exe")
	if err := os.WriteFile(fakeBin, []byte("fake-binary-bytes"), 0o755); err != nil {
		t.Fatal(err)
	}

	zip1 := filepath.Join(t.TempDir(), "a.zip")
	zip2 := filepath.Join(t.TempDir(), "b.zip")
	sum1, err := writeDeterministicPluginZip(crates[0], "bin/demo.exe", fakeBin, zip1)
	if err != nil {
		t.Fatalf("zip1 failed: %v", err)
	}
	sum2, err := writeDeterministicPluginZip(crates[0], "bin/demo.exe", fakeBin, zip2)
	if err != nil {
		t.Fatalf("zip2 failed: %v", err)
	}
	if sum1 != sum2 {
		t.Fatalf("expected deterministic identical checksums, got %s vs %s", sum1, sum2)
	}

	zr, err := zip.OpenReader(zip1)
	if err != nil {
		t.Fatalf("open zip failed: %v", err)
	}
	defer func() { _ = zr.Close() }()
	wantNames := []string{"bin/demo.exe", "config.json", "manifest.json"}
	if len(zr.File) != len(wantNames) {
		t.Fatalf("unexpected zip entries: %d", len(zr.File))
	}
	for i, want := range wantNames {
		if zr.File[i].Name != want {
			t.Fatalf("entry %d = %q, want %q", i, zr.File[i].Name, want)
		}
	}
}

func TestValidateUpstreamCompatibilityRejectsMissingOrInvalidPolicy(t *testing.T) {
	if err := validateUpstreamCompatibility("manifest.json", nil); err == nil {
		t.Fatal("expected error for missing upstreamCompatibility")
	}
	bad := &upstreamCompatibility{
		Target:          "demo-cli",
		Protocol:        "demo-v1",
		VerifiedVersion: "1.0.0",
		TestedRange:     ">=1.0.0, <1.1.0",
		Policy:          "hard-reject",
	}
	if err := validateUpstreamCompatibility("manifest.json", bad); err == nil {
		t.Fatal("expected error for non-warn policy")
	}
}
