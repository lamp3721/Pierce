// Package logstore keeps the last N log lines in memory and exposes them to the
// console via GET /api/logs. The same slog.Handler also writes to stdout, so
// the control plane and the supervised data plane share one log stream
// (supervisor writes child stdout/stderr into the same logger).
package logstore

import (
	"context"
	"io"
	"log/slog"
	"strings"
	"sync"
	"time"
)

// DefaultSize is the ring capacity used when none is given.
const DefaultSize = 2000

// Level names accepted by the level filter.
const (
	LevelDebug = "debug"
	LevelInfo  = "info"
	LevelWarn  = "warn"
	LevelError = "error"
)

// Line is one buffered log record.
type Line struct {
	TS     int64  `json:"ts"`
	Level  string `json:"level"`
	Source string `json:"source"`
	Msg    string `json:"msg"`
}

// LevelString renders a slog level as the short contract name.
func LevelString(l slog.Level) string {
	switch {
	case l >= slog.LevelError:
		return LevelError
	case l >= slog.LevelWarn:
		return LevelWarn
	case l >= slog.LevelInfo:
		return LevelInfo
	default:
		return LevelDebug
	}
}

// LevelRank maps a level name to a comparable rank; unknown names are info.
func LevelRank(name string) int {
	switch strings.ToLower(strings.TrimSpace(name)) {
	case LevelDebug:
		return 0
	case LevelWarn, "warning":
		return 2
	case LevelError:
		return 3
	default:
		return 1
	}
}

// ParseLevel reports whether name is a usable filter and returns its rank.
// An empty name means "no filter" (ok=false).
func ParseLevel(name string) (int, bool) {
	switch strings.ToLower(strings.TrimSpace(name)) {
	case "":
		return 0, false
	case LevelDebug, LevelInfo, LevelWarn, "warning", LevelError:
		return LevelRank(name), true
	default:
		return 0, false
	}
}

// Ring is a fixed-size, thread-safe ring buffer of log lines with optional
// live subscribers (used by the SSE follow endpoint).
type Ring struct {
	mu   sync.Mutex
	buf  []Line
	size int
	subs map[chan Line]struct{}
}

// New creates a ring holding at most size lines (DefaultSize when <= 0).
func New(size int) *Ring {
	if size <= 0 {
		size = DefaultSize
	}
	return &Ring{
		buf:  make([]Line, 0, size),
		size: size,
		subs: make(map[chan Line]struct{}),
	}
}

// Size returns the ring capacity.
func (r *Ring) Size() int {
	if r == nil {
		return 0
	}
	return r.size
}

// Len returns the number of buffered lines.
func (r *Ring) Len() int {
	if r == nil {
		return 0
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	return len(r.buf)
}

// Append stores one line, dropping the oldest when full, then notifies
// subscribers without blocking them.
func (r *Ring) Append(l Line) {
	if r == nil {
		return
	}
	r.mu.Lock()
	if len(r.buf) >= r.size {
		copy(r.buf, r.buf[len(r.buf)-r.size+1:])
		r.buf = r.buf[:r.size-1]
	}
	r.buf = append(r.buf, l)
	subs := make([]chan Line, 0, len(r.subs))
	for ch := range r.subs {
		subs = append(subs, ch)
	}
	r.mu.Unlock()
	for _, ch := range subs {
		select {
		case ch <- l:
		default:
		}
	}
}

// Query returns matching lines in chronological order. limit <= 0 means "all";
// level filters to lines at or above that level; since drops older lines.
func (r *Ring) Query(limit int, level string, since int64) []Line {
	out := make([]Line, 0, 16)
	if r == nil {
		return out
	}
	minRank, filter := ParseLevel(level)
	r.mu.Lock()
	for _, l := range r.buf {
		if since > 0 && l.TS < since {
			continue
		}
		if filter && LevelRank(l.Level) < minRank {
			continue
		}
		out = append(out, l)
	}
	r.mu.Unlock()
	if limit > 0 && len(out) > limit {
		out = out[len(out)-limit:]
	}
	return out
}

// Subscribe returns a channel receiving new lines and an unsubscribe func.
// Slow subscribers lose lines instead of blocking the writer.
func (r *Ring) Subscribe() (<-chan Line, func()) {
	ch := make(chan Line, 256)
	if r == nil {
		return ch, func() {}
	}
	r.mu.Lock()
	r.subs[ch] = struct{}{}
	r.mu.Unlock()
	return ch, func() {
		r.mu.Lock()
		delete(r.subs, ch)
		r.mu.Unlock()
	}
}

// Handler is a slog.Handler that renders each record to inner (usually stdout)
// and appends it to the ring buffer tagged with a source.
type Handler struct {
	ring   *Ring
	source string
	opts   slog.HandlerOptions
	inner  slog.Handler
	groups []string
	attrs  []slog.Attr
}

// NewLogger builds a logger writing to w and into ring.
func NewLogger(ring *Ring, source string, level slog.Level, w io.Writer) *slog.Logger {
	return slog.New(NewHandler(ring, source, slog.HandlerOptions{Level: level}, w))
}

// NewHandler builds the dual handler (stdout + ring).
func NewHandler(ring *Ring, source string, opts slog.HandlerOptions, w io.Writer) slog.Handler {
	return &Handler{
		ring:   ring,
		source: source,
		opts:   opts,
		inner:  slog.NewTextHandler(w, &opts),
	}
}

// Enabled reports whether the underlying stdout handler accepts l.
func (h *Handler) Enabled(ctx context.Context, l slog.Level) bool {
	return h.inner.Enabled(ctx, l)
}

// Handle renders the record for the ring and forwards it to stdout.
func (h *Handler) Handle(ctx context.Context, r slog.Record) error {
	if h.ring != nil {
		h.ring.Append(Line{
			TS:     recordTime(r),
			Level:  LevelString(r.Level),
			Source: h.recordSource(r),
			Msg:    h.render(ctx, r),
		})
	}
	return h.inner.Handle(ctx, r)
}

// WithAttrs returns a handler whose ring lines include as. Attributes added
// inside a group are stored with the group prefix baked in.
func (h *Handler) WithAttrs(as []slog.Attr) slog.Handler {
	if len(as) == 0 {
		return h
	}
	nh := *h
	nh.inner = h.inner.WithAttrs(as)
	prefix := strings.Join(h.groups, ".")
	merged := make([]slog.Attr, 0, len(h.attrs)+len(as))
	merged = append(merged, h.attrs...)
	for _, a := range as {
		if prefix != "" && a.Key != "" {
			a.Key = prefix + "." + a.Key
		}
		merged = append(merged, a)
	}
	nh.attrs = merged
	return &nh
}

// WithGroup returns a handler whose ring lines nest under name.
func (h *Handler) WithGroup(name string) slog.Handler {
	if name == "" {
		return h
	}
	nh := *h
	nh.inner = h.inner.WithGroup(name)
	nh.groups = append(append([]string{}, h.groups...), name)
	return &nh
}

// recordSource prefers the "src" attribute (set by the supervisor for child
// process output) over the handler's own source tag.
func (h *Handler) recordSource(r slog.Record) string {
	for _, a := range h.attrs {
		if a.Key == "src" {
			if s := strings.TrimSpace(a.Value.String()); s != "" {
				return s
			}
		}
	}
	src := h.source
	r.Attrs(func(a slog.Attr) bool {
		if a.Key == "src" {
			if s := strings.TrimSpace(a.Value.String()); s != "" {
				src = s
			}
			return false
		}
		return true
	})
	return src
}

// render flattens the record into a TextHandler-style line (message then
// key=value pairs). The message is written verbatim: child-process lines are
// already `... INFO ...` text, and wrapping them in msg="..." would double the
// escaping the console has to undo.
func (h *Handler) render(ctx context.Context, r slog.Record) string {
	var b strings.Builder
	b.WriteString(r.Message)
	groupPrefix := strings.Join(h.groups, ".")
	write := func(a slog.Attr, group string) {
		if a.Key == "" || a.Key == slog.TimeKey || a.Key == slog.LevelKey ||
			a.Key == slog.SourceKey || a.Key == "src" {
			// src has its own JSON field; the rest are already in the envelope.
			return
		}
		if b.Len() > 0 {
			b.WriteByte(' ')
		}
		if group != "" {
			b.WriteString(group)
			b.WriteByte('.')
		}
		b.WriteString(a.Key)
		b.WriteByte('=')
		b.WriteString(a.Value.String())
	}
	// Attrs captured via WithAttrs already carry their group prefix.
	for _, a := range h.attrs {
		write(a, "")
	}
	// Attrs attached to the record itself sit inside the current group path.
	r.Attrs(func(a slog.Attr) bool {
		write(a, groupPrefix)
		return true
	})
	return b.String()
}

func recordTime(r slog.Record) int64 {
	if r.Time.IsZero() {
		return time.Now().Unix()
	}
	return r.Time.Unix()
}
