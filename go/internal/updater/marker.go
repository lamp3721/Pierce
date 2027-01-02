package updater

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"time"
)

// ExitRestartForUpdate is the exit code pierced returns after replacing its own
// binary. pierce-server-init treats it as "restart immediately, no crash count/backoff".
const ExitRestartForUpdate = 76

// Marker states written by the updater / launcher.
const (
	MarkerStatePending    = "pending"
	MarkerStateHealthy    = "healthy"
	MarkerStateRolledBack = "rolled_back"
)

// UpdateMarkerFile is the marker name inside data_dir.
const UpdateMarkerFile = "update_pending.json"

// UpdateMarker records a control-plane self-update across the launcher restart.
type UpdateMarker struct {
	OldVersion string `json:"old_version"`
	NewVersion string `json:"new_version"`
	Backup     string `json:"backup"`
	// WebBackup is the old console tree kept at <web_dir>.bak-<version> during
	// a control-plane update. Missing/empty means no web tree was installed
	// (old markers are compatible).
	WebBackup string `json:"web_backup,omitempty"`
	State     string `json:"state"`
	Error     string `json:"error,omitempty"`
	At        int64  `json:"at"`
}

// MarkerPath returns <data_dir>/update_pending.json.
func MarkerPath(dataDir string) string {
	return filepath.Join(dataDir, UpdateMarkerFile)
}

// ReadMarker reads the marker. A missing file returns (nil, nil).
func ReadMarker(path string) (*UpdateMarker, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, nil
		}
		return nil, err
	}
	var m UpdateMarker
	if err := json.Unmarshal(data, &m); err != nil {
		return nil, fmt.Errorf("decode update marker: %w", err)
	}
	return &m, nil
}

// WriteMarker atomically writes the marker with mode 0600.
func WriteMarker(path string, m *UpdateMarker) error {
	data, err := json.MarshalIndent(m, "", "  ")
	if err != nil {
		return err
	}
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	if err := os.Chmod(dir, 0o700); err != nil {
		return err
	}
	tmp, err := os.CreateTemp(dir, ".update-marker-*")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	if _, err := tmp.Write(data); err != nil {
		_ = tmp.Close()
		_ = os.Remove(tmpName)
		return err
	}
	if err := tmp.Chmod(0o600); err != nil {
		_ = tmp.Close()
		_ = os.Remove(tmpName)
		return err
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		_ = os.Remove(tmpName)
		return err
	}
	if err := tmp.Close(); err != nil {
		_ = os.Remove(tmpName)
		return err
	}
	if err := os.Rename(tmpName, path); err != nil {
		_ = os.Remove(tmpName)
		return err
	}
	return nil
}

// RemoveMarker removes the marker; a missing file is not an error.
func RemoveMarker(path string) error {
	if err := os.Remove(path); err != nil && !os.IsNotExist(err) {
		return err
	}
	return nil
}

// NewMarker builds a pending marker stamped with the current time.
func NewMarker(oldVersion, newVersion, backup string) *UpdateMarker {
	return &UpdateMarker{
		OldVersion: oldVersion,
		NewVersion: newVersion,
		Backup:     backup,
		State:      MarkerStatePending,
		At:         time.Now().Unix(),
	}
}
