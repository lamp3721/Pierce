package pkgarchive

import (
	"archive/tar"
	"archive/zip"
	"compress/gzip"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

type testEntry struct {
	name string
	data []byte
	mode os.FileMode
}

func manifestBytes(t *testing.T, m Manifest) []byte {
	t.Helper()
	b, err := MarshalManifest(m)
	if err != nil {
		t.Fatalf("marshal manifest: %v", err)
	}
	return b
}

func writeTarGz(t *testing.T, path string, entries []testEntry) {
	t.Helper()
	writeTar(t, path, true, entries)
}

func writePlainTar(t *testing.T, path string, entries []testEntry) {
	t.Helper()
	writeTar(t, path, false, entries)
}

func writeTar(t *testing.T, path string, gz bool, entries []testEntry) {
	t.Helper()
	f, err := os.Create(path)
	if err != nil {
		t.Fatalf("create tar: %v", err)
	}
	var w io.Writer = f
	var gzw *gzip.Writer
	if gz {
		gzw = gzip.NewWriter(f)
		w = gzw
	}
	tw := tar.NewWriter(w)
	for _, e := range entries {
		if err := tw.WriteHeader(&tar.Header{
			Name: e.name, Mode: int64(e.mode.Perm()), Size: int64(len(e.data)),
			ModTime: time.Unix(1700000000, 0), Typeflag: tar.TypeReg,
		}); err != nil {
			t.Fatalf("tar header %s: %v", e.name, err)
		}
		if _, err := tw.Write(e.data); err != nil {
			t.Fatalf("tar write %s: %v", e.name, err)
		}
	}
	if err := tw.Close(); err != nil {
		t.Fatalf("tar close: %v", err)
	}
	if gzw != nil {
		if err := gzw.Close(); err != nil {
			t.Fatalf("gzip close: %v", err)
		}
	}
	if err := f.Close(); err != nil {
		t.Fatalf("close tar: %v", err)
	}
}

func writeZip(t *testing.T, path string, entries []testEntry) {
	t.Helper()
	f, err := os.Create(path)
	if err != nil {
		t.Fatalf("create zip: %v", err)
	}
	zw := zip.NewWriter(f)
	for _, e := range entries {
		hdr := &zip.FileHeader{Name: e.name, Method: zip.Deflate}
		hdr.SetMode(e.mode)
		hdr.Modified = time.Unix(1700000000, 0)
		w, err := zw.CreateHeader(hdr)
		if err != nil {
			t.Fatalf("zip header %s: %v", e.name, err)
		}
		if _, err := w.Write(e.data); err != nil {
			t.Fatalf("zip write %s: %v", e.name, err)
		}
	}
	if err := zw.Close(); err != nil {
		t.Fatalf("zip close: %v", err)
	}
	if err := f.Close(); err != nil {
		t.Fatalf("close zip: %v", err)
	}
}

func serverManifest(version, target string, files ...string) Manifest {
	return Manifest{Package: "pierce", Kind: KindServer, Version: version, Target: target, Files: files}
}

func clientManifest(version, target string, files ...string) Manifest {
	return Manifest{Package: "pierce", Kind: KindClient, Version: version, Target: target, Files: files}
}

func TestOpenAndValidateServerTarGz(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "server.tar.gz")
	prefix := "pierce-server-v3.5.0-linux-x86_64/"
	writeTarGz(t, path, []testEntry{
		{prefix + "manifest.json", manifestBytes(t, serverManifest("v3.5.0", "linux-x86_64", "pierce-server", "pierced")), 0o644},
		{prefix + "pierce-server", []byte("server"), 0o755},
		{prefix + "pierced", []byte("self"), 0o755},
	})

	pkg, err := Open(path)
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	if pkg.Root != prefix {
		t.Fatalf("root = %q, want %q", pkg.Root, prefix)
	}
	if err := pkg.VerifyKind(KindServer); err != nil {
		t.Fatalf("verify kind: %v", err)
	}
	if err := pkg.Validate(KindServer, "linux-x86_64", "v3.4.0"); err != nil {
		t.Fatalf("validate: %v", err)
	}
}

func TestOpenAndValidateClientZipAtRoot(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "client.zip")
	writeZip(t, path, []testEntry{
		{"manifest.json", manifestBytes(t, clientManifest("v3.5.0", "linux-x86_64", "pierce-client")), 0o644},
		{"pierce-client", []byte("client"), 0o755},
	})
	pkg, err := Open(path)
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	if pkg.Root != "" {
		t.Fatalf("root = %q, want empty", pkg.Root)
	}
	if err := pkg.Validate(KindClient, "linux-x86_64", "v3.4.0"); err != nil {
		t.Fatalf("validate: %v", err)
	}
}

func TestPlainTarIsSupported(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "client.tar")
	writePlainTar(t, path, []testEntry{
		{"manifest.json", manifestBytes(t, clientManifest("v3.5.0", "linux-x86_64", "pierce-client")), 0o644},
		{"pierce-client", []byte("client"), 0o755},
	})
	pkg, err := Open(path)
	if err != nil {
		t.Fatalf("open plain tar: %v", err)
	}
	if pkg.Format != FormatTar {
		t.Fatalf("format = %q, want tar", pkg.Format)
	}
	if err := pkg.Validate(KindClient, "linux-x86_64", "v3.4.0"); err != nil {
		t.Fatalf("validate: %v", err)
	}
}

func TestMissingManifest(t *testing.T) {
	path := filepath.Join(t.TempDir(), "x.tar.gz")
	writeTarGz(t, path, []testEntry{{"pierce-server", []byte("x"), 0o755}})
	_, err := Open(path)
	requireCode(t, err, "bad_package")
	if !strings.Contains(err.Error(), "manifest.json") {
		t.Fatalf("message = %q, want manifest mention", err.Error())
	}
}

func TestMissingRequiredFile(t *testing.T) {
	path := filepath.Join(t.TempDir(), "x.tar.gz")
	writeTarGz(t, path, []testEntry{
		{"manifest.json", manifestBytes(t, serverManifest("v3.5.0", "linux-x86_64", "pierce-server", "pierced")), 0o644},
		{"pierce-server", []byte("x"), 0o755},
	})
	pkg, err := Open(path)
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	err = pkg.Validate(KindServer, "linux-x86_64", "v3.4.0")
	requireCode(t, err, "bad_package")
	if !strings.Contains(err.Error(), "pierced") {
		t.Fatalf("message = %q, want missing file name", err.Error())
	}
}

func TestKindMismatch(t *testing.T) {
	path := filepath.Join(t.TempDir(), "client.tar.gz")
	writeTarGz(t, path, []testEntry{
		{"manifest.json", manifestBytes(t, clientManifest("v3.5.0", "linux-x86_64", "pierce-client")), 0o644},
		{"pierce-client", []byte("x"), 0o755},
	})
	pkg, err := Open(path)
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	err = pkg.Validate(KindServer, "linux-x86_64", "v3.4.0")
	requireCode(t, err, "wrong_package_kind")
	if !strings.Contains(err.Error(), "client package cannot update the server") {
		t.Fatalf("message = %q, want explicit kind explanation", err.Error())
	}
	if err := pkg.VerifyKind(KindServer); err == nil {
		t.Fatal("install-side kind check must reject a client package")
	} else {
		requireCode(t, err, "wrong_package_kind")
	}
}

func TestTargetMismatch(t *testing.T) {
	path := filepath.Join(t.TempDir(), "server.tar.gz")
	writeTarGz(t, path, []testEntry{
		{"manifest.json", manifestBytes(t, serverManifest("v3.5.0", "linux-aarch64", "pierce-server", "pierced")), 0o644},
		{"pierce-server", []byte("x"), 0o755},
		{"pierced", []byte("x"), 0o755},
	})
	pkg, err := Open(path)
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	err = pkg.Validate(KindServer, "linux-x86_64", "v3.4.0")
	requireCode(t, err, "wrong_target")

	// Unknown target ids are rejected too.
	m2 := Manifest{Kind: KindClient, Version: "v3.5.0", Target: "solaris-sparc", Files: []string{"pierce-client"}}
	err = (&Package{Manifest: m2, Entries: []Entry{{Name: "pierce-client", Base: "pierce-client"}}}).Validate(KindClient, "linux-x86_64", "v3.4.0")
	requireCode(t, err, "wrong_target")
}

func TestVersionRules(t *testing.T) {
	pkgFor := func(kind, version string) *Package {
		files := []string{"pierce-client"}
		entries := []Entry{{Name: "pierce-client", Base: "pierce-client"}}
		if kind == KindServer {
			files = []string{"pierce-server", "pierced"}
			entries = []Entry{
				{Name: "pierce-server", Base: "pierce-server"},
				{Name: "pierced", Base: "pierced"},
			}
		}
		return &Package{
			Manifest: Manifest{Kind: kind, Version: version, Target: "linux-x86_64", Files: files},
			Entries:  entries,
		}
	}

	// Client: equal and newer are allowed (same-version push to older clients).
	for _, v := range []string{"v3.4.0", "v3.5.0"} {
		if err := pkgFor(KindClient, v).Validate(KindClient, "linux-x86_64", "v3.4.0"); err != nil {
			t.Fatalf("client %s should be accepted against v3.4.0: %v", v, err)
		}
	}
	// Client: older is rejected with a clear message.
	err := pkgFor(KindClient, "v3.3.0").Validate(KindClient, "linux-x86_64", "v3.4.0")
	requireCode(t, err, "version_not_newer")
	if !strings.Contains(err.Error(), "is older than the current client version v3.4.0; upload a newer package") {
		t.Fatalf("client older message = %q", err.Error())
	}

	// Server: must be strictly newer; equal and older are rejected.
	if err := pkgFor(KindServer, "v3.5.0").Validate(KindServer, "linux-x86_64", "v3.4.0"); err != nil {
		t.Fatalf("newer server should be accepted: %v", err)
	}
	for _, v := range []string{"v3.4.0", "v3.3.0"} {
		err := pkgFor(KindServer, v).Validate(KindServer, "linux-x86_64", "v3.4.0")
		requireCode(t, err, "version_not_newer")
	}

	// Invalid version format is still a bad_package.
	invalid := &Package{Manifest: Manifest{Kind: KindClient, Version: "3.5", Target: "linux-x86_64", Files: []string{"pierce-client"}},
		Entries: []Entry{{Name: "pierce-client", Base: "pierce-client"}}}
	err = invalid.Validate(KindClient, "linux-x86_64", "v3.4.0")
	requireCode(t, err, "bad_package")
}

func TestConvertZipPreservesExecutableBit(t *testing.T) {
	dir := t.TempDir()
	src := filepath.Join(dir, "client.zip")
	writeZip(t, src, []testEntry{
		{"pkg/manifest.json", manifestBytes(t, clientManifest("v3.5.0", "linux-x86_64", "pierce-client")), 0o644},
		{"pkg/pierce-client", []byte("binary"), 0o755},
	})
	pkg, err := Open(src)
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	dest := filepath.Join(dir, "out", "pierce-client-v3.5.0-linux-x86_64.tar.gz")
	if err := pkg.ConvertToTarGz(dest); err != nil {
		t.Fatalf("convert: %v", err)
	}

	// The converted package must still open/validate.
	converted, err := Open(dest)
	if err != nil {
		t.Fatalf("open converted: %v", err)
	}
	if err := converted.Validate(KindClient, "linux-x86_64", "v3.4.0"); err != nil {
		t.Fatalf("validate converted: %v", err)
	}
	// And the executable bit is preserved in the tar.gz entry.
	f, err := os.Open(dest)
	if err != nil {
		t.Fatalf("open tar.gz: %v", err)
	}
	defer f.Close()
	gz, err := gzip.NewReader(f)
	if err != nil {
		t.Fatalf("gzip: %v", err)
	}
	defer gz.Close()
	tr := tar.NewReader(gz)
	found := false
	for {
		hdr, err := tr.Next()
		if err != nil {
			break
		}
		if strings.HasSuffix(hdr.Name, "/pierce-client") || hdr.Name == "pierce-client" {
			if hdr.FileInfo().Mode().Perm()&0o111 == 0 {
				t.Fatalf("executable bit lost: mode=%o", hdr.FileInfo().Mode().Perm())
			}
			found = true
		}
	}
	if !found {
		t.Fatal("converted tar.gz is missing pierce-client")
	}
}

func TestUnsafePathRejected(t *testing.T) {
	path := filepath.Join(t.TempDir(), "evil.tar.gz")
	writeTarGz(t, path, []testEntry{
		{"manifest.json", manifestBytes(t, clientManifest("v3.5.0", "linux-x86_64", "pierce-client")), 0o644},
		{"../evil", []byte("x"), 0o755},
	})
	_, err := Open(path)
	requireCode(t, err, "bad_package")
}

func requireCode(t *testing.T, err error, code string) {
	t.Helper()
	if err == nil {
		t.Fatalf("expected error with code %s, got nil", code)
	}
	e, ok := err.(*Error)
	if !ok {
		t.Fatalf("error type = %T (%v), want *pkgarchive.Error", err, err)
	}
	if e.Code != code {
		t.Fatalf("error code = %q, want %q (message %q)", e.Code, code, e.Message)
	}
}

func TestExtractSubdir(t *testing.T) {
	path := filepath.Join(t.TempDir(), "server.tar.gz")
	prefix := "pkg/"
	writeTarGz(t, path, []testEntry{
		{prefix + "manifest.json", manifestBytes(t, serverManifest("v3.5.0", "linux-x86_64", "pierce-server", "pierced")), 0o644},
		{prefix + "pierce-server", []byte("server"), 0o755},
		{prefix + "web/index.html", []byte("<html>new</html>"), 0o644},
		{prefix + "web/assets/app.js", []byte("console.log('new')"), 0o644},
	})
	pkg, err := Open(path)
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	if !pkg.HasSubdir("web") || !pkg.HasFile("web/index.html") {
		t.Fatalf("web/ detection failed")
	}
	dest := filepath.Join(t.TempDir(), "out")
	if err := pkg.ExtractSubdir("web", dest); err != nil {
		t.Fatalf("extract: %v", err)
	}
	if got, _ := os.ReadFile(filepath.Join(dest, "index.html")); string(got) != "<html>new</html>" {
		t.Fatalf("index = %q", got)
	}
	if got, _ := os.ReadFile(filepath.Join(dest, "assets", "app.js")); string(got) != "console.log('new')" {
		t.Fatalf("asset = %q", got)
	}
	if _, err := os.Stat(filepath.Join(dest, "pierce-server")); !os.IsNotExist(err) {
		t.Fatalf("files outside web/ must not be extracted: %v", err)
	}
}
