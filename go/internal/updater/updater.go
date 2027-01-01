package updater

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"pierce/pierced/internal/version"
)

// Update states exposed via /api/version and SSE.
const (
	StateIdle       = "idle"
	StateChecking   = "checking"
	StateUpdating   = "updating"
	StateUpdated    = "updated"
	StateFailed     = "failed"
	StateRolledBack = "rolled_back"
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
	URL      string
	Interval time.Duration
	Timeout  time.Duration
	// DownloadStallTimeout is the "no progress" budget for one archive
	// download attempt: if not a single byte arrives for this long, the
	// attempt is cancelled. It resets on every read and is independent of
	// Timeout (which stays the total limit for manifests/health checks and is
	// only a loose ×6 safety cap for one download attempt).
	DownloadStallTimeout time.Duration
	KeepBackups          int
	Insecure             bool
	CurrentVersion       string
	BinaryPath           string
	TargetID             string
	HealthTimeout        time.Duration
	Supervisor           Supervisor
	Logger               *slog.Logger
	// UpdateDir holds self-hosted release archives; empty disables the local
	// update source (the updater then only uses URL).
	UpdateDir string
	// SelfPath is the running pierced binary replaced during a control-plane
	// self-update (defaults to os.Executable()).
	SelfPath string
	// DataDir hosts update_pending.json shared with the launcher.
	DataDir string
	// ExitFunc terminates the process after a control-plane swap (default os.Exit).
	ExitFunc func(int)
}

// Status is the auto-update status exposed by /api/version and SSE.
type Status struct {
	State          string `json:"state"`
	CurrentVersion string `json:"current_version"`
	LatestVersion  string `json:"latest_version"`
	// LatestClientVersion is the newest client package that can be pushed right
	// now (local update_dir, or the remote manifest's client_version); empty
	// when no client package is known.
	LatestClientVersion string `json:"latest_client_version"`
	LastCheckedAt       int64  `json:"last_checked_at"`
	LastUpdatedAt       int64  `json:"last_updated_at"`
	LastError           string `json:"last_error"`
	Note                string `json:"note"`
	CheckURL            string `json:"check_url"`
}

// DefaultStatus returns the status used when no updater is attached.
func DefaultStatus(currentVersion, checkURL string) Status {
	if strings.TrimSpace(currentVersion) == "" {
		currentVersion = version.Version
	}
	st := Status{
		State:          StateIdle,
		CurrentVersion: currentVersion,
		CheckURL:       strings.TrimSpace(checkURL),
	}
	if st.CheckURL == "" {
		st.Note = "auto-update disabled (update_url is empty)"
	}
	return st
}

// Updater periodically pulls the release manifest and updates pierce-server.
type Updater struct {
	opts   Options
	client *http.Client
	log    *slog.Logger

	// Runtime-updatable settings (console settings override the TOML defaults).
	// Guarded by srcMu; download/check paths read copies via the *Now helpers.
	srcMu        sync.RWMutex
	updateDir    string
	manifestURL  string
	interval     time.Duration
	timeout      time.Duration
	stallTimeout time.Duration
	keepBackups  int
	insecure     bool

	mu         sync.Mutex
	status     Status
	subs       map[chan Status]struct{}
	failStreak int
	trigger    chan struct{}
	// failedVersion records a version the launcher rolled back so the updater
	// does not immediately retry it in a loop.
	failedVersion    string
	failedVersionErr string
	// selfUpdatedVersion records the version installed by this process's own
	// self-update (healthy marker applied) so CheckOnce keeps state=updated.
	selfUpdatedVersion string

	runMu  sync.Mutex
	cancel context.CancelFunc
	// parent is the context Start was called with, kept so Configure can
	// restart the loop when update gets enabled at runtime.
	parent context.Context
	wg     sync.WaitGroup
	// retimer asks the running loop to recreate its ticker with the current
	// interval after Configure changed it (buffered, best effort).
	retimer chan struct{}
}

// New creates an Updater. Call Start to begin the periodic check loop.
func New(opts Options) *Updater {
	log := opts.Logger
	if log == nil {
		log = slog.Default()
	}
	if opts.CurrentVersion == "" {
		opts.CurrentVersion = version.Version
	}
	if opts.Interval <= 0 {
		opts.Interval = time.Hour
	}
	if opts.Timeout <= 0 {
		opts.Timeout = 5 * time.Minute
	}
	if opts.DownloadStallTimeout <= 0 {
		opts.DownloadStallTimeout = 60 * time.Second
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
	opts.URL = strings.TrimSpace(opts.URL)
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
		opts:         opts,
		client:       newHTTPClient(opts.Insecure),
		log:          log,
		updateDir:    opts.UpdateDir,
		manifestURL:  opts.URL,
		interval:     opts.Interval,
		timeout:      opts.Timeout,
		stallTimeout: opts.DownloadStallTimeout,
		keepBackups:  opts.KeepBackups,
		insecure:     opts.Insecure,
		status:       DefaultStatus(opts.CurrentVersion, opts.URL),
		subs:         make(map[chan Status]struct{}),
		trigger:      make(chan struct{}, 1),
		retimer:      make(chan struct{}, 1),
	}
}

// ManifestURL returns the manifest URL currently in use.
func (u *Updater) ManifestURL() string {
	if u == nil {
		return ""
	}
	u.srcMu.RLock()
	defer u.srcMu.RUnlock()
	return u.manifestURL
}

// SetUpdateURL replaces the manifest URL at runtime (console settings override
// the TOML default). When the periodic loop is already running the change takes
// effect immediately via a provoked check; otherwise it is used by the next
// start, which the status note spells out.
func (u *Updater) SetUpdateURL(raw string) {
	if u == nil {
		return
	}
	raw = strings.TrimSpace(raw)
	u.srcMu.Lock()
	changed := u.manifestURL != raw
	u.manifestURL = raw
	u.srcMu.Unlock()
	if !changed {
		return
	}
	u.runMu.Lock()
	running := u.cancel != nil
	u.runMu.Unlock()
	u.updateStatus(func(s *Status) {
		s.CheckURL = raw
		s.LastError = ""
		switch {
		case raw == "":
			s.State = StateIdle
			s.Note = "auto-update disabled (update_url is empty)"
		case !running:
			s.Note = "update_url 已保存，将在 pierced 重启后生效"
		default:
			s.Note = ""
		}
	})
	if running && raw != "" {
		u.TriggerCheck()
	}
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

// UpdateDir returns the self-hosted release directory currently in use.
func (u *Updater) UpdateDir() string {
	if u == nil {
		return ""
	}
	u.srcMu.RLock()
	defer u.srcMu.RUnlock()
	return u.updateDir
}

// UpdateSettings is the complete, console-editable update policy. Time values
// are durations (stored/edited in seconds); Configure applies them live.
type UpdateSettings struct {
	URL          string
	Dir          string
	Interval     time.Duration
	Timeout      time.Duration
	StallTimeout time.Duration
	KeepBackups  int
	Insecure     bool
}

// Configure replaces the runtime update settings and applies them immediately:
// sources/policy govern the next check/download without a restart, an interval
// change re-arms the periodic timer, and enabling/disabling any source
// starts/stops the loop automatically.
func (u *Updater) Configure(s UpdateSettings) {
	if u == nil {
		return
	}
	beforeEnabled := u.Enabled()

	interval := s.Interval
	if interval <= 0 {
		interval = time.Hour
	}
	timeout := s.Timeout
	if timeout <= 0 {
		timeout = 5 * time.Minute
	}
	stall := s.StallTimeout
	if stall <= 0 {
		stall = 60 * time.Second
	}
	keep := s.KeepBackups
	if keep < 0 {
		keep = 0
	}

	// Source setters keep their status/trigger behaviour.
	u.srcMu.Lock()
	oldInterval := u.interval
	oldInsecure := u.insecure
	u.interval = interval
	u.timeout = timeout
	u.stallTimeout = stall
	u.keepBackups = keep
	if oldInsecure != s.Insecure {
		u.insecure = s.Insecure
		u.client = newHTTPClient(s.Insecure)
	}
	u.srcMu.Unlock()

	// Apply sources after the policy so a triggered check already sees the new
	// timeout/stall/backup settings.
	u.SetUpdateURL(s.URL)
	u.SetUpdateDir(s.Dir)

	// Interval changes must not wait for the old ticker to fire.
	if oldInterval != interval {
		u.runMu.Lock()
		running := u.cancel != nil
		u.runMu.Unlock()
		if running {
			select {
			case u.retimer <- struct{}{}:
			default:
			}
		}
	}

	afterEnabled := u.Enabled()
	switch {
	case !beforeEnabled && afterEnabled:
		// The loop may not have been started yet at process startup (main calls
		// Start right after syncing stored settings); only auto-start when a
		// parent context is already known.
		if parent := u.parentContext(); parent != nil {
			u.Start(parent)
		}
	case beforeEnabled && !afterEnabled:
		stopCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		if err := u.Stop(stopCtx); err != nil {
			u.log.Warn("stop updater after disabling all sources", "err", err)
		}
		cancel()
	}
}

func (u *Updater) parentContext() context.Context {
	u.runMu.Lock()
	defer u.runMu.Unlock()
	return u.parent
}

func (u *Updater) intervalNow() time.Duration {
	u.srcMu.RLock()
	defer u.srcMu.RUnlock()
	if u.interval <= 0 {
		return time.Hour
	}
	return u.interval
}

func (u *Updater) timeoutNow() time.Duration {
	u.srcMu.RLock()
	defer u.srcMu.RUnlock()
	if u.timeout <= 0 {
		return 5 * time.Minute
	}
	return u.timeout
}

func (u *Updater) stallTimeoutNow() time.Duration {
	u.srcMu.RLock()
	defer u.srcMu.RUnlock()
	if u.stallTimeout <= 0 {
		return 60 * time.Second
	}
	return u.stallTimeout
}

func (u *Updater) keepBackupsNow() int {
	u.srcMu.RLock()
	defer u.srcMu.RUnlock()
	return u.keepBackups
}

// httpClient returns the client for the current insecure setting.
func (u *Updater) httpClient() *http.Client {
	u.srcMu.RLock()
	defer u.srcMu.RUnlock()
	if u.client == nil {
		return newHTTPClient(false)
	}
	return u.client
}

// TriggerCheck requests an immediate manifest check. It never blocks: repeated
// requests are coalesced by a buffer-1 channel, and it returns false while a
// check/update is already in progress (state=checking|updating) or one request
// is already queued.
func (u *Updater) TriggerCheck() bool {
	st := u.Status()
	if st.State == StateChecking || st.State == StateUpdating {
		return false
	}
	select {
	case u.trigger <- struct{}{}:
		return true
	default:
		return false
	}
}

// Status returns the current status snapshot.
func (u *Updater) Status() Status {
	u.mu.Lock()
	defer u.mu.Unlock()
	return u.status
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
	if u.status.CheckURL == "" {
		u.status.CheckURL = u.ManifestURL()
	}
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

// Start performs an initial check and then checks every Interval until ctx is cancelled.
func (u *Updater) Start(parent context.Context) {
	u.runMu.Lock()
	u.parent = parent
	if u.cancel != nil {
		u.runMu.Unlock()
		return
	}
	if !u.Enabled() {
		u.updateStatus(func(s *Status) {
			s.State = StateIdle
			s.CurrentVersion = u.opts.CurrentVersion
			s.LatestVersion = ""
			s.LastError = ""
			s.CheckURL = ""
			s.Note = "auto-update disabled (no update_url and no local server package)"
		})
		u.runMu.Unlock()
		return
	}
	ctx, cancel := context.WithCancel(parent)
	u.cancel = cancel
	u.wg.Add(1)
	u.runMu.Unlock()
	go func() {
		defer u.wg.Done()
		u.run(ctx)
	}()
}

// Stop cancels the check loop and waits for it to finish or ctx to expire.
func (u *Updater) Stop(ctx context.Context) error {
	u.runMu.Lock()
	cancel := u.cancel
	u.cancel = nil
	u.runMu.Unlock()
	if cancel == nil {
		return nil
	}
	cancel()
	done := make(chan struct{})
	go func() {
		u.wg.Wait()
		close(done)
	}()
	select {
	case <-done:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (u *Updater) run(ctx context.Context) {
	u.CheckOnce(ctx)
	ticker := time.NewTicker(u.intervalNow())
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-u.retimer:
			ticker.Reset(u.intervalNow())
		case <-ticker.C:
			u.CheckOnce(ctx)
		case <-u.trigger:
			u.CheckOnce(ctx)
		}
	}
}

// Enabled reports whether any update source is configured: a self-hosted
// pierce-server package in update_dir, or the release manifest at update_url.
func (u *Updater) Enabled() bool {
	if u == nil {
		return false
	}
	if u.ManifestURL() != "" {
		return true
	}
	return u.hasLocalServer()
}

// hasLocalServer reports whether update_dir holds a pierce-server archive for
// this platform. The scan is the source-of-truth check the self-update loop
// uses before deciding to fall back to update_url.
func (u *Updater) hasLocalServer() bool {
	dir := u.UpdateDir()
	if dir == "" {
		return false
	}
	index, err := ScanLocal(dir)
	if err != nil {
		u.log.Warn("scan update_dir for server package failed", "dir", dir, "err", err)
		return false
	}
	_, ok := index.Server(u.opts.TargetID)
	return ok
}

// localServerManifest builds a release manifest from update_dir when it carries
// a pierce-server archive for this target. ok=false means "nothing local, use
// update_url"; a non-nil error is only for a real scan failure. The index is
// returned even when no server package exists, so the caller can still report
// the newest pushable client version.
func (u *Updater) localServerManifest() (*Manifest, *LocalIndex, bool, error) {
	dir := u.UpdateDir()
	if dir == "" {
		return nil, nil, false, nil
	}
	index, err := ScanLocal(dir)
	if err != nil {
		return nil, nil, false, err
	}
	srv, ok := index.Server(u.opts.TargetID)
	if !ok {
		return nil, index, false, nil
	}
	m := index.Manifest("file://" + filepath.ToSlash(dir))
	// The manifest advertises the newest server package across all targets; a
	// self-update must compare against this target's archive.
	m.ServerVersion = srv.Version
	return m, index, true, nil
}

// CheckOnce performs one manifest check and, if a newer target exists,
// downloads/verifies/installs/restarts with rollback on failure.
//
// The self-hosted update_dir is checked first: a local pierce-server archive
// is installed straight off disk with no HTTP at all. Only when nothing local
// is found does it fetch the release manifest from update_url.
func (u *Updater) CheckOnce(ctx context.Context) {
	localManifest, localIndex, hasLocal, localErr := u.localServerManifest()
	if localErr != nil {
		u.log.Warn("scan update_dir for server package failed", "dir", u.UpdateDir(), "err", localErr)
	}
	if !hasLocal && u.ManifestURL() == "" {
		u.updateStatus(func(s *Status) {
			s.State = StateIdle
			s.CheckURL = ""
			s.LastError = ""
			s.LatestClientVersion = ""
			s.Note = "auto-update disabled (no update_url and no local server package)"
		})
		return
	}
	prev := u.Status()
	localDir := ""
	checkURL := u.ManifestURL()
	if hasLocal {
		localDir = u.UpdateDir()
		checkURL = "local:" + localDir
	}
	u.updateStatus(func(s *Status) {
		s.State = StateChecking
		s.CheckURL = checkURL
		s.LastError = ""
		s.Note = ""
	})
	u.log.Info("checking for updates", "source", checkURL, "current_version", prev.CurrentVersion)

	var manifest *Manifest
	var err error
	if hasLocal {
		manifest = localManifest
	} else {
		manifest, err = u.fetchManifest(ctx)
		if err != nil {
			u.log.Warn("update check failed", "source", checkURL, "err", err)
			u.updateStatus(func(s *Status) {
				if prev.State != "" && prev.State != StateChecking {
					s.State = prev.State
				} else {
					s.State = StateIdle
				}
				s.LastCheckedAt = time.Now().Unix()
				s.LastError = err.Error()
			})
			return
		}
	}

	// The pushable client version is independent of the server version: prefer
	// what update_dir actually holds, otherwise take the manifest's
	// client_version. It is reported even when no server update is due.
	latestClient := ""
	if localIndex != nil {
		latestClient = localIndex.ClientVersion()
	}
	if latestClient == "" {
		latestClient = manifest.ClientVersion
	}
	u.updateStatus(func(s *Status) {
		s.LatestClientVersion = latestClient
	})

	target, ok := FindTarget(manifest, u.opts.TargetID)
	if !ok {
		msg := fmt.Sprintf("target %q not found in manifest %s", u.opts.TargetID, manifest.ServerVersion)
		u.log.Warn("update target not found", "target", u.opts.TargetID, "version", manifest.ServerVersion)
		u.failStreak++
		u.updateStatus(func(s *Status) {
			s.State = StateFailed
			s.LatestVersion = manifest.ServerVersion
			s.LastCheckedAt = time.Now().Unix()
			s.LastError = msg
			s.Note = manifest.Notes
		})
		return
	}

	curVer := prev.CurrentVersion
	if curVer == "" {
		curVer = u.opts.CurrentVersion
	}
	u.mu.Lock()
	failedVersion, failedErr := u.failedVersion, u.failedVersionErr
	selfUpdated := u.selfUpdatedVersion
	u.mu.Unlock()
	if failedVersion != "" && CompareVersions(manifest.ServerVersion, failedVersion) == 0 {
		u.log.Warn("version was rolled back by the launcher; skipping retry", "version", manifest.ServerVersion, "err", failedErr)
		u.updateStatus(func(s *Status) {
			s.State = StateRolledBack
			s.LatestVersion = manifest.ServerVersion
			s.LastCheckedAt = time.Now().Unix()
			s.LastError = failedErr
			s.Note = fmt.Sprintf("rolled back to %s", curVer)
		})
		return
	}
	cmp := CompareVersions(manifest.ServerVersion, curVer)
	switch {
	case cmp == 0:
		u.failStreak = 0
		if selfUpdated != "" && CompareVersions(selfUpdated, manifest.ServerVersion) == 0 && prev.State == StateUpdated {
			u.updateStatus(func(s *Status) {
				s.State = StateUpdated
				s.LatestVersion = manifest.ServerVersion
				s.LastCheckedAt = time.Now().Unix()
				s.LastError = ""
			})
			u.log.Info("already up to date", "version", curVer, "source", checkURL)
			return
		}
		u.updateStatus(func(s *Status) {
			s.State = StateIdle
			s.LatestVersion = manifest.ServerVersion
			s.LastCheckedAt = time.Now().Unix()
			s.LastError = ""
			s.Note = manifest.Notes
		})
		u.log.Info("already up to date", "version", curVer, "source", checkURL)
		return
	case cmp < 0:
		u.failStreak = 0
		msg := fmt.Sprintf("%s version %s is behind current %s", sourceLabel(checkURL), manifest.ServerVersion, curVer)
		u.log.Warn("清单版本落后，不执行更新", "manifest_version", manifest.ServerVersion, "current_version", curVer)
		u.updateStatus(func(s *Status) {
			s.State = StateIdle
			s.LatestVersion = manifest.ServerVersion
			s.LastCheckedAt = time.Now().Unix()
			s.LastError = ""
			s.Note = msg
		})
		return
	}

	u.updateStatus(func(s *Status) {
		s.State = StateUpdating
		s.LatestVersion = manifest.ServerVersion
		s.LastCheckedAt = time.Now().Unix()
		s.LastError = ""
		s.Note = manifest.Notes
	})
	u.log.Info("new version available", "current", curVer, "latest", manifest.ServerVersion, "source", checkURL)
	u.updateServer(ctx, manifest, target, curVer, localDir)
}

// sourceLabel renders the check source for log lines and messages.
func sourceLabel(checkURL string) string {
	if strings.HasPrefix(checkURL, "local:") {
		return "local"
	}
	return "manifest"
}

func (u *Updater) updateServer(ctx context.Context, manifest *Manifest, target *Target, oldVersion, localDir string) {
	if u.opts.Supervisor == nil {
		u.failUpdate(manifest.ServerVersion, errors.New("supervisor is not configured"))
		return
	}
	if u.opts.BinaryPath == "" {
		u.failUpdate(manifest.ServerVersion, errors.New("binary path is empty"))
		return
	}
	if target.Server == nil || strings.TrimSpace(target.Server.Name) == "" || strings.TrimSpace(target.Server.SHA256) == "" {
		u.failUpdate(manifest.ServerVersion, fmt.Errorf("manifest target %q has no server asset", u.opts.TargetID))
		return
	}

	start := time.Now()
	var (
		backupPath string
		newSelf    string
		lastErr    error
	)
	// Allow one retry for transient download/verify/install failures within
	// this cycle; after two consecutive failures give up until next cycle.
	for attempt := 1; attempt <= 2; attempt++ {
		if ctx.Err() != nil {
			lastErr = ctx.Err()
			break
		}
		bp, ns, err := u.installAttempt(ctx, manifest, target.Server, localDir)
		if err == nil {
			backupPath = bp
			newSelf = ns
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
		u.failStreak++
		if lastErr == nil {
			lastErr = errors.New("update failed")
		}
		if u.failStreak >= 2 {
			u.log.Warn("连续失败 2 次，本次周期放弃，等待下一周期", "err", lastErr)
		}
		u.failUpdate(manifest.ServerVersion, lastErr)
		return
	}

	healthCtx, cancel := context.WithTimeout(ctx, u.opts.HealthTimeout)
	restartErr := u.opts.Supervisor.Restart(healthCtx, u.opts.HealthTimeout)
	cancel()
	if restartErr == nil {
		pruneBackups(backupPath, u.keepBackupsNow())
		now := time.Now().Unix()
		elapsed := time.Since(start).Round(time.Millisecond)
		u.failStreak = 0
		note := fmt.Sprintf("updated %s -> %s in %s", oldVersion, manifest.ServerVersion, elapsed)
		if strings.TrimSpace(manifest.Notes) != "" {
			note += "; " + strings.TrimSpace(manifest.Notes)
		}
		u.updateStatus(func(s *Status) {
			s.State = StateUpdated
			s.CurrentVersion = manifest.ServerVersion
			s.LatestVersion = manifest.ServerVersion
			s.LastCheckedAt = now
			s.LastUpdatedAt = now
			s.LastError = ""
			s.Note = note
		})
		u.log.Info("pierce-server updated", "from", oldVersion, "to", manifest.ServerVersion, "elapsed", elapsed.String())
		if newSelf != "" {
			if err := u.selfReplace(newSelf, oldVersion, manifest.ServerVersion); err != nil {
				if errors.Is(err, ErrSelfReadOnly) {
					note += "; 控制面需重建镜像/手动替换"
					u.updateStatus(func(s *Status) { s.Note = note })
					u.log.Warn("control-plane directory is read-only; only pierce-server was updated",
						"self", u.opts.SelfPath, "err", err)
					return
				}
				u.updateStatus(func(s *Status) {
					s.State = StateFailed
					s.LastError = err.Error()
					s.Note = note + "; pierce-server updated but control-plane replace failed"
				})
				u.log.Error("control-plane self-update failed", "err", err)
				return
			}
		}
		return
	}

	u.log.Warn("new pierce-server failed health check, rolling back", "err", restartErr)
	if err := u.rollback(backupPath, manifest.ServerVersion, oldVersion, restartErr); err != nil {
		u.failStreak++
		msg := fmt.Sprintf("rollback failed: %v (new health check: %v)", err, restartErr)
		if u.failStreak >= 2 {
			u.log.Warn("连续失败 2 次，本次周期放弃，等待下一周期", "err", err)
		}
		u.updateStatus(func(s *Status) {
			s.State = StateFailed
			s.CurrentVersion = oldVersion
			s.LatestVersion = manifest.ServerVersion
			s.LastCheckedAt = time.Now().Unix()
			s.LastUpdatedAt = time.Now().Unix()
			s.LastError = msg
			s.Note = fmt.Sprintf("rollback failed; old version %s restored on disk but restart failed", oldVersion)
		})
		u.log.Error("rollback failed", "err", err)
		return
	}
	u.failStreak++
	now := time.Now().Unix()
	msg := fmt.Sprintf("health check failed: %v; rolled back to %s", restartErr, oldVersion)
	u.updateStatus(func(s *Status) {
		s.State = StateRolledBack
		s.CurrentVersion = oldVersion
		s.LatestVersion = manifest.ServerVersion
		s.LastCheckedAt = now
		s.LastUpdatedAt = now
		s.LastError = msg
		s.Note = fmt.Sprintf("rolled back to %s", oldVersion)
	})
	u.log.Warn("回滚到旧版本", "version", oldVersion, "reason", restartErr)
}

func (u *Updater) failUpdate(latestVersion string, err error) {
	u.updateStatus(func(s *Status) {
		s.State = StateFailed
		s.LatestVersion = latestVersion
		s.LastCheckedAt = time.Now().Unix()
		s.LastError = err.Error()
	})
	u.log.Error("update failed", "err", err)
}

func (u *Updater) installAttempt(ctx context.Context, manifest *Manifest, asset *Asset, localDir string) (string, string, error) {
	binDir := filepath.Dir(u.opts.BinaryPath)
	if err := os.MkdirAll(binDir, 0o755); err != nil {
		return "", "", fmt.Errorf("create binary dir: %w", err)
	}
	tmpDir, err := os.MkdirTemp(binDir, ".pierce-update-*")
	if err != nil {
		return "", "", fmt.Errorf("create update temp dir: %w", err)
	}
	defer os.RemoveAll(tmpDir)

	pkgPath := filepath.Join(tmpDir, "package.tar.gz")
	if err := u.downloadAsset(ctx, manifest, asset, pkgPath, localDir); err != nil {
		return "", "", err
	}
	extracted, err := extractBinary(pkgPath, tmpDir, "pierce-server")
	if err != nil {
		return "", "", err
	}
	backupPath, err := installNewBinary(extracted, u.opts.BinaryPath, u.keepBackupsNow())
	if err != nil {
		return "", "", err
	}
	newSelf := ""
	hasSelf, err := archiveHasBinary(pkgPath, "pierced")
	if err != nil {
		return "", "", err
	}
	if hasSelf {
		selfBin, err := extractBinary(pkgPath, tmpDir, "pierced")
		if err != nil {
			return "", "", err
		}
		tmpSelf, err := os.CreateTemp(binDir, ".pierce-self-new-*")
		if err != nil {
			return "", "", fmt.Errorf("create control-plane temp file: %w", err)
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
			return "", "", err
		}
		_, copyErr := io.Copy(tmpSelf, in)
		_ = in.Close()
		chmodErr := tmpSelf.Chmod(0o755)
		syncErr := tmpSelf.Sync()
		closeErr := tmpSelf.Close()
		if copyErr != nil {
			return "", "", fmt.Errorf("stage control-plane binary: %w", copyErr)
		}
		if chmodErr != nil {
			return "", "", chmodErr
		}
		if syncErr != nil {
			return "", "", syncErr
		}
		if closeErr != nil {
			return "", "", closeErr
		}
		newSelf = tmpName
		cleanup = false
	}
	return backupPath, newSelf, nil
}

func (u *Updater) rollback(backupPath, latestVersion, oldVersion string, newErr error) error {
	if err := restoreBackup(u.opts.BinaryPath, backupPath); err != nil {
		return fmt.Errorf("restore backup: %w", err)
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
