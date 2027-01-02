// Package updater installs server updates from packages placed in update_dir.
// There is no remote manifest or automatic download: the console uploads a
// package and the control plane installs it locally.
package updater

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"pierce/pierced/internal/version"
)

// Installation states exposed via /api/version and SSE.
const (
	StateIdle       = "idle"
	StateInstalling = "installing"
	StateUpdated    = "updated"
	StateFailed     = "failed"
	StateRolledBack = "rolled_back"
)

// Update stages expose where an update currently is. They are informational
// (the authoritative outcome is State) and are cleared whenever State reaches a
// terminal value (idle / updated / failed / rolled_back).
const (
	StageValidating = "validating" // uploaded package is being unpacked/checked
	StageInstalling = "installing" // binary/web is being swapped
	StageRestarting = "restarting" // swapped; waiting for restart + health gate
	StagePushing    = "pushing"    // client package stored; pushing to clients
)

// Client directive timeouts: 600s base, scaled linearly with package size
// (about 1 MiB/s), capped at 3600s.
const (
	clientDirectiveBaseTimeout = 600 * time.Second
	clientDirectiveMaxTimeout  = 3600 * time.Second
)

// Supervisor is the subset of supervisor.Supervisor required by the updater.
type Supervisor interface {
	Restart(ctx context.Context, timeout time.Duration) error
	// Stop gracefully stops the data plane before a control-plane self-update
	// exits with code 76 (os.Exit skips the normal shutdown path).
	Stop(ctx context.Context) error
}

// Options configures an Updater.
type Options struct {
	KeepBackups int
	// CurrentVersion is the running server version (defaults to version.Version).
	CurrentVersion string
	// ClientVersion is the client release this server knows about (defaults to
	// version.ClientVersion); it is the baseline for uploaded client packages.
	ClientVersion string
	BinaryPath    string
	TargetID      string
	HealthTimeout time.Duration
	Supervisor    Supervisor
	Logger        *slog.Logger
	// UpdateDir holds uploaded release archives; empty disables installing.
	UpdateDir string
	// DataDir hosts update_pending.json shared with the launcher.
	DataDir string
	// WebDir is the console's static directory. A server package carrying web/
	// replaces it during self-update (empty disables web installation).
	WebDir string
	// SelfPath is the running pierced binary replaced during a control-plane
	// self-update (defaults to os.Executable()).
	SelfPath string
	// ExitFunc terminates the process after a control-plane swap (default os.Exit).
	ExitFunc func(int)
}

// Status is the update status exposed by /api/version and SSE.
type Status struct {
	State               string `json:"state"`
	Stage               string `json:"stage,omitempty"`
	CurrentVersion      string `json:"current_version"`
	LatestVersion       string `json:"latest_version"`
	LatestClientVersion string `json:"latest_client_version"`
	LastUpdatedAt       int64  `json:"last_updated_at"`
	LastError           string `json:"last_error"`
	Note                string `json:"note"`
}

// DefaultStatus returns the status used when no updater is attached.
func DefaultStatus(currentVersion string) Status {
	if strings.TrimSpace(currentVersion) == "" {
		currentVersion = version.Version
	}
	return Status{State: StateIdle, CurrentVersion: currentVersion}
}

// Updater installs packages found in update_dir.
type Updater struct {
	opts Options
	log  *slog.Logger

	// Runtime-updatable settings (console settings override the TOML defaults).
	srcMu       sync.RWMutex
	updateDir   string
	keepBackups int

	mu         sync.Mutex
	status     Status
	subs       map[chan Status]struct{}
	installing bool
}

// New creates an Updater.
func New(opts Options) *Updater {
	log := opts.Logger
	if log == nil {
		log = slog.Default()
	}
	if opts.CurrentVersion == "" {
		opts.CurrentVersion = version.Version
	}
	if strings.TrimSpace(opts.ClientVersion) == "" {
		opts.ClientVersion = version.ClientVersion
	}
	if opts.HealthTimeout <= 0 {
		opts.HealthTimeout = 30 * time.Second
	}
	if opts.TargetID == "" {
		opts.TargetID = CurrentTargetID()
	}
	if opts.KeepBackups < 0 {
		opts.KeepBackups = 0
	}
	if opts.BinaryPath != "" {
		if abs, err := filepath.Abs(opts.BinaryPath); err == nil {
			opts.BinaryPath = abs
		}
	}
	opts.UpdateDir = strings.TrimSpace(opts.UpdateDir)
	if opts.SelfPath == "" {
		if exe, err := os.Executable(); err == nil {
			if real, err := filepath.EvalSymlinks(exe); err == nil {
				exe = real
			}
			opts.SelfPath = exe
		}
	}
	if opts.SelfPath != "" {
		if abs, err := filepath.Abs(opts.SelfPath); err == nil {
			opts.SelfPath = abs
		}
	}
	if opts.ExitFunc == nil {
		opts.ExitFunc = os.Exit
	}
	return &Updater{
		opts:        opts,
		log:         log,
		updateDir:   opts.UpdateDir,
		keepBackups: opts.KeepBackups,
		status:      DefaultStatus(opts.CurrentVersion),
		subs:        make(map[chan Status]struct{}),
	}
}

// CurrentVersion returns the running server version. The live status wins (it
// is advanced after a successful self-update); it falls back to the configured
// version and finally the compile-time default.
func (u *Updater) CurrentVersion() string {
	if u == nil {
		return version.Version
	}
	if st := u.Status(); strings.TrimSpace(st.CurrentVersion) != "" {
		return st.CurrentVersion
	}
	if v := strings.TrimSpace(u.opts.CurrentVersion); v != "" {
		return v
	}
	return version.Version
}

// ClientVersion returns the client release used as the baseline for uploaded
// client packages (Options.ClientVersion, defaulting to version.ClientVersion).
func (u *Updater) ClientVersion() string {
	if u == nil {
		return version.ClientVersion
	}
	if v := strings.TrimSpace(u.opts.ClientVersion); v != "" {
		return v
	}
	return version.ClientVersion
}

// UpdateDir returns the self-hosted release directory currently in use.
func (u *Updater) UpdateDir() string {
	if u == nil {
		return ""
	}
	u.srcMu.RLock()
	defer u.srcMu.RUnlock()
	return u.updateDir
}

// SetUpdateDir replaces the self-hosted release directory at runtime.
func (u *Updater) SetUpdateDir(dir string) {
	if u == nil {
		return
	}
	u.srcMu.Lock()
	u.updateDir = strings.TrimSpace(dir)
	u.srcMu.Unlock()
}

func (u *Updater) keepBackupsNow() int {
	u.srcMu.RLock()
	defer u.srcMu.RUnlock()
	return u.keepBackups
}

// UpdateSettings is the console-editable update policy.
type UpdateSettings struct {
	Dir         string
	KeepBackups int
}

// Configure applies the runtime update policy.
func (u *Updater) Configure(s UpdateSettings) {
	if u == nil {
		return
	}
	u.srcMu.Lock()
	u.updateDir = strings.TrimSpace(s.Dir)
	if s.KeepBackups < 0 {
		s.KeepBackups = 0
	}
	u.keepBackups = s.KeepBackups
	u.srcMu.Unlock()
}

// Status returns the current status snapshot.
func (u *Updater) Status() Status {
	if u == nil {
		return DefaultStatus("")
	}
	u.mu.Lock()
	defer u.mu.Unlock()
	return u.status
}

// SetStage records the current update stage; an empty string clears it. It is a
// no-op when no updater is attached. Terminal transitions clear Stage on their
// own, so callers only need this for the in-flight phases.
func (u *Updater) SetStage(stage string) {
	if u == nil {
		return
	}
	u.updateStatus(func(s *Status) { s.Stage = strings.TrimSpace(stage) })
}

// Subscribe returns a channel receiving status changes and an unsubscribe func.
func (u *Updater) Subscribe() (<-chan Status, func()) {
	ch := make(chan Status, 8)
	u.mu.Lock()
	u.subs[ch] = struct{}{}
	initial := u.status
	u.mu.Unlock()
	select {
	case ch <- initial:
	default:
	}
	return ch, func() {
		u.mu.Lock()
		delete(u.subs, ch)
		u.mu.Unlock()
	}
}

func (u *Updater) updateStatus(fn func(*Status)) Status {
	u.mu.Lock()
	fn(&u.status)
	st := u.status
	subs := make([]chan Status, 0, len(u.subs))
	for ch := range u.subs {
		subs = append(subs, ch)
	}
	u.mu.Unlock()
	for _, ch := range subs {
		select {
		case ch <- st:
		default:
		}
	}
	return st
}

// RefreshLocal re-scans update_dir and refreshes the advertised local versions
// without installing anything.
func (u *Updater) RefreshLocal() {
	if u == nil {
		return
	}
	index, err := ScanLocal(u.UpdateDir())
	if err != nil {
		u.log.Warn("scan update_dir failed", "dir", u.UpdateDir(), "err", err)
		return
	}
	latestServer := ""
	if srv, ok := index.Server(u.opts.TargetID); ok {
		latestServer = srv.Version
	}
	u.updateStatus(func(s *Status) {
		s.LatestVersion = latestServer
		s.LatestClientVersion = index.ClientVersion()
	})
}

// InstallLocal installs the newest server package in update_dir if it is newer
// than the running version. It returns true when an installation was started.
func (u *Updater) InstallLocal(ctx context.Context) bool {
	if u == nil {
		return false
	}
	dir := u.UpdateDir()
	index, err := ScanLocal(dir)
	if err != nil {
		u.failUpdate("", fmt.Errorf("scan update_dir: %w", err))
		return false
	}
	srv, ok := index.Server(u.opts.TargetID)
	latest := ""
	if ok {
		latest = srv.Version
	}
	u.updateStatus(func(s *Status) {
		s.LatestVersion = latest
		s.LatestClientVersion = index.ClientVersion()
	})
	if !ok {
		u.updateStatus(func(s *Status) {
			if s.State == "" {
				s.State = StateIdle
			}
			s.Stage = ""
			s.Note = "no server package for this target in update_dir"
			s.LastError = ""
		})
		return false
	}
	cur := u.CurrentVersion()
	switch CompareVersions(latest, cur) {
	case 0:
		u.updateStatus(func(s *Status) {
			s.State = StateIdle
			s.Stage = ""
			s.LatestVersion = latest
			s.LastError = ""
			s.Note = "already up to date"
		})
		return false
	case -1:
		u.updateStatus(func(s *Status) {
			s.State = StateIdle
			s.Stage = ""
			s.LatestVersion = latest
			s.LastError = ""
			s.Note = fmt.Sprintf("local package %s is older than current %s", latest, cur)
		})
		return false
	}

	u.mu.Lock()
	if u.installing {
		u.mu.Unlock()
		return false
	}
	u.installing = true
	u.mu.Unlock()
	u.updateStatus(func(s *Status) {
		s.State = StateInstalling
		s.Stage = StageInstalling
		s.LatestVersion = latest
		s.LastError = ""
		s.Note = ""
	})
	asset := &Asset{Name: srv.Name, SHA256: srv.SHA256, Size: srv.Size}
	// The API request context is canceled when the 202 response is written; the
	// installation must keep running independently.
	installCtx := context.WithoutCancel(ctx)
	go func() {
		defer func() {
			u.mu.Lock()
			u.installing = false
			u.mu.Unlock()
		}()
		u.install(installCtx, latest, asset, cur, dir)
	}()
	return true
}

// ClientDirectiveTimeout returns the client update directive timeout for a
// package of size bytes: 600s base, +1s per MiB, capped at 3600s.
func ClientDirectiveTimeout(size int64) int {
	secs := int(clientDirectiveBaseTimeout / time.Second)
	if size > 0 {
		secs += int((size + (1 << 20) - 1) >> 20)
	}
	if secs > int(clientDirectiveMaxTimeout/time.Second) {
		secs = int(clientDirectiveMaxTimeout / time.Second)
	}
	return secs
}

func (u *Updater) install(ctx context.Context, newVersion string, asset *Asset, oldVersion, localDir string) {
	if u.opts.Supervisor == nil {
		u.failUpdate(newVersion, errors.New("supervisor is not configured"))
		return
	}
	if u.opts.BinaryPath == "" {
		u.failUpdate(newVersion, errors.New("binary path is empty"))
		return
	}
	if asset == nil || strings.TrimSpace(asset.Name) == "" || strings.TrimSpace(asset.SHA256) == "" {
		u.failUpdate(newVersion, fmt.Errorf("local package for %s has no asset", newVersion))
		return
	}

	start := time.Now()
	u.updateStatus(func(s *Status) {
		s.State = StateInstalling
		s.Stage = StageInstalling
	})
	var (
		backupPath string
		newSelf    string
		webBackup  string
		lastErr    error
	)
	for attempt := 1; attempt <= 2; attempt++ {
		if ctx.Err() != nil {
			lastErr = ctx.Err()
			break
		}
		bp, ns, wb, err := u.installAttempt(ctx, newVersion, asset, localDir)
		if err == nil {
			backupPath = bp
			newSelf = ns
			webBackup = wb
			lastErr = nil
			break
		}
		lastErr = err
		u.log.Warn("update attempt failed", "attempt", attempt, "err", err)
		if ctx.Err() != nil {
			break
		}
	}
	if newSelf != "" {
		defer os.Remove(newSelf)
	}
	if backupPath == "" {
		if lastErr == nil {
			lastErr = errors.New("update failed")
		}
		u.failUpdate(newVersion, lastErr)
		return
	}

	healthCtx, cancel := context.WithTimeout(ctx, u.opts.HealthTimeout)
	// Binary/web are in place; now wait for the restart + health gate.
	u.updateStatus(func(s *Status) { s.Stage = StageRestarting })
	restartErr := u.opts.Supervisor.Restart(healthCtx, u.opts.HealthTimeout)
	cancel()
	if restartErr == nil {
		// Without a control-plane swap there is no launcher health gate to
		// finalize the web backup, so commit it now.
		if webBackup != "" && newSelf == "" {
			if err := os.RemoveAll(webBackup); err != nil {
				u.log.Warn("remove web backup failed", "backup", webBackup, "err", err)
			}
		}
		pruneBackups(backupPath, u.keepBackupsNow())
		now := time.Now().Unix()
		elapsed := time.Since(start).Round(time.Millisecond)
		note := fmt.Sprintf("updated %s -> %s in %s", oldVersion, newVersion, elapsed)
		u.updateStatus(func(s *Status) {
			s.State = StateUpdated
			s.Stage = ""
			s.CurrentVersion = newVersion
			s.LatestVersion = newVersion
			s.LastUpdatedAt = now
			s.LastError = ""
			s.Note = note
		})
		u.log.Info("pierce-server updated", "from", oldVersion, "to", newVersion, "elapsed", elapsed.String())
		if newSelf != "" {
			if err := u.selfReplace(newSelf, oldVersion, newVersion, webBackup); err != nil {
				if errors.Is(err, ErrSelfReadOnly) {
					note += "; 控制面需重建镜像/手动替换"
					u.updateStatus(func(s *Status) { s.Note = note })
					u.log.Warn("control-plane directory is read-only; only pierce-server was updated",
						"self", u.opts.SelfPath, "err", err)
					return
				}
				u.updateStatus(func(s *Status) {
					s.State = StateFailed
					s.Stage = ""
					s.LastError = err.Error()
					s.Note = note + "; pierce-server updated but control-plane replace failed"
				})
				u.log.Error("control-plane self-update failed", "err", err)
				return
			}
			// selfReplace normally exits the process for the launcher. If
			// ExitFunc returns (tests), clear the in-flight restart stage.
			u.updateStatus(func(s *Status) { s.Stage = "" })
		}
		return
	}

	u.log.Warn("new pierce-server failed health check, rolling back", "err", restartErr)
	if err := u.rollback(backupPath, newVersion, oldVersion, restartErr, webBackup); err != nil {
		msg := fmt.Sprintf("rollback failed: %v (new health check: %v)", err, restartErr)
		u.updateStatus(func(s *Status) {
			s.State = StateFailed
			s.Stage = ""
			s.CurrentVersion = oldVersion
			s.LatestVersion = newVersion
			s.LastUpdatedAt = time.Now().Unix()
			s.LastError = msg
			s.Note = fmt.Sprintf("rollback failed; old version %s restored on disk but restart failed", oldVersion)
		})
		u.log.Error("rollback failed", "err", err)
		return
	}
	now := time.Now().Unix()
	msg := fmt.Sprintf("health check failed: %v; rolled back to %s", restartErr, oldVersion)
	u.updateStatus(func(s *Status) {
		s.State = StateRolledBack
		s.Stage = ""
		s.CurrentVersion = oldVersion
		s.LatestVersion = newVersion
		s.LastUpdatedAt = now
		s.LastError = msg
		s.Note = fmt.Sprintf("rolled back to %s", oldVersion)
	})
	u.log.Warn("回滚到旧版本", "version", oldVersion, "reason", restartErr)
}

func (u *Updater) failUpdate(latestVersion string, err error) {
	u.updateStatus(func(s *Status) {
		s.State = StateFailed
		s.Stage = ""
		if latestVersion != "" {
			s.LatestVersion = latestVersion
		}
		s.LastError = err.Error()
	})
	u.log.Error("update failed", "err", err)
}

func (u *Updater) installAttempt(ctx context.Context, newVersion string, asset *Asset, localDir string) (string, string, string, error) {
	binDir := filepath.Dir(u.opts.BinaryPath)
	if err := os.MkdirAll(binDir, 0o755); err != nil {
		return "", "", "", fmt.Errorf("create binary dir: %w", err)
	}
	tmpDir, err := os.MkdirTemp(binDir, ".pierce-update-*")
	if err != nil {
		return "", "", "", fmt.Errorf("create update temp dir: %w", err)
	}
	defer os.RemoveAll(tmpDir)

	pkgPath := filepath.Join(tmpDir, "package.tar.gz")
	if err := u.copyLocalAsset(localDir, asset, pkgPath); err != nil {
		return "", "", "", err
	}
	pkg, err := openServerPackage(pkgPath)
	if err != nil {
		u.log.Error("refusing to install package: not a server package", "err", err, "asset", asset.Name)
		return "", "", "", err
	}
	extracted, err := extractBinary(pkgPath, tmpDir, "pierce-server")
	if err != nil {
		return "", "", "", err
	}
	backupPath, err := installNewBinary(extracted, u.opts.BinaryPath, u.keepBackupsNow())
	if err != nil {
		return "", "", "", err
	}
	newSelf := ""
	hasSelf, err := archiveHasBinary(pkgPath, "pierced")
	if err != nil {
		return "", "", "", err
	}
	if hasSelf {
		selfBin, err := extractBinary(pkgPath, tmpDir, "pierced")
		if err != nil {
			return "", "", "", err
		}
		tmpSelf, err := os.CreateTemp(binDir, ".pierce-self-new-*")
		if err != nil {
			return "", "", "", fmt.Errorf("create control-plane temp file: %w", err)
		}
		tmpName := tmpSelf.Name()
		cleanup := true
		defer func() {
			if cleanup {
				_ = os.Remove(tmpName)
			}
		}()
		in, err := os.Open(selfBin)
		if err != nil {
			_ = tmpSelf.Close()
			return "", "", "", err
		}
		_, copyErr := io.Copy(tmpSelf, in)
		_ = in.Close()
		chmodErr := tmpSelf.Chmod(0o755)
		syncErr := tmpSelf.Sync()
		closeErr := tmpSelf.Close()
		if copyErr != nil {
			return "", "", "", fmt.Errorf("stage control-plane binary: %w", copyErr)
		}
		if chmodErr != nil {
			return "", "", "", chmodErr
		}
		if syncErr != nil {
			return "", "", "", syncErr
		}
		if closeErr != nil {
			return "", "", "", closeErr
		}
		newSelf = tmpName
		cleanup = false
	}
	// Install the console tree from the same package. This never blocks the
	// binary update: a missing/unwritable web_dir is logged and skipped.
	webBackup := ""
	if webNew, skip := u.stageWeb(pkg, newVersion); skip != "" {
		u.log.Warn("web resources not updated", "reason", skip)
	} else if webNew != "" {
		if bak, err := swapWeb(u.opts.WebDir, webNew, newVersion); err != nil {
			u.log.Warn("web resources not updated", "err", err)
			_ = os.RemoveAll(webNew)
		} else {
			webBackup = bak
		}
	}
	return backupPath, newSelf, webBackup, nil
}

func (u *Updater) rollback(backupPath, latestVersion, oldVersion string, newErr error, webBackup string) error {
	if err := restoreBackup(u.opts.BinaryPath, backupPath); err != nil {
		return fmt.Errorf("restore backup: %w", err)
	}
	if webBackup != "" {
		if err := RestoreWebBackup(u.opts.WebDir, webBackup); err != nil {
			u.log.Warn("restore web_dir after rollback failed", "backup", webBackup, "err", err)
		}
	}
	var lastErr error
	for attempt := 1; attempt <= 2; attempt++ {
		healthCtx, cancel := context.WithTimeout(context.Background(), u.opts.HealthTimeout)
		err := u.opts.Supervisor.Restart(healthCtx, u.opts.HealthTimeout)
		cancel()
		if err == nil {
			pruneBackups(backupPath, u.keepBackupsNow())
			return nil
		}
		lastErr = err
		u.log.Warn("rollback restart failed", "attempt", attempt, "version", oldVersion, "latest", latestVersion, "err", err)
	}
	return fmt.Errorf("old binary restart failed after rollback: %w", lastErr)
}
