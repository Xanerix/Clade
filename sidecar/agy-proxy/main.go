// agy-proxy 是 clade 网关访问 Antigravity 上游时使用的本机转发进程。
//
// 目的：让发往 daily-cloudcode-pa.googleapis.com 的 TLS ClientHello 由 Go 的
// crypto/tls 生成，和真实 agy（Go 编译）一致；同时手写 HTTP/1.1 请求行与头，
// 严格按抓包顺序只发 Host / User-Agent / Content-Length / Authorization /
// Content-Type / Accept-Encoding: gzip，不转发 Accept。
package main

import (
	"bufio"
	"bytes"
	"crypto/tls"
	"encoding/base64"
	"flag"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/url"
	"os"
	"strings"
	"time"
)

const upstreamHeader = "X-Clade-Upstream"

// 单次读取上游响应头或流式 chunk 的超时时间；留足模型深度思考静默窗口。
const upstreamReadTimeout = 300 * time.Second

func main() {
	listen := flag.String("listen", "127.0.0.1:0", "监听地址")
	proxy := flag.String("proxy", "", "上游 HTTP 代理，留空表示直连")
	flag.Parse()

	proxyURL, err := parseProxyURL(*proxy)
	if err != nil {
		log.Fatalf("代理地址无效：%v", err)
	}

	ln, err := net.Listen("tcp", *listen)
	if err != nil {
		log.Fatalf("监听失败：%v", err)
	}
	fmt.Printf("PORT %d\n", ln.Addr().(*net.TCPAddr).Port)
	_ = os.Stdout.Sync()

	// 父进程退出后 stdin 管道关闭，跟着退出，避免残留。
	go func() {
		_, _ = io.Copy(io.Discard, os.Stdin)
		os.Exit(0)
	}()

	srv := &http.Server{
		Handler:           &handler{proxy: proxyURL},
		ReadHeaderTimeout: 10 * time.Second,
	}
	log.Fatal(srv.Serve(ln))
}

func parseProxyURL(raw string) (*url.URL, error) {
	s := strings.TrimSpace(raw)
	if s == "" {
		return nil, nil
	}
	if !strings.Contains(s, "://") {
		s = "http://" + s
	}
	u, err := url.Parse(s)
	if err != nil {
		return nil, err
	}
	scheme := strings.ToLower(u.Scheme)
	if scheme != "http" && scheme != "https" {
		return nil, fmt.Errorf("不支持的代理协议：%s", u.Scheme)
	}
	if u.Hostname() == "" {
		return nil, fmt.Errorf("缺少代理主机：%s", raw)
	}
	u.Scheme = scheme
	return u, nil
}

type handler struct {
	proxy *url.URL
}

func (h *handler) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	base := strings.TrimSpace(r.Header.Get(upstreamHeader))
	if base == "" {
		http.Error(w, "缺少 X-Clade-Upstream", http.StatusBadRequest)
		return
	}
	target, err := url.Parse(base)
	if err != nil {
		http.Error(w, err.Error(), http.StatusBadRequest)
		return
	}
	basePath := strings.TrimRight(target.Path, "/")
	reqPath := r.URL.Path
	if reqPath != "" && !strings.HasPrefix(reqPath, "/") {
		reqPath = "/" + reqPath
	}
	var rawPath string
	if target.RawPath != "" || r.URL.RawPath != "" {
		baseRaw := strings.TrimRight(target.EscapedPath(), "/")
		reqRaw := r.URL.EscapedPath()
		if reqRaw != "" && !strings.HasPrefix(reqRaw, "/") {
			reqRaw = "/" + reqRaw
		}
		rawPath = baseRaw + reqRaw
	}
	target.Path = basePath + reqPath
	target.RawPath = rawPath
	target.RawQuery = r.URL.RawQuery

	body, err := io.ReadAll(r.Body)
	if err != nil {
		http.Error(w, err.Error(), http.StatusBadRequest)
		return
	}

	conn, err := h.dial(target)
	if err != nil {
		http.Error(w, err.Error(), http.StatusBadGateway)
		return
	}
	defer conn.Close()

	// 手写请求行与头，顺序对齐 agy 抓包：
	// Host / User-Agent / Content-Length / Authorization / Content-Type / Accept-Encoding
	var req bytes.Buffer
	fmt.Fprintf(&req, "POST %s HTTP/1.1\r\n", target.RequestURI())
	fmt.Fprintf(&req, "Host: %s\r\n", target.Host)
	if ua := r.Header.Get("User-Agent"); ua != "" {
		fmt.Fprintf(&req, "User-Agent: %s\r\n", ua)
	}
	fmt.Fprintf(&req, "Content-Length: %d\r\n", len(body))
	if auth := r.Header.Get("Authorization"); auth != "" {
		fmt.Fprintf(&req, "Authorization: %s\r\n", auth)
	}
	fmt.Fprintf(&req, "Content-Type: application/json\r\n")
	fmt.Fprintf(&req, "Accept-Encoding: gzip\r\n")
	fmt.Fprintf(&req, "\r\n")
	req.Write(body)

	_ = conn.SetWriteDeadline(time.Now().Add(30 * time.Second))
	if _, err := conn.Write(req.Bytes()); err != nil {
		http.Error(w, err.Error(), http.StatusBadGateway)
		return
	}
	_ = conn.SetWriteDeadline(time.Time{})

	br := bufio.NewReader(conn)
	_ = conn.SetReadDeadline(time.Now().Add(upstreamReadTimeout))
	resp, err := http.ReadResponse(br, &http.Request{Method: http.MethodPost})
	if err != nil {
		http.Error(w, err.Error(), http.StatusBadGateway)
		return
	}
	defer resp.Body.Close()

	for k, vs := range resp.Header {
		if strings.EqualFold(k, "Connection") || strings.EqualFold(k, "Transfer-Encoding") {
			continue
		}
		for _, v := range vs {
			w.Header().Add(k, v)
		}
	}
	w.WriteHeader(resp.StatusCode)

	flusher, _ := w.(http.Flusher)
	buf := make([]byte, 32*1024)
	for {
		_ = conn.SetReadDeadline(time.Now().Add(upstreamReadTimeout))
		n, rerr := resp.Body.Read(buf)
		if n > 0 {
			if _, werr := w.Write(buf[:n]); werr != nil {
				return
			}
			if flusher != nil {
				flusher.Flush()
			}
		}
		if rerr != nil {
			if rerr != io.EOF {
				// 强制中止下游连接，避免 net/http 补发合法的 chunked 结束块让网关误判为正常 EOF。
				panic(http.ErrAbortHandler)
			}
			return
		}
	}
}

func (h *handler) dial(target *url.URL) (net.Conn, error) {
	port := target.Port()
	if port == "" {
		if target.Scheme == "http" {
			port = "80"
		} else {
			port = "443"
		}
	}
	host := net.JoinHostPort(target.Hostname(), port)

	var conn net.Conn
	var err error
	if h.proxy == nil {
		conn, err = net.DialTimeout("tcp", host, 10*time.Second)
	} else {
		conn, err = h.dialViaProxy(host)
	}
	if err != nil {
		return nil, err
	}

	if target.Scheme != "https" {
		return conn, nil
	}
	tconn := tls.Client(conn, &tls.Config{
		ServerName: target.Hostname(),
		NextProtos: []string{"http/1.1"},
	})
	_ = tconn.SetDeadline(time.Now().Add(10 * time.Second))
	if err := tconn.Handshake(); err != nil {
		conn.Close()
		return nil, err
	}
	_ = tconn.SetDeadline(time.Time{})
	return tconn, nil
}

func (h *handler) dialViaProxy(host string) (net.Conn, error) {
	proxyPort := h.proxy.Port()
	if proxyPort == "" {
		if strings.EqualFold(h.proxy.Scheme, "https") {
			proxyPort = "443"
		} else {
			proxyPort = "80"
		}
	}
	proxyAddr := net.JoinHostPort(h.proxy.Hostname(), proxyPort)
	conn, err := net.DialTimeout("tcp", proxyAddr, 10*time.Second)
	if err != nil {
		return nil, err
	}
	_ = conn.SetDeadline(time.Now().Add(10 * time.Second))
	if strings.EqualFold(h.proxy.Scheme, "https") {
		tconn := tls.Client(conn, &tls.Config{ServerName: h.proxy.Hostname()})
		if err := tconn.Handshake(); err != nil {
			conn.Close()
			return nil, err
		}
		conn = tconn
	}
	var connectReq bytes.Buffer
	fmt.Fprintf(&connectReq, "CONNECT %s HTTP/1.1\r\nHost: %s\r\n", host, host)
	if h.proxy.User != nil {
		user := h.proxy.User.Username()
		pass, _ := h.proxy.User.Password()
		cred := base64.StdEncoding.EncodeToString([]byte(user + ":" + pass))
		fmt.Fprintf(&connectReq, "Proxy-Authorization: Basic %s\r\n", cred)
	}
	connectReq.WriteString("\r\n")
	if _, err := conn.Write(connectReq.Bytes()); err != nil {
		conn.Close()
		return nil, err
	}
	br := bufio.NewReader(conn)
	resp, err := http.ReadResponse(br, &http.Request{Method: http.MethodConnect})
	if err != nil {
		conn.Close()
		return nil, err
	}
	if resp.StatusCode != http.StatusOK {
		conn.Close()
		return nil, fmt.Errorf("代理 CONNECT 返回 %d", resp.StatusCode)
	}
	_ = conn.SetDeadline(time.Time{})
	return &bufferedConn{Conn: conn, r: br}, nil
}

// CONNECT 之后 bufio 可能已经读进了上游 TLS 数据，Read 要走缓冲。
type bufferedConn struct {
	net.Conn
	r *bufio.Reader
}

func (c *bufferedConn) Read(p []byte) (int, error) {
	return c.r.Read(p)
}
