package updater

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"syscall"

	"pierce/pierced/internal/pkgarchive"
)

// webSubdir is the console tree inside a server package.
const webSubdir = "web"

// stageWeb extracts the package's web/ tree into <web_dir>.new-<version> and
// returns that staging path. A non-empty skip reason means the web tree cannot
// be installed (missing/unwritable web_dir, mount point, missing index.html);
// the caller logs it and continues with the binary update.
func (u *Updater) stageWeb(pkg *pkgarchive.Package, version string) (newDir, skip string) {
	webDir := strings.TrimSpace(u.opts.WebDir)
	if webDir == "" {
		return "", ""
	}
	if !pkg.HasSubdir(webSubdir) {
		// Package does not carry web resources: nothing to do (old packages).
		return "", ""
	}
	if !pkg.HasFile(webSubdir + "/index.html") {
		return "", "package web/ has no index.html; skipped"
	}
	fi, err := os.Stat(webDir)
	if err != nil || !fi.IsDir() {
		return "", fmt.Sprintf("web_dir %s is missing or not a directory; skipped", webDir)
	}
	if isMountPoint(webDir) {
		return "", fmt.Sprintf("web_dir %s is a mount point; skipped", webDir)
	}
	// A read-only web_dir (or a read-only parent) cannot be swapped. Probe the
	// directory itself so a read-only bind mount is detected before staging.
	probe, err := os.CreateTemp(webDir, ".pierce-web-probe-*")
	if err != nil {
		return "", fmt.Sprintf("web_dir %s is not writable: %v; skipped", webDir, err)
	}
	probeName := probe.Name()
	_ = probe.Close()
	_ = os.Remove(probeName)

	newDir = webDir + ".new-" + sanitizeVersion(version)
	_ = os.RemoveAll(newDir)
	if err := os.MkdirAll(newDir, 0o755); err != nil {
		return "", fmt.Sprintf("create web staging dir: %v; skipped", err)
	}
	if err := pkg.ExtractSubdir(webSubdir, newDir); err != nil {
		_ = os.RemoveAll(newDir)
		return "", fmt.Sprintf("extract web/: %v; skipped", err)
	}
	if _, err := os.Stat(filepath.Join(newDir, "index.html")); err != nil {
		_ = os.RemoveAll(newDir)
		return "", "package web/ has no index.html; skipped"
	}
	return newDir, ""
}

// swapWeb atomically replaces webDir with newDir, keeping the old tree at
// <web_dir>.bak-<version>. It returns the backup path.
func swapWeb(webDir, newDir, version string) (string, error) {
	backup := webDir + ".bak-" + sanitizeVersion(version)
	if err := os.RemoveAll(backup); err != nil {
		return "", fmt.Errorf("remove old web backup %s: %w", backup, err)
	}
	if err := os.Rename(webDir, backup); err != nil {
		return "", fmt.Errorf("backup web_dir %s: %w", webDir, err)
	}
	if err := os.Rename(newDir, webDir); err != nil {
		// Put the old tree back so a failed swap never leaves the console blank.
		_ = os.Rename(backup, webDir)
		return "", fmt.Errorf("activate web_dir %s: %w", webDir, err)
	}
	_ = syncDir(filepath.Dir(webDir))
	return backup, nil
}

// RestoreWebBackup removes the current web_dir and renames backup back into
// place. It is used by both the in-process update rollback and the launcher's
// health-gate rollback.
func RestoreWebBackup(webDir, backup string) error {
	webDir = strings.TrimSpace(webDir)
	backup = strings.TrimSpace(backup)
	if webDir == "" || backup == "" {
		return nil
	}
	if err := os.RemoveAll(webDir); err != nil {
		return fmt.Errorf("remove web_dir %s: %w", webDir, err)
	}
	if err := os.Rename(backup, webDir); err != nil {
		return fmt.Errorf("restore web_dir %s from %s: %w", webDir, backup, err)
	}
	_ = syncDir(filepath.Dir(webDir))
	return nil
}

// isMountPoint reports whether path is a filesystem mount point (renaming a
// mount point is not possible, so the web swap must be skipped).
func isMountPoint(path string) bool {
	fi, err := os.Stat(path)
	if err != nil {
		return false
	}
	parent, err := os.Stat(filepath.Dir(path))
	if err != nil {
		return false
	}
	a, okA := fi.Sys().(*syscall.Stat_t)
	b, okB := parent.Sys().(*syscall.Stat_t)
	if !okA || !okB {
		return false
	}
	return a.Dev != b.Dev
}
