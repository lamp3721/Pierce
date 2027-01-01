package logstore

import (
	"bytes"
	"log/slog"
	"strings"
	"testing"
)

func TestRingKeepsNewestAndDropsOldest(t *testing.T) {
	r := New(3)
	for i := 1; i <= 5; i++ {
		r.Append(Line{TS: int64(i), Level: LevelInfo, Source: "pierced", Msg: "line"})
	}
	if got := r.Len(); got != 3 {
		t.Fatalf("len = %d, want 3", got)
	}
	lines := r.Query(0, "", 0)
	if len(lines) != 3 || lines[0].TS != 3 || lines[2].TS != 5 {
		t.Fatalf("ring content = %+v, want ts 3..5", lines)
	}
}

func TestRingQueryLimitLevelSince(t *testing.T) {
	r := New(10)
	r.Append(Line{TS: 100, Level: LevelDebug, Msg: "d"})
	r.Append(Line{TS: 200, Level: LevelInfo, Msg: "i"})
	r.Append(Line{TS: 300, Level: LevelWarn, Msg: "w"})
	r.Append(Line{TS: 400, Level: LevelError, Msg: "e"})

	if got := r.Query(2, "", 0); len(got) != 2 || got[0].TS != 300 || got[1].TS != 400 {
		t.Fatalf("limit=2 = %+v", got)
	}
	if got := r.Query(0, "warn", 0); len(got) != 2 || got[0].Level != LevelWarn || got[1].Level != LevelError {
		t.Fatalf("level=warn = %+v", got)
	}
	if got := r.Query(0, "error", 0); len(got) != 1 || got[0].Msg != "e" {
		t.Fatalf("level=error = %+v", got)
	}
	if got := r.Query(0, "", 300); len(got) != 2 || got[0].TS != 300 {
		t.Fatalf("since=300 = %+v", got)
	}
	// level is a floor: "debug" keeps everything at or above debug.
	if got := r.Query(0, "debug", 250); len(got) != 2 || got[0].TS != 300 {
		t.Fatalf("debug+since=250 = %+v", got)
	}
	if got := r.Query(0, "warn", 350); len(got) != 1 || got[0].TS != 400 {
		t.Fatalf("warn+since=350 = %+v", got)
	}
}

func TestParseLevel(t *testing.T) {
	if _, ok := ParseLevel(""); ok {
		t.Fatalf("empty level must mean no filter")
	}
	if rank, ok := ParseLevel("WARN"); !ok || rank != 2 {
		t.Fatalf("warn rank = %d ok=%v", rank, ok)
	}
	if _, ok := ParseLevel("trace"); ok {
		t.Fatalf("unknown level must be rejected")
	}
}

func TestHandlerWritesStdoutAndRing(t *testing.T) {
	r := New(10)
	var out bytes.Buffer
	logger := slog.New(NewHandler(r, "pierced", slog.HandlerOptions{Level: slog.LevelInfo}, &out))

	logger.Info("pierced listening", "addr", "0.0.0.0:8080")
	logger.Warn("data plane noisy", "src", "rust.stderr")
	logger.Debug("filtered out")

	if !strings.Contains(out.String(), "pierced listening") {
		t.Fatalf("stdout missing record: %q", out.String())
	}
	lines := r.Query(0, "", 0)
	if len(lines) != 2 {
		t.Fatalf("ring = %+v, want 2 lines (debug filtered by level)", lines)
	}
	if lines[0].Source != "pierced" || !strings.Contains(lines[0].Msg, "0.0.0.0:8080") {
		t.Fatalf("first line = %+v", lines[0])
	}
	if lines[0].Level != LevelInfo {
		t.Fatalf("first level = %q", lines[0].Level)
	}
	// Child-process lines carry src=rust.stderr; it becomes the source and is
	// stripped from the message.
	if lines[1].Source != "rust.stderr" {
		t.Fatalf("second source = %q, want rust.stderr", lines[1].Source)
	}
	if strings.Contains(lines[1].Msg, "src=") {
		t.Fatalf("src must not repeat inside msg: %q", lines[1].Msg)
	}
	if lines[1].TS == 0 {
		t.Fatalf("ts must be set")
	}
}

func TestRingSubscribeReceivesNewLines(t *testing.T) {
	r := New(4)
	ch, unsubscribe := r.Subscribe()
	defer unsubscribe()
	r.Append(Line{TS: 1, Level: LevelInfo, Msg: "hello"})
	select {
	case l := <-ch:
		if l.Msg != "hello" {
			t.Fatalf("subscriber got %+v", l)
		}
	default:
		t.Fatalf("subscriber did not receive the line")
	}
}

func TestHandlerWithGroupAndAttrs(t *testing.T) {
	r := New(10)
	var out bytes.Buffer
	base := NewHandler(r, "pierced", slog.HandlerOptions{Level: slog.LevelInfo}, &out)
	logger := slog.New(base).With("component", "api").WithGroup("req")
	logger.Info("handled", "path", "/api/logs")

	lines := r.Query(0, "", 0)
	if len(lines) != 1 {
		t.Fatalf("ring = %+v", lines)
	}
	msg := lines[0].Msg
	if !strings.Contains(msg, "component=api") || !strings.Contains(msg, "req.path=/api/logs") {
		t.Fatalf("grouped/attrs message = %q", msg)
	}
}
