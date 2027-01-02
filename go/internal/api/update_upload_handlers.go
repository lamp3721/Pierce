package api

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"mime/multipart"
	"net/http"
	"os"
	"path/filepath"
	"strings"

	"pierce/pierced/internal/pkgarchive"
	"pierce/pierced/internal/store"
	"pierce/pierced/internal/supervisor"
	"pierce/pierced/internal/updater"
	"pierce/pierced/internal/version"
)

// maxUploadBytes is the hard limit for the uploaded archive (256 MiB).
const maxUploadBytes = int64(256 << 20)

var errUploadTooLarge = errors.New("package exceeds 256 MiB")

type uploadResult struct {
	Kind      string `json:"kind"`
	Version   string `json:"version"`
	Target    string `json:"target"`
	SHA256    string `json:"sha256"`
	Size      int64  `json:"size"`
	Filename  string `json:"filename"`
	Triggered bool   `json:"triggered"`
	// State/Stage are the updater's values at response time so the console can
	// show "triggered, installing/restarting/pushing" immediately.
	State   string `json:"state"`
	Stage   string `json:"stage,omitempty"`
	Note    string `json:"note,omitempty"`
	Warning string `json:"warning,omitempty"`
	Pushed  *int   `json:"pushed,omitempty"`
	Skipped *int   `json:"skipped,omitempty"`
}

// setUpdateStage records the updater's in-flight phase; a no-op without one.
func (s *Server) setUpdateStage(stage string) {
	if s.updater != nil {
		s.updater.SetStage(stage)
	}
}

// handleUpdateUpload handles POST /api/update/upload (multipart kind + file).
// It validates the in-package manifest, normalises the archive to .tar.gz in
// update_dir, then triggers the server self-update or a client batch push.
func (s *Server) handleUpdateUpload(w http.ResponseWriter, r *http.Request) {
	if !s.uploadMu.TryLock() {
		writeError(w, http.StatusConflict, "update_in_progress", "another upload is already in progress")
		return
	}
	defer s.uploadMu.Unlock()
	// Bound the whole multipart body (the file part has its own exact 256 MiB
	// check; this keeps a huge non-file field from being buffered/discarded
	// forever). A little slack covers multipart headers/boundaries.
	r.Body = http.MaxBytesReader(w, r.Body, maxUploadBytes+(8<<20))
	if st := s.versionStatus(); st.State == updater.StateInstalling {
		writeError(w, http.StatusConflict, "update_in_progress", "an update is already in progress")
		return
	}

	kind, tmpPath, err := s.readUpload(r)
	if err != nil {
		if errors.Is(err, errUploadTooLarge) {
			writeError(w, http.StatusRequestEntityTooLarge, "payload_too_large", "package exceeds 256 MiB")
			return
		}
		writeError(w, http.StatusBadRequest, "invalid_request", err.Error())
		return
	}
	defer os.Remove(tmpPath)
	kind = strings.TrimSpace(kind)
	if kind != pkgarchive.KindServer && kind != pkgarchive.KindClient {
		writeError(w, http.StatusBadRequest, "invalid_request", `kind must be "server" or "client"`)
		return
	}

	// From here on the package is being unpacked and validated.
	s.setUpdateStage(updater.StageValidating)
	pkg, err := pkgarchive.Open(tmpPath)
	if err != nil {
		s.setUpdateStage("")
		s.writePackageError(w, err)
		return
	}
	localTarget := updater.CurrentTargetID()
	if s.updater != nil {
		localTarget = s.updater.TargetID()
	}
	// Compare against the running truth, not the compile-time constants: the
	// updater's status/options are what a self-updated process and tests set.
	current := version.Version
	if kind == pkgarchive.KindClient {
		current = version.ClientVersion
	}
	if s.updater != nil {
		if kind == pkgarchive.KindClient {
			current = s.updater.ClientVersion()
		} else {
			current = s.updater.CurrentVersion()
		}
	}
	if err := pkg.Validate(kind, localTarget, current); err != nil {
		s.log.Warn("update package rejected", "kind", kind, "err", err)
		s.setUpdateStage("")
		s.writePackageError(w, err)
		return
	}

	dir, note, err := s.prepareUploadDir()
	if err != nil {
		s.log.Error("prepare update_dir for upload failed", "err", err)
		s.setUpdateStage("")
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to prepare update_dir")
		return
	}
	uploadVersion := strings.TrimSpace(pkg.Manifest.Version)
	uploadTarget := strings.TrimSpace(pkg.Manifest.Target)
	filename := fmt.Sprintf("pierce-%s-%s-%s.tar.gz", kind, uploadVersion, uploadTarget)
	dest := filepath.Join(dir, filename)
	if err := pkg.ConvertToTarGz(dest); err != nil {
		s.log.Error("normalise uploaded package failed", "err", err)
		s.setUpdateStage("")
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to store package")
		return
	}
	sum, size, err := fileDigest(dest)
	if err != nil {
		s.log.Error("hash uploaded package failed", "err", err)
		s.setUpdateStage("")
		writeError(w, http.StatusInternalServerError, "internal_error", "failed to store package")
		return
	}

	res := uploadResult{
		Kind: kind, Version: uploadVersion, Target: uploadTarget,
		SHA256: sum, Size: size, Filename: filename, Note: note,
	}
	if kind == pkgarchive.KindServer {
		if s.updater != nil {
			res.Triggered = s.updater.InstallLocal(r.Context())
			if !res.Triggered {
				// Already up to date / older package / another install running:
				// no install will progress, so drop the validating stage.
				s.setUpdateStage("")
			}
		}
		if !res.Triggered {
			res.Warning = "package stored, but no installation was started (already up to date, older package, or an install is in progress)"
		}
	} else {
		// Make the updater see the freshly stored package (local-only source).
		if s.updater != nil {
			s.updater.SetUpdateDir(dir)
			s.updater.RefreshLocal()
		}
		// Client packages are pushed synchronously; the stage is observable via
		// /api/version + SSE while the push runs and cleared when it finishes.
		s.setUpdateStage(updater.StagePushing)
		pushed, skipped, warning := s.pushUploadedClient(r)
		s.setUpdateStage("")
		res.Pushed, res.Skipped = &pushed, &skipped
		if warning != "" {
			res.Warning = warning
		} else {
			res.Triggered = true
		}
	}
	// Report the in-flight state/stage so the console can show what happens next.
	st := s.versionStatus()
	res.State = st.State
	res.Stage = st.Stage
	writeJSON(w, http.StatusAccepted, struct {
		Upload uploadResult `json:"upload"`
	}{Upload: res})
}

// pushUploadedClient sends the client update directive to every online client.
// The uploaded package is already in update_dir, so ClientAsset resolves the
// local package first (never the GitHub manifest). An unreachable
// update_base_url is reported as a warning, not a failed upload.
func (s *Server) pushUploadedClient(r *http.Request) (pushed, skipped int, warning string) {
	if s.updater == nil {
		return 0, 0, "auto-update is not configured on this server"
	}
	directive, err := s.uploadedClientDirective(r)
	if err != nil {
		// Nothing could be pushed; still report how many clients are offline so
		// the console can show "0 pushed, N offline" alongside the warning.
		_, offline := s.clientCounts()
		if errors.Is(err, updater.ErrUpdateBaseUnreachable) {
			return 0, offline, fmt.Sprintf("%v；包已保存。客户端要能访问 update_base_url，请把它设置为 http://<局域网或公网地址>:<端口> 后重新点击下发", err)
		}
		return 0, offline, "package stored, but triggering the client update failed: " + err.Error()
	}
	requested, skip, err := s.queueClientUpdatesOnline(directive)
	if err != nil {
		return 0, 0, "package stored, but listing clients failed: " + err.Error()
	}
	if applyErr := s.applyConfig(); applyErr != nil {
		return requested, len(skip), "package stored and directives queued, but the data plane did not acknowledge: " + applyErr.Error()
	}
	return requested, len(skip), ""
}

// uploadedClientDirective builds the update directive strictly from the
// package just stored in update_dir (local-first). It never falls back to the
// GitHub manifest: an uploaded client package means this server is the download
// source. An unreachable update_base_url is returned as-is so the caller can
// turn it into a warning.
func (s *Server) uploadedClientDirective(r *http.Request) (supervisor.ClientUpdateDirective, error) {
	if s.updater == nil {
		return supervisor.ClientUpdateDirective{}, updater.ErrUpdateDisabled
	}
	targetID := s.updater.TargetID()
	base := s.updateBaseURL(r)
	index, err := s.updater.LocalIndex()
	if err != nil {
		return supervisor.ClientUpdateDirective{}, err
	}
	version, _, asset, ok := index.LocalClientAsset(targetID, base)
	if !ok {
		return supervisor.ClientUpdateDirective{}, fmt.Errorf("uploaded client package for target %s was not found in update_dir", targetID)
	}
	if err := updater.CheckUpdateBaseReachable(base); err != nil {
		return supervisor.ClientUpdateDirective{}, err
	}
	return supervisor.ClientUpdateDirective{
		Version:    version,
		URL:        asset.URL,
		SHA256:     asset.SHA256,
		Size:       asset.Size,
		TimeoutSec: updater.ClientDirectiveTimeout(asset.Size),
	}, nil
}

// clientCounts reports how many clients are online/offline in the latest
// data-plane snapshot.
func (s *Server) clientCounts() (online, offline int) {
	clients, err := s.store.ListClients()
	if err != nil {
		return 0, 0
	}
	state := s.supervisorState()
	for _, c := range clients {
		if cs, ok := state.Stats.Clients[c.ID]; ok && cs.Online {
			online++
		} else {
			offline++
		}
	}
	return online, offline
}

// readUpload streams the multipart kind/file fields into a 0600 temp file.
func (s *Server) readUpload(r *http.Request) (kind, tmpPath string, err error) {
	mr, err := r.MultipartReader()
	if err != nil {
		return "", "", errors.New("request must be multipart/form-data")
	}
	cleanup := func() {
		if tmpPath != "" {
			_ = os.Remove(tmpPath)
			tmpPath = ""
		}
	}
	for {
		part, partErr := mr.NextPart()
		if errors.Is(partErr, io.EOF) {
			break
		}
		if partErr != nil {
			var maxErr *http.MaxBytesError
			if errors.As(partErr, &maxErr) {
				cleanup()
				return "", "", errUploadTooLarge
			}
			cleanup()
			return "", "", errors.New("invalid multipart body")
		}
		switch part.FormName() {
		case "kind":
			b, rerr := io.ReadAll(io.LimitReader(part, 64))
			if rerr != nil {
				_ = part.Close()
				cleanup()
				return "", "", errors.New("cannot read kind field")
			}
			kind = strings.TrimSpace(string(b))
		case "file":
			if tmpPath != "" {
				_, _ = io.Copy(io.Discard, part)
				_ = part.Close()
				continue
			}
			p, rerr := s.saveUploadedFile(part)
			if rerr != nil {
				_ = part.Close()
				cleanup()
				return "", "", rerr
			}
			tmpPath = p
		default:
			_, _ = io.Copy(io.Discard, part)
		}
		_ = part.Close()
	}
	if tmpPath == "" {
		return "", "", errors.New("file is required")
	}
	return kind, tmpPath, nil
}

func (s *Server) saveUploadedFile(part *multipart.Part) (string, error) {
	dir := ""
	if s.cfg != nil {
		dir = strings.TrimSpace(s.cfg.DataDir)
	}
	if dir == "" {
		dir = os.TempDir()
	}
	f, err := os.CreateTemp(dir, ".pierce-upload-*")
	if err != nil {
		return "", fmt.Errorf("store upload: %w", err)
	}
	name := f.Name()
	ok := false
	defer func() {
		if !ok {
			_ = f.Close()
			_ = os.Remove(name)
		}
	}()
	if err := f.Chmod(0o600); err != nil {
		return "", fmt.Errorf("secure upload: %w", err)
	}
	n, err := io.Copy(f, io.LimitReader(part, maxUploadBytes+1))
	if err != nil {
		return "", fmt.Errorf("read upload: %w", err)
	}
	if n > maxUploadBytes {
		return "", errUploadTooLarge
	}
	if err := f.Sync(); err != nil {
		return "", fmt.Errorf("sync upload: %w", err)
	}
	if err := f.Close(); err != nil {
		return "", fmt.Errorf("close upload: %w", err)
	}
	ok = true
	return name, nil
}

// prepareUploadDir resolves update_dir, falling back to <data_dir>/update and
// persisting that choice (the response note explains it).
func (s *Server) prepareUploadDir() (dir, note string, err error) {
	dir = strings.TrimSpace(s.updateDir())
	if dir != "" {
		if err := ensureUpdateDir(dir); err != nil {
			return "", "", err
		}
		return dir, "", nil
	}
	if s.cfg == nil || strings.TrimSpace(s.cfg.DataDir) == "" {
		return "", "", errors.New("data_dir is empty")
	}
	dir = filepath.Join(s.cfg.DataDir, "update")
	if err := ensureUpdateDir(dir); err != nil {
		return "", "", err
	}
	if s.store != nil {
		if err := s.store.SaveSettings(map[string]string{store.SettingUpdateDir: dir}); err != nil {
			return "", "", fmt.Errorf("persist update_dir: %w", err)
		}
	}
	if s.updater != nil {
		s.updater.SetUpdateDir(dir)
	}
	s.syncUpdateSettings()
	return dir, "update_dir was empty; stored packages in " + dir, nil
}

func ensureUpdateDir(dir string) error {
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	return os.Chmod(dir, 0o700)
}

func (s *Server) writePackageError(w http.ResponseWriter, err error) {
	var pe *pkgarchive.Error
	if errors.As(err, &pe) {
		writeError(w, http.StatusBadRequest, pe.Code, pe.Message)
		return
	}
	s.log.Warn("package validation failed", "err", err)
	writeError(w, http.StatusBadRequest, "bad_package", err.Error())
}

func fileDigest(path string) (string, int64, error) {
	f, err := os.Open(path)
	if err != nil {
		return "", 0, err
	}
	defer f.Close()
	h := sha256.New()
	n, err := io.Copy(h, f)
	if err != nil {
		return "", 0, err
	}
	return hex.EncodeToString(h.Sum(nil)), n, nil
}
