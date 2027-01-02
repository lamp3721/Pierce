package updater

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"pierce/pierced/internal/version"
)

// ErrSelfReadOnly reports that the directory holding the control-plane binary
// is not writable (read-only mount / container image layer).
var ErrSelfReadOnly = errors.New("control-plane binary directory is not writable")

// WatchUpdateMarker resolves the pending self-update marker at startup. A
// "pending" marker is polled until the launcher flips it to "healthy" or
// "rolled_back", then applied to Status and removed.
func (u *Updater) WatchUpdateMarker(ctx context.Context) {
	if u == nil || u.opts.DataDir == "" {
		return
	}
	path := MarkerPath(u.opts.DataDir)
	// Resolve a terminal marker synchronously so the first status read already
	// sees rolled_back.
	m, err := ReadMarker(path)
	if err != nil {
		u.log.Warn("read update marker failed", "err", err)
		return
	}
	if m == nil {
		return
	}
	switch m.State {
	case MarkerStateHealthy:
		u.applyHealthyMarker(m)
		_ = RemoveMarker(path)
		return
	case MarkerStateRolledBack:
		u.applyRolledBackMarker(m)
		_ = RemoveMarker(path)
		return
	}
	// Pending: the launcher is still verifying the new binary; wait for it to
	// flip the marker to healthy or rolled_back.
	u.updateStatus(func(s *Status) { s.Stage = StageRestarting })
	go func() {
		ticker := time.NewTicker(250 * time.Millisecond)
		defer ticker.Stop()
		for {
			m, err := ReadMarker(path)
			if err != nil {
				u.log.Warn("read update marker failed", "err", err)
				return
			}
			if m == nil {
				return
			}
			switch m.State {
			case MarkerStateHealthy:
				u.applyHealthyMarker(m)
				_ = RemoveMarker(path)
				return
			case MarkerStateRolledBack:
				u.applyRolledBackMarker(m)
				_ = RemoveMarker(path)
				return
			}
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
			}
		}
	}()
}

func (u *Updater) applyHealthyMarker(m *UpdateMarker) {
	now := time.Now().Unix()
	cur := version.Version
	if strings.TrimSpace(cur) == "" {
		cur = m.NewVersion
	}
	u.updateStatus(func(s *Status) {
		s.State = StateUpdated
		s.Stage = ""
		s.CurrentVersion = cur
		s.LatestVersion = m.NewVersion
		s.LastUpdatedAt = now
		s.LastError = ""
		s.Note = fmt.Sprintf("updated %s -> %s", m.OldVersion, m.NewVersion)
	})
	u.log.Info("control-plane self-update confirmed healthy", "from", m.OldVersion, "to", m.NewVersion)
}

func (u *Updater) applyRolledBackMarker(m *UpdateMarker) {
	now := time.Now().Unix()
	cur := version.Version
	if strings.TrimSpace(cur) == "" {
		cur = m.OldVersion
	}
	u.updateStatus(func(s *Status) {
		s.State = StateRolledBack
		s.Stage = ""
		s.CurrentVersion = cur
		s.LatestVersion = m.NewVersion
		s.LastUpdatedAt = now
		s.LastError = m.Error
		s.Note = fmt.Sprintf("rolled back to %s", m.OldVersion)
	})
	u.log.Warn("control-plane self-update rolled back", "from", m.OldVersion, "to", m.NewVersion, "err", m.Error)
}

// checkDirWritable verifies dir accepts a new file that can be renamed (the
// minimum needed to atomically replace a binary).
func checkDirWritable(dir string) error {
	f, err := os.CreateTemp(dir, ".pierce-write-test-*")
	if err != nil {
		return err
	}
	name := f.Name()
	if err := f.Close(); err != nil {
		_ = os.Remove(name)
		return err
	}
	renamed := name + ".renamed"
	if err := os.Rename(name, renamed); err != nil {
		_ = os.Remove(name)
		return err
	}
	_ = os.Remove(renamed)
	return nil
}

// copyFileAtomic writes src to dst via a temp file in dst's directory, chmod,
// fsync and rename.
func copyFileAtomic(src, dst string, mode os.FileMode) error {
	in, err := os.Open(src)
	if err != nil {
		return err
	}
	defer in.Close()
	dir := filepath.Dir(dst)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}
	tmp, err := os.CreateTemp(dir, ".pierce-self-*")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpName)
		}
	}()
	if _, err := io.Copy(tmp, in); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Chmod(mode); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmpName, dst); err != nil {
		return err
	}
	cleanup = false
	_ = syncDir(dir)
	return nil
}

func sanitizeVersion(v string) string {
	v = strings.TrimSpace(v)
	if v == "" {
		return "unknown"
	}
	v = strings.ReplaceAll(v, "/", "_")
	v = strings.ReplaceAll(v, "\\", "_")
	v = strings.ReplaceAll(v, string(os.PathSeparator), "_")
	return v
}

// pruneSelfBackups keeps the newest keep "<self>.bak-*" backups; keep=0 removes
// all of them.
func pruneSelfBackups(selfPath string, keep int) {
	if keep < 0 {
		keep = 0
	}
	dir := filepath.Dir(selfPath)
	prefix := filepath.Base(selfPath) + ".bak-"
	entries, err := os.ReadDir(dir)
	if err != nil {
		return
	}
	type item struct {
		path string
		mod  int64
	}
	items := make([]item, 0)
	for _, e := range entries {
		if e.IsDir() || !strings.HasPrefix(e.Name(), prefix) {
			continue
		}
		info, err := e.Info()
		if err != nil {
			continue
		}
		items = append(items, item{filepath.Join(dir, e.Name()), info.ModTime().UnixNano()})
	}
	sort.Slice(items, func(i, j int) bool { return items[i].mod > items[j].mod })
	for i := keep; i < len(items); i++ {
		_ = os.Remove(items[i].path)
	}
}

// PruneSelfBackups is the exported form used by the launcher after a healthy
// confirmation.
func PruneSelfBackups(selfPath string, keep int) {
	pruneSelfBackups(selfPath, keep)
}

// selfReplace swaps the running pierced binary with newBin, writes the pending
// marker and exits with ExitRestartForUpdate for the launcher to restart it.
func (u *Updater) selfReplace(newBin, oldVersion, newVersion, webBackup string) error {
	// The web tree was already swapped before this point. If the control-plane
	// swap or marker write fails, put the old web tree back so the running
	// console does not end up half-updated without a rollback record.
	success := false
	defer func() {
		if webBackup != "" && !success {
			if err := RestoreWebBackup(u.opts.WebDir, webBackup); err != nil {
				u.log.Warn("restore web_dir after self-update failure failed", "backup", webBackup, "err", err)
			}
		}
	}()
	selfPath := u.opts.SelfPath
	if selfPath == "" {
		return errors.New("self path is empty")
	}
	if strings.TrimSpace(u.opts.DataDir) == "" {
		return errors.New("data dir is empty for update marker")
	}
	dir := filepath.Dir(selfPath)
	if err := checkDirWritable(dir); err != nil {
		return fmt.Errorf("%w: %v", ErrSelfReadOnly, err)
	}
	backupPath := selfPath + ".bak-" + sanitizeVersion(oldVersion)
	if err := copyFileAtomic(selfPath, backupPath, 0o755); err != nil {
		return fmt.Errorf("backup pierced: %w", err)
	}
	pruneKeep := u.keepBackupsNow()
	if pruneKeep < 1 {
		// Keep the just-created backup until the launcher confirms health;
		// finalizeHealthy prunes it later when keep=0.
		pruneKeep = 1
	}
	pruneSelfBackups(selfPath, pruneKeep)
	if err := copyFileAtomic(newBin, selfPath, 0o755); err != nil {
		return fmt.Errorf("install pierced: %w", err)
	}
	marker := NewMarker(oldVersion, newVersion, backupPath)
	marker.WebBackup = webBackup
	u.updateStatus(func(s *Status) { s.Stage = StageRestarting })
	if err := WriteMarker(MarkerPath(u.opts.DataDir), marker); err != nil {
		return fmt.Errorf("write update marker: %w", err)
	}
	// os.Exit skips defers, so stop the data plane explicitly before handing
	// over to the launcher; otherwise the orphaned pierce-server keeps the
	// ports and control socket occupied by the next generation.
	if u.opts.Supervisor != nil {
		stopCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		if err := u.opts.Supervisor.Stop(stopCtx); err != nil {
			u.log.Warn("stop supervisor before update restart failed", "err", err)
		}
		cancel()
	}
	u.log.Info("pierced binary replaced; exiting for launcher restart",
		"from", oldVersion, "to", newVersion, "backup", backupPath,
		"web_backup", webBackup, "exit_code", ExitRestartForUpdate)
	success = true
	u.opts.ExitFunc(ExitRestartForUpdate)
	return nil
}
