// Package tailnet embeds a Tailscale node in the app. Kotlin reaches the
// tailnet through a loopback HTTP CONNECT proxy (Proxy()), so HttpURLConnection,
// ExoPlayer and the WebView all go through the node with MagicDNS names intact.
//
// Everything exported is gomobile-friendly (strings, ints, errors) and
// recovers from panics: a panic across the boundary kills the process.
package tailnet

import (
	"bufio"
	"context"
	"crypto/rand"
	"crypto/subtle"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"os"
	"regexp"
	"strings"
	"sync"
	"time"

	// Makes tsnet work for an Android app UID: a netmon fallback (net.Interfaces
	// is denied), DNS without /etc/resolv.conf and the system CA roots.
	_ "tailscale.com/feature/androidbin"
	"tailscale.com/tsnet"
)

var (
	mu       sync.Mutex
	srv      *tsnet.Server
	listener net.Listener
	proxy    string
	token    string // per-run secret every proxy request must present
	authURL  string
	lastErr  string
	logs     []string
)

var urlRe = regexp.MustCompile(`https://\S+`)

func logf(format string, args ...any) {
	line := fmt.Sprintf(format, args...)
	log.Printf("tailnet: %s", line)
	mu.Lock()
	defer mu.Unlock()
	logs = append(logs, time.Now().Format("15:04:05 ")+strings.TrimRight(line, "\n"))
	if len(logs) > 300 {
		logs = logs[len(logs)-300:]
	}
}

// userLogf receives the messages meant for the user, including the sign-in link.
func userLogf(format string, args ...any) {
	line := fmt.Sprintf(format, args...)
	logf("user: %s", line)
	lower := strings.ToLower(line)
	if u := urlRe.FindString(line); u != "" && (strings.Contains(lower, "login") || strings.Contains(lower, "go to")) {
		mu.Lock()
		authURL = u
		mu.Unlock()
	}
}

// Start brings the node up in the background and opens the loopback proxy.
// It returns once the proxy is listening; Status() says how the node is doing.
func Start(stateDir, hostname string) (err error) {
	defer func() {
		if r := recover(); r != nil {
			err = fmt.Errorf("tailnet panic: %v", r)
		}
	}()
	// An app process has no HOME or cache dir, and tailscale's log setup
	// panics without one ("no safe place found to store log state"). Point it
	// at our state dir, and do not upload logs to Tailscale at all.
	os.Setenv("TS_NO_LOGS_NO_SUPPORT", "true")
	for _, k := range []string{"HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "STATE_DIRECTORY", "CACHE_DIRECTORY"} {
		if os.Getenv(k) == "" {
			os.Setenv(k, stateDir)
		}
	}
	mu.Lock()
	if srv != nil {
		mu.Unlock()
		return nil
	}
	s := &tsnet.Server{
		Dir:      stateDir,
		Hostname: hostname,
		Logf:     logf,
		UserLogf: userLogf,
	}
	mu.Unlock()

	if err := s.Start(); err != nil {
		setErr(err)
		return err
	}
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		s.Close()
		setErr(err)
		return err
	}
	raw := make([]byte, 24)
	if _, err := rand.Read(raw); err != nil {
		ln.Close()
		s.Close()
		setErr(err)
		return err
	}
	mu.Lock()
	srv, listener, proxy, lastErr = s, ln, ln.Addr().String(), ""
	token = base64.RawURLEncoding.EncodeToString(raw)
	mu.Unlock()
	go serve(s, ln)
	return nil
}

func setErr(err error) {
	mu.Lock()
	lastErr = err.Error()
	mu.Unlock()
}

// Stop shuts the node and the proxy down.
func Stop() {
	defer func() { _ = recover() }()
	mu.Lock()
	s, ln := srv, listener
	srv, listener, proxy, token = nil, nil, "", ""
	mu.Unlock()
	if ln != nil {
		ln.Close()
	}
	if s != nil {
		s.Close()
	}
}

// Proxy is "127.0.0.1:port" of the CONNECT proxy, or "" before Start.
func Proxy() string {
	mu.Lock()
	defer mu.Unlock()
	return proxy
}

// ProxyToken is the password (user "musiclib") the proxy demands as HTTP Basic
// proxy authentication; new on every Start. Empty before Start.
func ProxyToken() string {
	mu.Lock()
	defer mu.Unlock()
	return token
}

// authorized checks Proxy-Authorization in constant time.
func authorized(h http.Header) bool {
	mu.Lock()
	want := token
	mu.Unlock()
	if want == "" {
		return false
	}
	r := http.Request{Header: http.Header{"Authorization": {h.Get("Proxy-Authorization")}}}
	user, pass, ok := r.BasicAuth()
	return ok && user == "musiclib" && subtle.ConstantTimeCompare([]byte(pass), []byte(want)) == 1
}

type status struct {
	State   string   `json:"state"`
	AuthURL string   `json:"auth_url"`
	Proxy   string   `json:"proxy"`
	IPs     []string `json:"ips"`
	Error   string   `json:"error"`
}

// Status is JSON: {"state","auth_url","proxy","ips","error"}.
func Status() (out string) {
	defer func() {
		if r := recover(); r != nil {
			out = fmt.Sprintf(`{"state":"panic","error":%q}`, fmt.Sprint(r))
		}
	}()
	mu.Lock()
	s, st := srv, status{AuthURL: authURL, Proxy: proxy, Error: lastErr}
	mu.Unlock()
	if s == nil {
		st.State = "stopped"
	} else {
		st.State = "starting"
		lc, err := s.LocalClient()
		if err == nil {
			ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
			defer cancel()
			if ts, err := lc.StatusWithoutPeers(ctx); err == nil {
				st.State = ts.BackendState
				if ts.AuthURL != "" {
					st.AuthURL = ts.AuthURL
				}
				for _, ip := range ts.TailscaleIPs {
					st.IPs = append(st.IPs, ip.String())
				}
			} else {
				st.Error = err.Error()
			}
		}
	}
	b, _ := json.Marshal(st)
	return string(b)
}

// Logs returns the recent node log, newest last.
func Logs() string {
	mu.Lock()
	defer mu.Unlock()
	return strings.Join(logs, "\n")
}

// allowed: only the tailnet's MagicDNS names, HTTPS. The proxy is reachable by
// every app on the phone, so it must not be an open relay.
func allowed(hostport string) bool {
	host, port, err := net.SplitHostPort(hostport)
	if err != nil || port != "443" {
		return false
	}
	return strings.HasSuffix(strings.ToLower(host), ".ts.net")
}

func serve(s *tsnet.Server, ln net.Listener) {
	for {
		c, err := ln.Accept()
		if err != nil {
			return
		}
		go func() {
			defer func() { _ = recover() }()
			handle(s, c)
		}()
	}
}

func handle(s *tsnet.Server, c net.Conn) {
	defer c.Close()
	br := bufio.NewReader(c)
	var req *http.Request
	// A client without credentials gets a 407 and retries on the same
	// connection (Android's HttpURLConnection does), so keep reading.
	for attempt := 0; ; attempt++ {
		c.SetReadDeadline(time.Now().Add(15 * time.Second))
		r, err := http.ReadRequest(br)
		if err != nil {
			return
		}
		c.SetReadDeadline(time.Time{})
		if authorized(r.Header) {
			req = r
			break
		}
		if attempt >= 3 {
			return
		}
		io.WriteString(c, "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"musiclib\"\r\nContent-Length: 0\r\n\r\n")
	}
	if req.Method != http.MethodConnect || !allowed(req.Host) {
		io.WriteString(c, "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
		return
	}
	logf("connect %s", req.Host)
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	up, err := s.Dial(ctx, "tcp", req.Host)
	if err != nil {
		logf("dial %s: %v", req.Host, err)
		io.WriteString(c, "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
		return
	}
	defer up.Close()
	io.WriteString(c, "HTTP/1.1 200 Connection Established\r\n\r\n")
	done := make(chan struct{}, 2)
	go func() {
		io.Copy(up, br)
		if cw, ok := up.(interface{ CloseWrite() error }); ok {
			cw.CloseWrite()
		}
		done <- struct{}{}
	}()
	go func() { io.Copy(c, up); done <- struct{}{} }()
	<-done
}
