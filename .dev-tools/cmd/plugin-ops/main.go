// Command plugin-ops runs per-plugin Rust checks and deterministic ZIP packaging
// across all independent plugin crates under plugins/*.
package main

import (
	"archive/zip"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"time"
)

type binarySpec struct {
	OS   string `json:"os"`
	Arch string `json:"arch"`
	Path string `json:"path"`
}

type upstreamCompatibility struct {
	Target          string `json:"target"`
	Protocol        string `json:"protocol"`
	VerifiedVersion string `json:"verifiedVersion"`
	TestedRange     string `json:"testedRange"`
	Policy          string `json:"policy"`
}

type pluginManifest struct {
	ProtocolVersion        int                    `json:"protocolVersion"`
	ID                     string                 `json:"id"`
	Name                   string                 `json:"name"`
	Description            string                 `json:"description"`
	Version                string                 `json:"version"`
	SchedulerCompatibility string                 `json:"schedulerCompatibility"`
	Binaries               []binarySpec           `json:"binaries"`
	Capabilities           map[string]any         `json:"capabilities"`
	UpstreamCompatibility  *upstreamCompatibility `json:"upstreamCompatibility"`
}

type pluginCrate struct {
	Dir      string
	Name     string
	BinName  string
	Manifest pluginManifest
}

func main() {
	os.Exit(run(os.Args[1:]))
}

func run(args []string) int {
	fs := flag.NewFlagSet("plugin-ops", flag.ContinueOnError)
	root := fs.String("root", ".", "repository root directory")
	outDir := fs.String("out", "dist/plugins", "output directory for packaged ZIPs (package subcommand)")
	artifactsDir := fs.String("artifacts", "dist/plugins", "directory of packaged ZIPs (build-index / emit-specs subcommands)")
	indexPath := fs.String("index", "registry/index.json", "static store catalog JSON path (build-index / emit-specs subcommands)")
	indexBranch := fs.String("index-branch", "main", "target Git branch for static store index (emit-specs subcommand)")
	indexRepo := fs.String("index-repo", "", "optional target index GitHub owner/repo (defaults to --repo)")
	specsDir := fs.String("specs-dir", "", "output directory for Layer-1 release-workflows JSON specs (emit-specs subcommand)")
	requireTargets := fs.String("require-targets", "", "optional comma-separated os-arch targets required per plugin (emit-specs subcommand)")
	repoSlug := fs.String("repo", "eucli-projects/eucli-agent-scheduler-plugins", "GitHub owner/repo for release URLs (build-index / emit-specs subcommands)")
	force := fs.Bool("force", false, "allow overwriting same version in static index")
	only := fs.String("plugin", "", "optional single plugin directory name under plugins/")
	if err := fs.Parse(args); err != nil {
		fmt.Fprintf(os.Stderr, "[plugin-ops] flag error: %v\n", err)
		return 2
	}
	if fs.NArg() != 1 {
		fmt.Fprintln(os.Stderr, "[plugin-ops] usage: plugin-ops [--root <dir>] [--plugin <id>] [--out <dir>] <fmt-check|clippy|test|package|build-index|emit-specs>")
		return 2
	}
	subcmd := fs.Arg(0)

	absRoot, err := filepath.Abs(*root)
	if err != nil {
		fmt.Fprintf(os.Stderr, "[plugin-ops] invalid root: %v\n", err)
		return 1
	}

	crates, err := discoverPlugins(absRoot, *only)
	if err != nil {
		fmt.Fprintf(os.Stderr, "[plugin-ops] discover failed: %v\n", err)
		return 1
	}
	if len(crates) == 0 {
		fmt.Fprintln(os.Stderr, "[plugin-ops] no plugin crates found under plugins/")
		return 1
	}

	switch subcmd {
	case "fmt-check":
		return runCargoAll(crates, "fmt", "--all", "--", "--check")
	case "clippy":
		return runCargoAll(crates, "clippy", "--locked", "--all-targets", "--", "-D", "warnings")
	case "test":
		return runCargoAll(crates, "test", "--locked")
	case "package":
		dest := resolveUnderRoot(absRoot, *outDir)
		if err := packageAll(crates, dest); err != nil {
			fmt.Fprintf(os.Stderr, "[plugin-ops] package failed: %v\n", err)
			return 1
		}
		return 0
	case "build-index":
		artDir := resolveUnderRoot(absRoot, *artifactsDir)
		idxPath := resolveUnderRoot(absRoot, *indexPath)
		if err := buildStoreIndex(crates, artDir, idxPath, *repoSlug, *force); err != nil {
			fmt.Fprintf(os.Stderr, "[plugin-ops] build-index failed: %v\n", err)
			return 1
		}
		fmt.Printf("[plugin-ops] UPDATED %s (%d plugins)\n", idxPath, len(crates))
		return 0
	case "emit-specs":
		artDir := resolveUnderRoot(absRoot, *artifactsDir)
		specOut := strings.TrimSpace(*specsDir)
		if specOut != "" {
			specOut = resolveUnderRoot(absRoot, specOut)
		}
		emitted, err := emitReleaseSpecs(crates, emitSpecsOptions{
			ArtifactsDir:   artDir,
			SpecsDir:       specOut,
			ReleaseRepo:    *repoSlug,
			IndexRepo:      *indexRepo,
			IndexBranch:    *indexBranch,
			IndexFile:      *indexPath,
			RequireTargets: parseCommaList(*requireTargets),
		})
		if err != nil {
			fmt.Fprintf(os.Stderr, "[plugin-ops] emit-specs failed: %v\n", err)
			return 1
		}
		fmt.Printf("[plugin-ops] EMITTED %d Layer-1 publish specs in %s\n", len(emitted), specOut)
		return 0
	default:
		fmt.Fprintf(os.Stderr, "[plugin-ops] unknown subcommand: %s\n", subcmd)
		return 2
	}
}

func discoverPlugins(absRoot, only string) ([]pluginCrate, error) {
	pluginsDir := filepath.Join(absRoot, "plugins")
	entries, err := os.ReadDir(pluginsDir)
	if err != nil {
		return nil, fmt.Errorf("read plugins dir: %w", err)
	}
	var crates []pluginCrate
	for _, entry := range entries {
		if !entry.IsDir() {
			continue
		}
		if only != "" && entry.Name() != only {
			continue
		}
		dir := filepath.Join(pluginsDir, entry.Name())
		cargoPath := filepath.Join(dir, "Cargo.toml")
		manifestPath := filepath.Join(dir, "manifest.json")
		if !fileExists(cargoPath) || !fileExists(manifestPath) {
			continue
		}
		crate, err := loadPluginCrate(dir, entry.Name(), cargoPath, manifestPath)
		if err != nil {
			return nil, err
		}
		crates = append(crates, crate)
	}
	sort.Slice(crates, func(i, j int) bool { return crates[i].Name < crates[j].Name })
	return crates, nil
}

func loadPluginCrate(dir, dirName, cargoPath, manifestPath string) (pluginCrate, error) {
	rawManifest, err := os.ReadFile(manifestPath)
	if err != nil {
		return pluginCrate{}, fmt.Errorf("read %s: %w", manifestPath, err)
	}
	var manifest pluginManifest
	if err := json.Unmarshal(rawManifest, &manifest); err != nil {
		return pluginCrate{}, fmt.Errorf("parse %s: %w", manifestPath, err)
	}
	if strings.TrimSpace(manifest.ID) == "" || strings.TrimSpace(manifest.Version) == "" {
		return pluginCrate{}, fmt.Errorf("manifest %s missing id or version", manifestPath)
	}
	if err := validateUpstreamCompatibility(manifestPath, manifest.UpstreamCompatibility); err != nil {
		return pluginCrate{}, err
	}
	rawCargo, err := os.ReadFile(cargoPath)
	if err != nil {
		return pluginCrate{}, fmt.Errorf("read %s: %w", cargoPath, err)
	}
	binName, err := extractPrimaryBinName(string(rawCargo))
	if err != nil {
		return pluginCrate{}, fmt.Errorf("parse %s: %w", cargoPath, err)
	}
	return pluginCrate{
		Dir:      dir,
		Name:     dirName,
		BinName:  binName,
		Manifest: manifest,
	}, nil
}

func validateUpstreamCompatibility(manifestPath string, compat *upstreamCompatibility) error {
	if compat == nil {
		return fmt.Errorf("manifest %s missing upstreamCompatibility declaration", manifestPath)
	}
	if strings.TrimSpace(compat.Target) == "" ||
		strings.TrimSpace(compat.Protocol) == "" ||
		strings.TrimSpace(compat.VerifiedVersion) == "" ||
		strings.TrimSpace(compat.TestedRange) == "" {
		return fmt.Errorf("manifest %s upstreamCompatibility must declare target, protocol, verifiedVersion, and testedRange", manifestPath)
	}
	if compat.Policy != "warn-on-untested" {
		return fmt.Errorf("manifest %s upstreamCompatibility.policy must be 'warn-on-untested' (got %q)", manifestPath, compat.Policy)
	}
	return nil
}

func extractPrimaryBinName(cargoToml string) (string, error) {
	section := ""
	pkgName := ""
	binName := ""
	for _, rawLine := range strings.Split(strings.ReplaceAll(cargoToml, "\r\n", "\n"), "\n") {
		line := strings.TrimSpace(stripTomlComment(rawLine))
		if line == "" {
			continue
		}
		if strings.HasPrefix(line, "[") && strings.HasSuffix(line, "]") {
			section = strings.TrimSpace(line)
			continue
		}
		key, val, ok := strings.Cut(line, "=")
		if !ok {
			continue
		}
		if strings.TrimSpace(key) != "name" {
			continue
		}
		parsed := strings.Trim(strings.TrimSpace(val), `"`)
		if parsed == "" {
			continue
		}
		if section == "[[bin]]" && binName == "" {
			binName = parsed
		} else if section == "[package]" && pkgName == "" {
			pkgName = parsed
		}
	}
	if binName != "" {
		return binName, nil
	}
	if pkgName != "" {
		return pkgName, nil
	}
	return "", errors.New("could not determine binary or package name from Cargo.toml")
}

func stripTomlComment(line string) string {
	inQuotes := false
	for i := 0; i < len(line); i++ {
		if line[i] == '"' {
			inQuotes = !inQuotes
		} else if line[i] == '#' && !inQuotes {
			return line[:i]
		}
	}
	return line
}

func runCargoAll(crates []pluginCrate, cargoArgs ...string) int {
	for _, crate := range crates {
		fmt.Printf("[plugin-ops] %s: cargo %s\n", crate.Name, strings.Join(cargoArgs, " "))
		cmd := exec.Command("cargo", cargoArgs...)
		cmd.Dir = crate.Dir
		cmd.Stdout = os.Stdout
		cmd.Stderr = os.Stderr
		if err := cmd.Run(); err != nil {
			fmt.Fprintf(os.Stderr, "[plugin-ops] FAILED %s: %v\n", crate.Name, err)
			return 1
		}
	}
	fmt.Printf("[plugin-ops] PASS (%d plugins)\n", len(crates))
	return 0
}

func packageAll(crates []pluginCrate, outDir string) error {
	if err := os.MkdirAll(outDir, 0o755); err != nil {
		return fmt.Errorf("create output dir: %w", err)
	}
	targetOS, targetArch, err := currentHostTarget()
	if err != nil {
		return err
	}

	var checksumLines []string
	for _, crate := range crates {
		binSpec, err := resolveTargetBinary(crate.Manifest, targetOS, targetArch)
		if err != nil {
			return fmt.Errorf("plugin %s: %w", crate.Name, err)
		}
		builtPath, err := buildReleaseBinary(crate, targetOS)
		if err != nil {
			return fmt.Errorf("build plugin %s: %w", crate.Name, err)
		}
		zipName := fmt.Sprintf("%s-%s-%s-%s.zip", crate.Manifest.ID, crate.Manifest.Version, targetOS, targetArch)
		zipPath := filepath.Join(outDir, zipName)
		sum, err := writeDeterministicPluginZip(crate, binSpec.Path, builtPath, zipPath)
		if err != nil {
			return fmt.Errorf("zip plugin %s: %w", crate.Name, err)
		}
		checksumLines = append(checksumLines, fmt.Sprintf("%s  %s", sum, zipName))
		fmt.Printf("[plugin-ops] PACKED %s (%s)\n", zipName, sum)
	}

	sumsPath := filepath.Join(outDir, "SHA256SUMS.txt")
	content := strings.Join(checksumLines, "\n") + "\n"
	if err := os.WriteFile(sumsPath, []byte(content), 0o644); err != nil {
		return fmt.Errorf("write SHA256SUMS.txt: %w", err)
	}
	return nil
}

func currentHostTarget() (string, string, error) {
	osName := runtime.GOOS
	if osName == "darwin" {
		osName = "macos"
	}
	var archName string
	switch runtime.GOARCH {
	case "amd64":
		archName = "x86_64"
	case "arm64":
		archName = "aarch64"
	default:
		return "", "", fmt.Errorf("unsupported host arch: %s", runtime.GOARCH)
	}
	return osName, archName, nil
}

func resolveTargetBinary(manifest pluginManifest, targetOS, targetArch string) (binarySpec, error) {
	for _, b := range manifest.Binaries {
		if b.OS == targetOS && b.Arch == targetArch {
			return b, nil
		}
	}
	return binarySpec{}, fmt.Errorf("manifest %s has no binary target for %s/%s", manifest.ID, targetOS, targetArch)
}

func buildReleaseBinary(crate pluginCrate, targetOS string) (string, error) {
	fmt.Printf("[plugin-ops] %s: cargo build --locked --release --bin %s\n", crate.Name, crate.BinName)
	cmd := exec.Command("cargo", "build", "--locked", "--release", "--bin", crate.BinName)
	cmd.Dir = crate.Dir
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	if err := cmd.Run(); err != nil {
		return "", err
	}
	exeName := crate.BinName
	if targetOS == "windows" {
		exeName += ".exe"
	}
	builtPath := filepath.Join(crate.Dir, "target", "release", exeName)
	if !fileExists(builtPath) {
		return "", fmt.Errorf("expected release binary not found: %s", builtPath)
	}
	return builtPath, nil
}

type zipEntry struct {
	archivePath string
	diskPath    string
	mode        os.FileMode
}

func writeDeterministicPluginZip(crate pluginCrate, binaryArchiveRel, builtBinaryPath, zipPath string) (string, error) {
	manifestPath := filepath.Join(crate.Dir, "manifest.json")
	configPath := filepath.Join(crate.Dir, "config.json")
	if !fileExists(configPath) {
		return "", fmt.Errorf("missing default config.json in %s", crate.Dir)
	}
	cleanArchiveBin := path.Clean(strings.ReplaceAll(binaryArchiveRel, `\`, "/"))
	if strings.HasPrefix(cleanArchiveBin, "/") || strings.HasPrefix(cleanArchiveBin, "..") {
		return "", fmt.Errorf("invalid binary archive path: %s", binaryArchiveRel)
	}

	entries := []zipEntry{
		{archivePath: cleanArchiveBin, diskPath: builtBinaryPath, mode: 0o755},
		{archivePath: "config.json", diskPath: configPath, mode: 0o644},
		{archivePath: "manifest.json", diskPath: manifestPath, mode: 0o644},
	}
	sort.Slice(entries, func(i, j int) bool { return entries[i].archivePath < entries[j].archivePath })

	if err := createZipFile(zipPath, entries); err != nil {
		return "", err
	}
	return sha256File(zipPath)
}

func createZipFile(zipPath string, entries []zipEntry) (retErr error) {
	f, err := os.Create(zipPath)
	if err != nil {
		return err
	}
	defer func() {
		if cerr := f.Close(); cerr != nil && retErr == nil {
			retErr = cerr
		}
	}()

	zw := zip.NewWriter(f)
	defer func() {
		if cerr := zw.Close(); cerr != nil && retErr == nil {
			retErr = cerr
		}
	}()

	fixedTime := time.Date(2020, 1, 1, 0, 0, 0, 0, time.UTC)
	for _, entry := range entries {
		if err := addFileToZip(zw, entry, fixedTime); err != nil {
			return err
		}
	}
	return nil
}

func addFileToZip(zw *zip.Writer, entry zipEntry, modTime time.Time) error {
	data, err := os.ReadFile(entry.diskPath)
	if err != nil {
		return err
	}
	hdr := &zip.FileHeader{
		Name:     entry.archivePath,
		Method:   zip.Deflate,
		Modified: modTime,
	}
	hdr.SetMode(entry.mode)
	w, err := zw.CreateHeader(hdr)
	if err != nil {
		return err
	}
	_, err = w.Write(data)
	return err
}

func sha256File(p string) (string, error) {
	f, err := os.Open(p)
	if err != nil {
		return "", err
	}
	defer func() { _ = f.Close() }()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

func resolveUnderRoot(absRoot, p string) string {
	if filepath.IsAbs(p) {
		return p
	}
	return filepath.Join(absRoot, p)
}

func fileExists(p string) bool {
	info, err := os.Stat(p)
	return err == nil && !info.IsDir()
}
