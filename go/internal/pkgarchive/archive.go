package pkgarchive

import (
	"archive/tar"
	"archive/zip"
	"compress/gzip"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"path/filepath"
	"strings"
	"time"
)

// Format is the detected archive container.
type Format string

const (
	FormatZip   Format = "zip"
	FormatTarGz Format = "tar.gz"
	FormatTar   Format = "tar"
)

// maxManifestBytes bounds the in-package manifest read (never trust the size
// advertised by the archive).
const maxManifestBytes = int64(4 << 20)

// Entry is one regular file found in the archive (path cleaned, relative).
type Entry struct {
	Name    string
	Base    string
	Mode    os.FileMode
	Size    int64
	ModTime time.Time
}

// Package is an opened update package with its parsed manifest.
type Package struct {
	Path     string
	Format   Format
	Manifest Manifest
	// Root is the directory that contains manifest.json ("" or "top/").
	Root    string
	Entries []Entry
}

// Open detects the archive format, finds and parses manifest.json, and lists
// the regular files. Every failure is a *Error with code bad_package.
func Open(p string) (*Package, error) {
	format, err := DetectFormat(p)
	if err != nil {
		return nil, err
	}
	entries, err := listEntries(p, format)
	if err != nil {
		return nil, err
	}
	manifestName, err := findManifest(entries)
	if err != nil {
		return nil, err
	}
	raw, err := readEntry(p, format, manifestName, maxManifestBytes)
	if err != nil {
		return nil, badf("cannot read manifest.json: %v", err)
	}
	var m Manifest
	if err := json.Unmarshal(raw, &m); err != nil {
		return nil, badf("manifest.json is not valid JSON: %v", err)
	}
	root := ""
	if dir := path.Dir(manifestName); dir != "." {
		root = dir + "/"
	}
	return &Package{Path: p, Format: format, Manifest: m, Root: root, Entries: entries}, nil
}

// DetectFormat inspects the first bytes: zip magic, gzip magic, otherwise the
// plain tar reader is attempted (a corrupt file fails while listing).
func DetectFormat(p string) (Format, error) {
	f, err := os.Open(p)
	if err != nil {
		return "", badf("cannot open package: %v", err)
	}
	defer f.Close()
	var head [512]byte
	n, _ := io.ReadFull(f, head[:])
	b := head[:n]
	switch {
	case len(b) >= 2 && b[0] == 'P' && b[1] == 'K':
		return FormatZip, nil
	case len(b) >= 2 && b[0] == 0x1f && b[1] == 0x8b:
		return FormatTarGz, nil
	default:
		return FormatTar, nil
	}
}

// HasBase reports whether the package carries a regular file whose base name is
// base under the manifest's root.
func (p *Package) HasBase(base string) bool {
	if p == nil {
		return false
	}
	for _, e := range p.Entries {
		rel := e.Name
		if p.Root != "" {
			if !strings.HasPrefix(e.Name, p.Root) {
				continue
			}
			rel = strings.TrimPrefix(e.Name, p.Root)
		}
		if path.Base(rel) == base {
			return true
		}
	}
	return false
}

// HasFile reports whether the package carries a regular file at rel, relative
// to the manifest root (e.g. "web/index.html").
func (p *Package) HasFile(rel string) bool {
	if p == nil {
		return false
	}
	want := p.Root + strings.TrimPrefix(filepath.ToSlash(strings.TrimSpace(rel)), "/")
	for _, e := range p.Entries {
		if e.Name == want {
			return true
		}
	}
	return false
}

// HasSubdir reports whether the package carries any regular file under
// <manifest root>/sub/.
func (p *Package) HasSubdir(sub string) bool {
	if p == nil {
		return false
	}
	sub = strings.Trim(strings.ReplaceAll(strings.TrimSpace(sub), "\\", "/"), "/")
	if sub == "" {
		return false
	}
	prefix := p.Root + sub + "/"
	for _, e := range p.Entries {
		if strings.HasPrefix(e.Name, prefix) {
			return true
		}
	}
	return false
}

// ExtractSubdir extracts every regular file under <manifest root>/sub into dest,
// preserving relative paths and permission bits. It is used to install the
// console's web/ tree from a server package.
func (p *Package) ExtractSubdir(sub, dest string) error {
	if p == nil {
		return badf("package is empty")
	}
	sub = strings.Trim(strings.ReplaceAll(strings.TrimSpace(sub), "\\", "/"), "/")
	if sub == "" {
		return badf("subdirectory is empty")
	}
	prefix := p.Root + sub + "/"
	if err := os.MkdirAll(dest, 0o755); err != nil {
		return err
	}
	extracted := 0
	err := forEachRegularFile(p.Path, p.Format, func(e Entry, r io.Reader) error {
		if !strings.HasPrefix(e.Name, prefix) {
			return nil
		}
		rel := strings.TrimPrefix(e.Name, prefix)
		if rel == "" {
			return nil
		}
		out := filepath.Join(dest, filepath.FromSlash(rel))
		if !withinDir(dest, out) {
			return badf("archive contains an unsafe path %q", e.Name)
		}
		if err := os.MkdirAll(filepath.Dir(out), 0o755); err != nil {
			return err
		}
		mode := e.Mode.Perm()
		if mode == 0 {
			mode = 0o644
		}
		f, err := os.OpenFile(out, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, mode)
		if err != nil {
			return err
		}
		_, copyErr := io.Copy(f, r)
		chmodErr := f.Chmod(mode)
		syncErr := f.Sync()
		closeErr := f.Close()
		switch {
		case copyErr != nil:
			_ = os.Remove(out)
			return copyErr
		case chmodErr != nil:
			return chmodErr
		case syncErr != nil:
			return syncErr
		case closeErr != nil:
			return closeErr
		}
		extracted++
		return nil
	})
	if err != nil {
		return err
	}
	if extracted == 0 {
		return badf("package has no %s/ directory", sub)
	}
	return nil
}

// withinDir reports whether target resolves inside base.
func withinDir(base, target string) bool {
	absBase, err := filepath.Abs(base)
	if err != nil {
		return false
	}
	absTarget, err := filepath.Abs(target)
	if err != nil {
		return false
	}
	rel, err := filepath.Rel(absBase, absTarget)
	if err != nil {
		return false
	}
	return rel != ".." && !strings.HasPrefix(rel, ".."+string(filepath.Separator))
}

// ConvertToTarGz rewrites the package as a deterministic .tar.gz at dest,
// preserving each regular file's path, mode and mtime. It writes a 0600 temp
// file next to dest and renames it into place.
func (p *Package) ConvertToTarGz(dest string) error {
	dir := filepath.Dir(dest)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return fmt.Errorf("create update_dir: %w", err)
	}
	tmp, err := os.CreateTemp(dir, ".pierce-pkg-*")
	if err != nil {
		return fmt.Errorf("create package temp file: %w", err)
	}
	tmpName := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpName)
		}
	}()
	if err := tmp.Chmod(0o600); err != nil {
		_ = tmp.Close()
		return err
	}
	gw := gzip.NewWriter(tmp)
	tw := tar.NewWriter(gw)
	err = forEachRegularFile(p.Path, p.Format, func(e Entry, r io.Reader) error {
		mode := e.Mode.Perm()
		if mode == 0 {
			mode = 0o644
		}
		modTime := e.ModTime
		if modTime.IsZero() {
			modTime = time.Now()
		}
		if err := tw.WriteHeader(&tar.Header{
			Name:     e.Name,
			Mode:     int64(mode),
			Size:     e.Size,
			ModTime:  modTime,
			Typeflag: tar.TypeReg,
		}); err != nil {
			return err
		}
		_, err := io.Copy(tw, io.LimitReader(r, e.Size))
		return err
	})
	if err == nil {
		if closeErr := tw.Close(); closeErr != nil {
			err = closeErr
		}
	}
	if err == nil {
		if closeErr := gw.Close(); closeErr != nil {
			err = closeErr
		}
	}
	if err == nil {
		if syncErr := tmp.Sync(); syncErr != nil {
			err = syncErr
		}
	}
	if closeErr := tmp.Close(); err == nil {
		err = closeErr
	}
	if err != nil {
		return err
	}
	if err := os.Rename(tmpName, dest); err != nil {
		return fmt.Errorf("install package: %w", err)
	}
	cleanup = false
	_ = syncDir(dir)
	return nil
}

// listEntries enumerates regular files with cleaned, relative names.
func listEntries(p string, format Format) ([]Entry, error) {
	out := make([]Entry, 0, 16)
	err := forEachRegularFile(p, format, func(e Entry, r io.Reader) error {
		out = append(out, e)
		return nil
	})
	if err != nil {
		return nil, err
	}
	return out, nil
}

// forEachRegularFile streams every regular file. Directories and links are
// skipped (the updater only ever extracts regular binaries).
func forEachRegularFile(p string, format Format, fn func(Entry, io.Reader) error) error {
	switch format {
	case FormatZip:
		zr, err := zip.OpenReader(p)
		if err != nil {
			return badf("cannot open zip: %v", err)
		}
		defer zr.Close()
		for _, f := range zr.File {
			if f.FileInfo().IsDir() || f.Mode()&os.ModeSymlink != 0 {
				continue
			}
			name, err := cleanArchivePath(f.Name)
			if err != nil {
				return err
			}
			rc, err := f.Open()
			if err != nil {
				return badf("cannot read %s: %v", f.Name, err)
			}
			e := Entry{
				Name:    name,
				Base:    path.Base(name),
				Mode:    f.Mode(),
				Size:    int64(f.UncompressedSize64),
				ModTime: f.Modified,
			}
			err = fn(e, rc)
			_ = rc.Close()
			if err != nil {
				return err
			}
		}
		return nil
	case FormatTarGz, FormatTar:
		f, err := os.Open(p)
		if err != nil {
			return badf("cannot open tar: %v", err)
		}
		defer f.Close()
		var r io.Reader = f
		if format == FormatTarGz {
			gz, err := gzip.NewReader(f)
			if err != nil {
				return badf("cannot open gzip: %v", err)
			}
			defer gz.Close()
			r = gz
		}
		tr := tar.NewReader(r)
		for {
			hdr, err := tr.Next()
			if errors.Is(err, io.EOF) {
				return nil
			}
			if err != nil {
				return badf("cannot read tar: %v", err)
			}
			if hdr.Typeflag != tar.TypeReg && hdr.Typeflag != tar.TypeRegA {
				continue
			}
			name, err := cleanArchivePath(hdr.Name)
			if err != nil {
				return err
			}
			mode := os.FileMode(0o644)
			if fi := hdr.FileInfo(); fi != nil && fi.Mode().Perm() != 0 {
				mode = fi.Mode()
			}
			e := Entry{
				Name:    name,
				Base:    path.Base(name),
				Mode:    mode,
				Size:    hdr.Size,
				ModTime: hdr.ModTime,
			}
			if err := fn(e, tr); err != nil {
				return err
			}
		}
	default:
		return badf("unsupported archive format")
	}
}

// readEntry reads one regular file by its cleaned name, bounded by limit.
func readEntry(p string, format Format, name string, limit int64) ([]byte, error) {
	var data []byte
	found := false
	err := forEachRegularFile(p, format, func(e Entry, r io.Reader) error {
		if e.Name != name {
			return nil
		}
		found = true
		b, err := io.ReadAll(io.LimitReader(r, limit+1))
		if err != nil {
			return err
		}
		if int64(len(b)) > limit {
			return badf("manifest.json is too large")
		}
		data = b
		return nil
	})
	if err != nil {
		return nil, err
	}
	if !found {
		return nil, badf("package has no manifest.json")
	}
	return data, nil
}

// findManifest picks the shallowest manifest.json; two at the same depth are
// ambiguous (the server package embeds a client archive, not a second root).
func findManifest(entries []Entry) (string, error) {
	best := ""
	bestDepth := -1
	ambiguous := false
	for _, e := range entries {
		if e.Base != "manifest.json" {
			continue
		}
		depth := strings.Count(e.Name, "/")
		switch {
		case bestDepth == -1 || depth < bestDepth:
			best = e.Name
			bestDepth = depth
			ambiguous = false
		case depth == bestDepth:
			ambiguous = true
		}
	}
	if best == "" {
		return "", badf("package has no manifest.json")
	}
	if ambiguous {
		return "", badf("package has more than one top-level manifest.json")
	}
	return best, nil
}

// cleanArchivePath rejects absolute paths and any ".." segment, then cleans.
func cleanArchivePath(raw string) (string, error) {
	name := strings.ReplaceAll(raw, "\\", "/")
	if name == "" || strings.HasPrefix(name, "/") || hasDotDot(name) {
		return "", badf("archive contains an unsafe path %q", raw)
	}
	name = path.Clean(name)
	if name == "." || name == ".." || strings.HasPrefix(name, "../") {
		return "", badf("archive contains an unsafe path %q", raw)
	}
	return name, nil
}

func hasDotDot(p string) bool {
	for _, seg := range strings.Split(p, "/") {
		if seg == ".." {
			return true
		}
	}
	return false
}

func syncDir(dir string) error {
	d, err := os.Open(dir)
	if err != nil {
		return err
	}
	defer d.Close()
	return d.Sync()
}
