// Command pierced is the Go control plane for Pierce.
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"syscall"
	"time"

	"pierce/pierced/internal/api"
	"pierce/pierced/internal/auth"
	"pierce/pierced/internal/config"
	"pierce/pierced/internal/logstore"
	"pierce/pierced/internal/store"
	"pierce/pierced/internal/supervisor"
	"pierce/pierced/internal/updater"
	"pierce/pierced/internal/version"
)

func main() {
	if err := run(); err != nil {
		fmt.Fprintf(os.Stderr, "pierced: %v\n", err)
		os.Exit(1)
	}
}

func run() error {
	configPath := flag.String("config", "pierced.toml", "path to pierced TOML config")
	flag.Parse()

	// One handler writes to stdout and into the ring buffer the console reads
	// (GET /api/logs). The supervisor shares this logger, so the data plane's
	// stdout/stderr ends up in the same buffer with source "rust.stdout" /
	// "rust.stderr".
	ring := logstore.New(logstore.DefaultSize)
	logger := slog.New(logstore.NewHandler(ring, "pierced",
		slog.HandlerOptions{Level: slog.LevelInfo}, os.Stdout))
	slog.SetDefault(logger)

	// Every default path is anchored to the pierced binary's directory, never
	// to the current working directory: a release tarball unpacked anywhere
	// keeps its config/data/web next to the binary.
	exeDir, err := config.ExecutableDir()
	if err != nil {
		return err
	}
	path := *configPath
	if envPath := os.Getenv("PIERCE_CONFIG"); envPath != "" && (path == "pierced.toml" || path == "") {
		path = envPath
	}
	absConfig := config.ResolveConfigPath(path, exeDir)
	if created, err := config.EnsureFile(absConfig); err != nil {
		return err
	} else if created {
		logger.Info("generated default config", "path", absConfig)
	}
	cfg, err := config.Load(absConfig)
	if err != nil {
		return err
	}
	if !filepath.IsAbs(cfg.DataDir) {
		return fmt.Errorf("data_dir 必须是绝对路径或配置目录下的相对路径（当前为 %q）", cfg.DataDir)
	}
	// Self-hosted update packages live in update_dir. It is created on demand
	// so operators can simply drop archives in; a failure is not fatal (the
	// server keeps running, updates just fall back to update_url).
	if dir := cfg.UpdateDir; dir != "" {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			logger.Warn("create update_dir failed", "dir", dir, "err", err)
		} else {
			logger.Info("self-hosted updates", "update_dir", dir,
				"base_url", cfg.UpdateBaseURL)
		}
	}

	st, err := store.Open(cfg.DataDir)
	if err != nil {
		return err
	}
	defer func() {
		if err := st.Close(); err != nil {
			logger.Warn("close store", "err", err)
		}
	}()

	// v3 model migration (docs/spec-v3.md §4): convert v2 mode/local/path_prefix
	// rows to kind=site|port once. Each converted row leaves one log line; a
	// second start is a no-op (settings.schema_version).
	migrations, err := st.MigrateTunnelsToV3()
	if err != nil {
		return fmt.Errorf("migrate tunnels to v3: %w", err)
	}
	for _, m := range migrations {
		if m.Warning {
			logger.Warn(m.Message)
			continue
		}
		logger.Info(m.Message)
	}

	created, err := st.EnsureAdmin(cfg.AdminUser, cfg.AdminPassword)
	if err != nil {
		return err
	}
	if created {
		logger.Info("seeded initial admin user", "username", cfg.AdminUser)
	}

	secret, err := auth.LoadOrCreateSecret(cfg.DataDir)
	if err != nil {
		return err
	}
	authMgr := auth.NewManager(secret, st)

	provider := func() (supervisor.ServerConfig, error) {
		return supervisor.BuildConfig(st, cfg)
	}
	rustBin, fellBack, err := config.ResolveRustBin(cfg.RustBin)
	if err != nil {
		return fmt.Errorf("%w（请把 pierce-server 放到与 pierced 同目录，或在配置里把 rust_bin 指向实际位置）", err)
	}
	if fellBack {
		logger.Warn("配置的 rust_bin 不存在，改用与 pierced 同目录下的 pierce-server",
			"configured", cfg.RustBin, "using", rustBin)
	}
	clientUpdates := supervisor.NewClientUpdateStore()
	sup := supervisor.New(supervisor.Options{
		DataDir:       cfg.DataDir,
		RustBin:       rustBin,
		Provider:      provider,
		ClientUpdates: clientUpdates,
		Logger:        logger,
	})

	rootCtx, rootCancel := context.WithCancel(context.Background())
	defer rootCancel()

	sup.Start(rootCtx)

	up := updater.New(updater.Options{
		URL:                  cfg.UpdateURL,
		Interval:             time.Duration(cfg.UpdateIntervalSec) * time.Second,
		Timeout:              time.Duration(cfg.UpdateTimeoutSec) * time.Second,
		DownloadStallTimeout: time.Duration(cfg.UpdateStallTimeoutSec) * time.Second,
		KeepBackups:          cfg.UpdateKeepBackups,
		Insecure:             cfg.UpdateCheckInsecure,
		CurrentVersion:       version.Version,
		BinaryPath:           sup.BinPath(),
		Supervisor:           sup,
		HealthTimeout:        30 * time.Second,
		Logger:               logger,
		UpdateDir:            cfg.UpdateDir,
		DataDir:              cfg.DataDir,
	})
	up.WatchUpdateMarker(rootCtx)

	apiSrv := api.New(cfg, st, authMgr, sup, logger)
	apiSrv.SetUpdater(up)
	apiSrv.SetClientUpdates(clientUpdates)
	apiSrv.SetLogs(ring)
	// Stored console settings override TOML/env, so push the full update policy
	// before the loop starts (and before any interval is armed).
	apiSrv.SyncUpdateSettings()
	up.Start(rootCtx)
	httpSrv := &http.Server{
		Addr:              cfg.Listen,
		Handler:           apiSrv.Handler(),
		ReadHeaderTimeout: 10 * time.Second,
		BaseContext: func(net.Listener) context.Context {
			return rootCtx
		},
	}

	errCh := make(chan error, 1)
	go func() {
		logger.Info("pierced listening", "addr", cfg.Listen, "version", version.Version,
			"data_dir", cfg.DataDir, "web_dir", cfg.WebDir)
		err := httpSrv.ListenAndServe()
		if errors.Is(err, http.ErrServerClosed) {
			err = nil
		}
		errCh <- err
	}()

	sigCh := make(chan os.Signal, 1)
	signal.Notify(sigCh, syscall.SIGINT, syscall.SIGTERM)
	defer signal.Stop(sigCh)

	var serveErr error
	select {
	case sig := <-sigCh:
		logger.Info("shutdown signal received", "signal", sig.String())
	case err := <-errCh:
		serveErr = err
		if err != nil {
			logger.Error("http server failed", "err", err)
		}
	}

	rootCancel()

	upCtx, upCancel := context.WithTimeout(context.Background(), 3*time.Second)
	if err := up.Stop(upCtx); err != nil {
		logger.Warn("updater shutdown", "err", err)
	}
	upCancel()

	shutdownCtx, shutdownCancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer shutdownCancel()
	if err := httpSrv.Shutdown(shutdownCtx); err != nil {
		logger.Warn("http shutdown", "err", err)
	}

	supCtx, supCancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer supCancel()
	if err := sup.Stop(supCtx); err != nil {
		logger.Warn("supervisor shutdown", "err", err)
	}

	logger.Info("pierced stopped")
	return serveErr
}
