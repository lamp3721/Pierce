// Benchmark backend for scripts/bench.sh — plain HTTP/1.1, stdlib only.
//
//	/small          -> 1 KiB fixed body
//	/big?bytes=N    -> N bytes streamed in 64 KiB chunks (Content-Length set)
//	/hold?ms=M      -> sleep M ms, then "ok"
package main

import (
	"flag"
	"fmt"
	"io"
	"net/http"
	"os"
	"strconv"
	"strings"
	"time"
)

func main() {
	addr := flag.String("addr", "127.0.0.1:29001", "listen address")
	tlsCert := flag.String("tls-cert", "", "serve TLS with this certificate (PEM)")
	tlsKey := flag.String("tls-key", "", "serve TLS with this private key (PEM)")
	flag.Parse()

	small := make([]byte, 1024)
	for i := range small {
		small[i] = byte('a' + i%26)
	}

	mux := http.NewServeMux()
	mux.HandleFunc("/small", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/plain")
		w.Header().Set("Content-Length", strconv.Itoa(len(small)))
		_, _ = w.Write(small)
	})
	mux.HandleFunc("/big", func(w http.ResponseWriter, r *http.Request) {
		n, _ := strconv.ParseInt(r.URL.Query().Get("bytes"), 10, 64)
		if n <= 0 {
			n = 1 << 20
		}
		w.Header().Set("Content-Type", "application/octet-stream")
		w.Header().Set("Content-Length", strconv.FormatInt(n, 10))
		buf := make([]byte, 64*1024)
		for i := range buf {
			buf[i] = byte(i)
		}
		left := n
		for left > 0 {
			chunk := int64(len(buf))
			if chunk > left {
				chunk = left
			}
			if _, err := w.Write(buf[:chunk]); err != nil {
				return
			}
			left -= chunk
		}
	})
	mux.HandleFunc("/hold", func(w http.ResponseWriter, r *http.Request) {
		ms, _ := strconv.Atoi(r.URL.Query().Get("ms"))
		if ms <= 0 {
			ms = 1000
		}
		warm, _ := strconv.Atoi(r.URL.Query().Get("warm"))
		if warm > 0 {
			// Send `warm` bytes right away so both relay sides touch their
			// 64 KiB buffers (otherwise idle-holding connections only fault in
			// the first page of each buffer), then sleep before finishing.
			w.Header().Set("Content-Length", strconv.Itoa(warm+2))
			buf := make([]byte, 64*1024)
			for i := range buf {
				buf[i] = byte('a' + i%26)
			}
			left := warm
			for left > 0 {
				n := len(buf)
				if n > left {
					n = left
				}
				if _, err := w.Write(buf[:n]); err != nil {
					return
				}
				left -= n
				if f, ok := w.(http.Flusher); ok {
					f.Flush()
				}
			}
			time.Sleep(time.Duration(ms) * time.Millisecond)
			_, _ = io.WriteString(w, "ok")
			return
		}
		time.Sleep(time.Duration(ms) * time.Millisecond)
		_, _ = io.WriteString(w, "ok")
	})
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		io.WriteString(w, strings.Repeat("x", 16))
	})

	srv := &http.Server{
		Addr:    *addr,
		Handler: mux,
		// No read/idle timeouts: pre-dialed ready-pool connections must stay
		// usable while idle (a local idle timeout would be a separate test).
	}
	fmt.Fprintf(os.Stderr, "backend listening on %s tls=%v\n", *addr, *tlsCert != "")
	var err error
	if *tlsCert != "" && *tlsKey != "" {
		// ServeTLS enables HTTP/2 automatically (NextProtos h2 + http/1.1),
		// which is what the passthrough backend needs for h2 measurements.
		err = srv.ListenAndServeTLS(*tlsCert, *tlsKey)
	} else {
		err = srv.ListenAndServe()
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
