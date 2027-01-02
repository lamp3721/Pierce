package updater

import (
	"archive/tar"
	"compress/gzip"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"path/filepath"
	"strings"

	"pierce/pierced/internal/pkgarchive"
)

// maxPackageBytes bounds a local package copy (1 GiB).
const maxPackageBytes = int64(1 << 30)

// verifyAsset checks the local archive's size and digest.
func (u *Updater) verifyAsset(dest string, asset *Asset) error {
	fi, err := os.Stat(dest)
	if err != nil {
		return fmt.Errorf("stat package: %w", err)
	}
	if asset.Size > 0 && fi.Size() != asset.Size {
		return fmt.Errorf("size mismatch for %s: got %d want %d", asset.Name, fi.Size(), asset.Size)
	}
	sum, err := fileSHA256(dest)
	if err != nil {
		return fmt.Errorf("hash %s: %w", asset.Name, err)
	}
	want := strings.ToLower(strings.TrimSpace(asset.SHA256))
	if want == "" || sum != want {
		_ = os.Remove(dest)
		return fmt.Errorf("sha256 mismatch for %s: got %s want %s", asset.Name, sum, want)
	}
	return nil
}

// copyLocalAsset copies a package from update_dir to dest and verifies it.
func (u *Updater) copyLocalAsset(localDir string, asset *Asset, dest string) error {
	name := strings.TrimSpace(asset.Name)
	if name == "" {
		return errors.New("package asset name is empty")
	}
	if path.Base(name) != name || strings.Contains(name, "..") {
		return fmt.Errorf("invalid asset name %q", name)
	}
	src := filepath.Join(localDir, name)
	in, err := os.Open(src)
	if err != nil {
		return fmt.Errorf("open local package %s: %w", src, err)
	}
	defer in.Close()
	out, err := os.OpenFile(dest, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o600)
	if err != nil {
		return fmt.Errorf("create local package copy: %w", err)
	}
	n, copyErr := io.Copy(out, io.LimitReader(in, maxPackageBytes+1))
	syncErr := out.Sync()
	closeErr := out.Close()
	if copyErr != nil {
		_ = os.Remove(dest)
		return fmt.Errorf("copy local package: %w", copyErr)
	}
	if syncErr != nil {
		_ = os.Remove(dest)
		return fmt.Errorf("sync local package: %w", syncErr)
	}
	if closeErr != nil {
		_ = os.Remove(dest)
		return fmt.Errorf("close local package: %w", closeErr)
	}
	if n > maxPackageBytes {
		_ = os.Remove(dest)
		return fmt.Errorf("copy %s: archive too large", name)
	}
	u.log.Info("using local package", "asset", name, "source", src, "bytes", n)
	return u.verifyAsset(dest, asset)
}

// fileSHA256 returns the hex digest of the file at path.
func fileSHA256(path string) (string, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer f.Close()
	h := sha256.New()
	if _, err := io.Copy(h, f); err != nil {
		return "", err
	}
	return hex.EncodeToString(h.Sum(nil)), nil
}

// openServerPackage reads the in-package manifest.json and refuses anything
// that is not a server package before any binary is extracted or replaced.
func openServerPackage(pkgPath string) (*pkgarchive.Package, error) {
	pkg, err := pkgarchive.Open(pkgPath)
	if err != nil {
		return nil, fmt.Errorf("verify server package: %w", err)
	}
	if err := pkg.VerifyKind(pkgarchive.KindServer); err != nil {
		return nil, fmt.Errorf("verify server package: %w", err)
	}
	return pkg, nil
}

// verifyServerPackage is the install-side guard: it reads the in-package
// manifest.json and refuses anything that is not a server package.
func verifyServerPackage(pkgPath string) error {
	_, err := openServerPackage(pkgPath)
	return err
}

// archiveHasBinary reports whether the release archive carries a regular file
// named name (matched by base name).
func archiveHasBinary(pkgPath, name string) (bool, error) {
	f, err := os.Open(pkgPath)
	if err != nil {
		return false, fmt.Errorf("open archive: %w", err)
	}
	defer f.Close()
	gz, err := gzip.NewReader(f)
	if err != nil {
		return false, fmt.Errorf("open gzip archive: %w", err)
	}
	defer gz.Close()
	tr := tar.NewReader(gz)
	for {
		hdr, err := tr.Next()
		if err == io.EOF {
			return false, nil
		}
		if err != nil {
			return false, fmt.Errorf("read tar archive: %w", err)
		}
		if hdr.Typeflag != tar.TypeReg && hdr.Typeflag != tar.TypeRegA {
			continue
		}
		if path.Base(strings.TrimSuffix(hdr.Name, "/")) == name {
			return true, nil
		}
	}
}

// extractBinary extracts the named binary (pierce-server / pierced) from the
// release archive into destDir.
func extractBinary(pkgPath, destDir, name string) (string, error) {
	f, err := os.Open(pkgPath)
	if err != nil {
		return "", fmt.Errorf("open archive: %w", err)
	}
	defer f.Close()
	gz, err := gzip.NewReader(f)
	if err != nil {
		return "", fmt.Errorf("open gzip archive: %w", err)
	}
	defer gz.Close()
	tr := tar.NewReader(gz)
	outPath := filepath.Join(destDir, name)
	for {
		hdr, err := tr.Next()
		if err == io.EOF {
			break
		}
		if err != nil {
			return "", fmt.Errorf("read tar archive: %w", err)
		}
		if hdr.Typeflag != tar.TypeReg && hdr.Typeflag != tar.TypeRegA {
			continue
		}
		if path.Base(strings.TrimSuffix(hdr.Name, "/")) != name {
			continue
		}
		mode := os.FileMode(0o755)
		if fi := hdr.FileInfo(); fi != nil && fi.Mode().Perm() != 0 {
			mode = fi.Mode().Perm() | 0o111
		}
		out, err := os.OpenFile(outPath, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, mode)
		if err != nil {
			return "", fmt.Errorf("create extracted binary: %w", err)
		}
		_, copyErr := io.Copy(out, tr)
		chmodErr := out.Chmod(mode)
		syncErr := out.Sync()
		closeErr := out.Close()
		if copyErr != nil {
			_ = os.Remove(outPath)
			return "", fmt.Errorf("extract %s: %w", name, copyErr)
		}
		if chmodErr != nil {
			_ = os.Remove(outPath)
			return "", fmt.Errorf("chmod extracted binary: %w", chmodErr)
		}
		if syncErr != nil {
			_ = os.Remove(outPath)
			return "", fmt.Errorf("sync extracted binary: %w", syncErr)
		}
		if closeErr != nil {
			_ = os.Remove(outPath)
			return "", fmt.Errorf("close extracted binary: %w", closeErr)
		}
		return outPath, nil
	}
	return "", fmt.Errorf("archive does not contain %s", name)
}

// installNewBinary atomically replaces binPath with newBinPath, keeping the
// previous binary at binPath+".bak" (and rotating older backups). The returned
// backupPath can be used to roll back if the new binary fails health checks.
func installNewBinary(newBinPath, binPath string, keepBackups int) (string, error) {
	binDir := filepath.Dir(binPath)
	if err := os.MkdirAll(binDir, 0o755); err != nil {
		return "", fmt.Errorf("create binary dir: %w", err)
	}
	tmp, err := os.CreateTemp(binDir, ".pierce-server-new-*")
	if err != nil {
		return "", fmt.Errorf("create temp binary: %w", err)
	}
	tmpPath := tmp.Name()
	cleanupTmp := true
	defer func() {
		if cleanupTmp {
			_ = os.Remove(tmpPath)
		}
	}()

	src, err := os.Open(newBinPath)
	if err != nil {
		_ = tmp.Close()
		return "", fmt.Errorf("open new binary: %w", err)
	}
	_, copyErr := io.Copy(tmp, src)
	_ = src.Close()
	if copyErr != nil {
		_ = tmp.Close()
		return "", fmt.Errorf("write temp binary: %w", copyErr)
	}
	mode := os.FileMode(0o755)
	if fi, err := os.Stat(newBinPath); err == nil && fi.Mode().Perm() != 0 {
		mode = fi.Mode().Perm() | 0o111
	}
	if err := tmp.Chmod(mode); err != nil {
		_ = tmp.Close()
		return "", fmt.Errorf("chmod temp binary: %w", err)
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return "", fmt.Errorf("sync temp binary: %w", err)
	}
	if err := tmp.Close(); err != nil {
		return "", fmt.Errorf("close temp binary: %w", err)
	}

	backupPath := binPath + ".bak"
	if err := rotateBackups(backupPath, keepBackups); err != nil {
		return "", err
	}
	if err := os.Rename(binPath, backupPath); err != nil {
		return "", fmt.Errorf("backup current binary: %w", err)
	}
	if err := os.Rename(tmpPath, binPath); err != nil {
		_ = os.Rename(backupPath, binPath)
		return "", fmt.Errorf("install new binary: %w", err)
	}
	cleanupTmp = false
	_ = syncDir(binDir)
	return backupPath, nil
}

func restoreBackup(binPath, backupPath string) error {
	backup, err := os.Open(backupPath)
	if err != nil {
		return fmt.Errorf("open backup: %w", err)
	}
	defer backup.Close()
	binDir := filepath.Dir(binPath)
	tmp, err := os.CreateTemp(binDir, ".pierce-rollback-*")
	if err != nil {
		return fmt.Errorf("create rollback temp: %w", err)
	}
	tmpPath := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpPath)
		}
	}()
	if _, err := io.Copy(tmp, backup); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("copy backup: %w", err)
	}
	mode := os.FileMode(0o755)
	if fi, err := backup.Stat(); err == nil && fi.Mode().Perm() != 0 {
		mode = fi.Mode().Perm() | 0o111
	}
	if err := tmp.Chmod(mode); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("chmod rollback temp: %w", err)
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("sync rollback temp: %w", err)
	}
	if err := tmp.Close(); err != nil {
		return fmt.Errorf("close rollback temp: %w", err)
	}
	if err := os.Rename(tmpPath, binPath); err != nil {
		return fmt.Errorf("restore backup: %w", err)
	}
	cleanup = false
	_ = syncDir(binDir)
	return nil
}

func rotateBackups(backupPath string, keep int) error {
	if keep <= 1 {
		for i := 0; i <= 64; i++ {
			p := backupPath
			if i > 0 {
				p = fmt.Sprintf("%s.%d", backupPath, i)
			}
			_ = os.Remove(p)
		}
		return nil
	}
	// Retain .bak plus .bak.1 ... .bak.(keep-1) after this update.
	for i := keep - 1; i <= 64; i++ {
		_ = os.Remove(fmt.Sprintf("%s.%d", backupPath, i))
	}
	for i := keep - 2; i >= 1; i-- {
		oldPath := fmt.Sprintf("%s.%d", backupPath, i)
		newPath := fmt.Sprintf("%s.%d", backupPath, i+1)
		if _, err := os.Stat(oldPath); err == nil {
			if err := os.Rename(oldPath, newPath); err != nil {
				return fmt.Errorf("rotate backup %s: %w", oldPath, err)
			}
		}
	}
	if _, err := os.Stat(backupPath); err == nil {
		if err := os.Rename(backupPath, backupPath+".1"); err != nil {
			return fmt.Errorf("rotate backup .bak: %w", err)
		}
	}
	return nil
}

func pruneBackups(backupPath string, keep int) {
	if keep <= 0 {
		_ = os.Remove(backupPath)
		for i := 1; i <= 64; i++ {
			_ = os.Remove(fmt.Sprintf("%s.%d", backupPath, i))
		}
		return
	}
	if keep == 1 {
		for i := 1; i <= 64; i++ {
			_ = os.Remove(fmt.Sprintf("%s.%d", backupPath, i))
		}
		return
	}
	for i := keep; i <= 64; i++ {
		_ = os.Remove(fmt.Sprintf("%s.%d", backupPath, i))
	}
}

func syncDir(dir string) error {
	d, err := os.Open(dir)
	if err != nil {
		return err
	}
	defer d.Close()
	return d.Sync()
}
