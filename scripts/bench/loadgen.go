// Benchmark load generator for scripts/bench.sh — stdlib only, no HTTP/2.
//
// Subcommands:
//
//	latency     -url U [-fresh] [-conc C] [-n N] [-dur SEC] [-sni H] [-insecure] [-addr HOST:PORT] [-host H] [-timeout MS]
//	throughput  -url U [-streams S] [-timeout MS] [-sni H] [-insecure] [-addr HOST:PORT] [-host H]
//	hold        -addr HOST:PORT -conns N -hold-ms M -readyfile PATH
//
// Every command prints one JSON object on stdout.
package main

import (
	"context"
	"crypto/tls"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

func makeClient(addr, sni, host string, insecure, fresh bool, conc int, http2 bool) *http.Client {
	dialer := &net.Dialer{Timeout: 5 * time.Second}
	tr := &http.Transport{
		DisableKeepAlives:     fresh,
		MaxIdleConns:          conc * 2,
		MaxIdleConnsPerHost:   conc * 2,
		MaxConnsPerHost:       conc * 2,
		ForceAttemptHTTP2:     http2,
		TLSHandshakeTimeout:   5 * time.Second,
		ResponseHeaderTimeout: 60 * time.Second,
		DialContext: func(ctx context.Context, network, a string) (net.Conn, error) {
			if addr != "" {
				a = addr
			}
			return dialer.DialContext(ctx, network, a)
		},
	}
	tlsCfg := &tls.Config{
		InsecureSkipVerify: insecure,
		ServerName:         sni,
	}
	// Pin HTTP/1.1 unless HTTP/2 was requested. Leaving NextProtos empty lets
	// net/http set up its built-in HTTP/2 transport (stdlib only, no x/net).
	if !http2 {
		tlsCfg.NextProtos = []string{"http/1.1"}
	}
	tr.TLSClientConfig = tlsCfg
	return &http.Client{Transport: tr, Timeout: 60 * time.Second}
}

func makeReq(url, host string) (*http.Request, error) {
	req, err := http.NewRequest("GET", url, nil)
	if err != nil {
		return nil, err
	}
	if host != "" {
		req.Host = host
	}
	return req, nil
}

func percentile(sorted []float64, p float64) float64 {
	if len(sorted) == 0 {
		return 0
	}
	i := int(p * float64(len(sorted)-1))
	if i < 0 {
		i = 0
	}
	if i >= len(sorted) {
		i = len(sorted) - 1
	}
	return sorted[i]
}

func cmdLatency(args []string) {
	fs := flag.NewFlagSet("latency", flag.ExitOnError)
	url := fs.String("url", "", "request URL")
	fresh := fs.Bool("fresh", false, "new TCP/TLS connection per request")
	conc := fs.Int("conc", 1, "concurrent workers")
	n := fs.Int("n", 100, "requests per worker (ignored when -dur > 0)")
	dur := fs.Float64("dur", 0, "run for this many seconds instead of -n")
	sni := fs.String("sni", "", "TLS SNI")
	insecure := fs.Bool("insecure", false, "skip TLS verify")
	addr := fs.String("addr", "", "override dial address")
	host := fs.String("host", "", "override Host header")
	http2 := fs.Bool("http2", false, "negotiate HTTP/2 over TLS")
	timeoutMs := fs.Int("timeout", 5000, "per-request timeout ms")
	fs.Parse(args)

	client := makeClient(*addr, *sni, *host, *insecure, *fresh, *conc, *http2)
	if *timeoutMs > 0 {
		client.Timeout = time.Duration(*timeoutMs) * time.Millisecond
	}
	var mu sync.Mutex
	var lat []float64
	var errs int64
	var total int64
	reasons := map[string]int{}
	start := time.Now()
	deadline := start.Add(time.Duration(*dur * float64(time.Second)))
	var wg sync.WaitGroup
	for w := 0; w < *conc; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			local := make([]float64, 0, 256)
			localErrs := int64(0)
			localCount := int64(0)
			localReasons := map[string]int{}
			for {
				if *dur > 0 {
					if time.Now().After(deadline) {
						break
					}
				} else if int(localCount) >= *n {
					break
				}
				req, err := makeReq(*url, *host)
				if err != nil {
					localErrs++
					localCount++
					localReasons[errString(err)]++
					continue
				}
				t0 := time.Now()
				resp, err := client.Do(req)
				if err != nil {
					localErrs++
					localCount++
					localReasons[errString(err)]++
					continue
				}
				_, _ = io.Copy(io.Discard, resp.Body)
				resp.Body.Close()
				if resp.StatusCode != 200 {
					localErrs++
					localReasons[fmt.Sprintf("status %d", resp.StatusCode)]++
				}
				local = append(local, float64(time.Since(t0).Microseconds())/1000.0)
				localCount++
			}
			mu.Lock()
			lat = append(lat, local...)
			errs += localErrs
			total += localCount
			for k, v := range localReasons {
				reasons[k] += v
			}
			mu.Unlock()
		}()
	}
	wg.Wait()
	elapsed := time.Since(start).Seconds()
	sort.Float64s(lat)
	out := map[string]any{
		"cmd":     "latency",
		"fresh":   *fresh,
		"http2":   *http2,
		"conc":    *conc,
		"total":   total,
		"errors":  errs,
		"p50_ms":  round3(percentile(lat, 0.50)),
		"p90_ms":  round3(percentile(lat, 0.90)),
		"p95_ms":  round3(percentile(lat, 0.95)),
		"p99_ms":  round3(percentile(lat, 0.99)),
		"max_ms":  round3(percentile(lat, 1.0)),
		"rps":     round3(float64(total) / elapsed),
		"elapsed": round3(elapsed),
		"reasons": reasons,
	}
	b, _ := json.Marshal(out)
	fmt.Println(string(b))
}

func cmdThroughput(args []string) {
	fs := flag.NewFlagSet("throughput", flag.ExitOnError)
	url := fs.String("url", "", "request URL")
	streams := fs.Int("streams", 1, "concurrent streams")
	sni := fs.String("sni", "", "TLS SNI")
	insecure := fs.Bool("insecure", false, "skip TLS verify")
	addr := fs.String("addr", "", "override dial address")
	host := fs.String("host", "", "override Host header")
	http2 := fs.Bool("http2", false, "negotiate HTTP/2 over TLS")
	timeoutMs := fs.Int("timeout", 60000, "per-request timeout ms")
	fs.Parse(args)

	client := makeClient(*addr, *sni, *host, *insecure, true, *streams, *http2)
	client.Timeout = time.Duration(*timeoutMs) * time.Millisecond
	var wg sync.WaitGroup
	var bytes int64
	var errs int64
	start := time.Now()
	for s := 0; s < *streams; s++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			req, err := makeReq(*url, *host)
			if err != nil {
				atomic.AddInt64(&errs, 1)
				return
			}
			resp, err := client.Do(req)
			if err != nil {
				atomic.AddInt64(&errs, 1)
				return
			}
			buf := make([]byte, 256*1024)
			var got int64
			for {
				n, err := resp.Body.Read(buf)
				got += int64(n)
				if err != nil {
					break
				}
			}
			resp.Body.Close()
			if resp.StatusCode != 200 {
				atomic.AddInt64(&errs, 1)
			}
			atomic.AddInt64(&bytes, got)
		}()
	}
	wg.Wait()
	elapsed := time.Since(start).Seconds()
	out := map[string]any{
		"cmd":      "throughput",
		"streams":  *streams,
		"bytes":    bytes,
		"errors":   errs,
		"elapsed":  round3(elapsed),
		"mb_per_s": round3(float64(bytes) / elapsed / 1e6),
		"mbps":     round3(float64(bytes) * 8 / elapsed / 1e6),
	}
	b, _ := json.Marshal(out)
	fmt.Println(string(b))
}

// hold opens N connections that each send a request to /hold?ms=... and stay
// open for hold-ms; connections the proxy closed early count as failed.
// Writes a ready marker file (ok fail) and prints JSON when done.
func cmdHold(args []string) {
	fs := flag.NewFlagSet("hold", flag.ExitOnError)
	addr := fs.String("addr", "127.0.0.1:28181", "dial address")
	conns := fs.Int("conns", 100, "number of connections")
	holdMs := fs.Int("hold-ms", 3000, "how long to hold the connections")
	readyFile := fs.String("readyfile", "", "write ready marker here")
	path := fs.String("path", "/hold", "request path")
	warm := fs.Int("warm", 65536, "bytes the backend sends before holding (0 to skip)")
	timeoutMs := fs.Int("timeout", 8000, "dial/write timeout ms")
	fs.Parse(args)

	var mu sync.Mutex
	alive := make([]net.Conn, 0, *conns)
	var ok, fail int64
	reasons := map[string]int{}
	addReason := func(r string) {
		mu.Lock()
		reasons[r]++
		mu.Unlock()
	}
	var wg sync.WaitGroup
	deadline := time.Now().Add(time.Duration(*timeoutMs) * time.Millisecond)
	for i := 0; i < *conns; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			d := net.Dialer{Timeout: time.Duration(*timeoutMs) * time.Millisecond}
			c, err := d.Dial("tcp", *addr)
			if err != nil {
				atomic.AddInt64(&fail, 1)
				addReason("dial: " + err.Error())
				return
			}
			req := fmt.Sprintf("GET %s?ms=%d&warm=%d&i=%d HTTP/1.1\r\nHost: bench\r\nConnection: close\r\n\r\n", *path, *holdMs, *warm, i)
			_ = c.SetWriteDeadline(deadline)
			if _, err := c.Write([]byte(req)); err != nil {
				c.Close()
				atomic.AddInt64(&fail, 1)
				addReason("write: " + err.Error())
				return
			}
			// Detect early close by the proxy (e.g. pool empty): the backend
			// sleeps holdMs before answering, so a readable/EOF socket here
			// means the connection was dropped.
			time.Sleep(200 * time.Millisecond)
			_ = c.SetReadDeadline(time.Now().Add(2 * time.Millisecond))
			var b [1]byte
			_, rerr := c.Read(b[:])
			if rerr == nil {
				// Response already arrived (hold-ms small): still alive.
				atomic.AddInt64(&ok, 1)
			} else if ne, isNet := rerr.(net.Error); isNet && ne.Timeout() {
				atomic.AddInt64(&ok, 1)
			} else {
				c.Close()
				atomic.AddInt64(&fail, 1)
				addReason("check: " + rerr.Error())
				return
			}
			mu.Lock()
			alive = append(alive, c)
			mu.Unlock()
		}(i)
	}
	wg.Wait()
	if *readyFile != "" {
		_ = os.WriteFile(*readyFile, []byte(fmt.Sprintf("%d %d\n", ok, fail)), 0644)
	}
	time.Sleep(time.Duration(*holdMs) * time.Millisecond)
	for _, c := range alive {
		c.Close()
	}
	out := map[string]any{"cmd": "hold", "conns": *conns, "ok": ok, "fail": fail, "reasons": reasons}
	b, _ := json.Marshal(out)
	fmt.Println(string(b))
}

func errString(err error) string {
	if err == nil {
		return ""
	}
	var ne net.Error
	if errors.As(err, &ne) && ne.Timeout() {
		return "timeout"
	}
	return err.Error()
}

func round3(v float64) float64 {
	return float64(int64(v*1000+0.5)) / 1000
}

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: loadgen <latency|throughput|hold> [flags]")
		os.Exit(2)
	}
	switch os.Args[1] {
	case "latency":
		cmdLatency(os.Args[2:])
	case "throughput":
		cmdThroughput(os.Args[2:])
	case "hold":
		cmHoldShim(os.Args[2:])
	default:
		fmt.Fprintf(os.Stderr, "unknown subcommand %q\n", os.Args[1])
		os.Exit(2)
	}
}

func cmHoldShim(args []string) { cmdHold(args) }

var _ = strconv.Itoa
var _ = strings.TrimSpace
