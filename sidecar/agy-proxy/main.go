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
	"context"
	"crypto/subtle"
	"crypto/tls"
	"encoding/base64"
	"errors"
	"flag"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/url"
	"os"
	"strings"
	"sync"
	"time"
)

const (
	upstreamHeader = "X-Clade-Upstream"
	tokenHeader    = "X-Clade-Token"

	// 单次读取上游响应头或流式 chunk 的超时时间；留足模型深度思考静默窗口。
	upstreamReadTimeout  = 300 * time.Second
	upstreamWriteTimeout = 60 * time.Second
	dialTimeout          = 10 * time.Second

	// HTTP/1.1 Keep-Alive 连接池参数（略短于常见 LB/代理 60s 空闲断连窗口）。
	maxIdlePerHost  = 8
	idleConnTimeout = 35 * time.Second

	// 复用空闲连接时，小于此阈值的请求体缓存单份以支持半关连接透明重拨；
	// 超过此阈值走纯流式转发以控制内存峰值。
	replayableBodyLimit = 8 << 20
)

var copyBufPool = sync.Pool{
	New: func() any {
		b := make([]byte, 32*1024)
		return &b
	},
}

func main() {
	listen := flag.String("listen", "127.0.0.1:0", "监听地址")
	proxy := flag.String("proxy", "", "上游 HTTP 代理，留空表示直连")
	flag.Parse()

	proxyRaw := strings.TrimSpace(*proxy)
	if proxyRaw == "" {
		proxyRaw = strings.TrimSpace(os.Getenv("CLADE_SIDECAR_PROXY"))
	}
	proxyURL, err := parseProxyURL(proxyRaw)
	if err != nil {
		log.Fatalf("代理地址无效：%v", err)
	}
	authToken := strings.TrimSpace(os.Getenv("CLADE_SIDECAR_TOKEN"))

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
		Handler:           newHandler(proxyURL, authToken),
		ReadHeaderTimeout: 10 * time.Second,
		IdleTimeout:       120 * time.Second,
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

type pooledConn struct {
	conn   net.Conn
	br     *bufio.Reader
	idleAt time.Time
}

type handler struct {
	proxy       *url.URL
	token       string
	readTimeout time.Duration

	poolMu sync.Mutex
	idle   map[string][]*pooledConn
}

func (h *handler) effectiveReadTimeout() time.Duration {
	if h.readTimeout > 0 {
		return h.readTimeout
	}
	return upstreamReadTimeout
}

// 仅在复用空闲连接且对端半关导致读响应头立即 EOF（非读超时）时允许重拨重试，
// 避免上游已开始处理非幂等 POST 请求但超时未回响应头时透明重发。
func isRetryableStaleConnErr(err error) bool {
	if err == nil {
		return false
	}
	var ne net.Error
	if errors.As(err, &ne) && ne.Timeout() {
		return false
	}
	return errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF)
}

func newHandler(proxy *url.URL, token string) *handler {
	return &handler{
		proxy: proxy,
		token: token,
		idle:  make(map[string][]*pooledConn),
	}
}

func (h *handler) getIdle(key string) *pooledConn {
	h.poolMu.Lock()
	defer h.poolMu.Unlock()
	if h.idle == nil {
		return nil
	}
	list := h.idle[key]
	now := time.Now()
	for len(list) > 0 {
		// LIFO：优先复用最近用过的热连接，淘汰已过期的冷连接。
		last := list[len(list)-1]
		list = list[:len(list)-1]
		if now.Sub(last.idleAt) <= idleConnTimeout {
			if len(list) == 0 {
				delete(h.idle, key)
			} else {
				h.idle[key] = list
			}
			return last
		}
		_ = last.conn.Close()
	}
	delete(h.idle, key)
	return nil
}

func (h *handler) putIdle(key string, pc *pooledConn) {
	if pc == nil || pc.conn == nil {
		return
	}
	if err := pc.conn.SetDeadline(time.Time{}); err != nil {
		_ = pc.conn.Close()
		return
	}
	pc.idleAt = time.Now()

	h.poolMu.Lock()
	if h.idle == nil {
		h.idle = make(map[string][]*pooledConn)
	}
	list := h.idle[key]
	// 顺手淘汰队首已过期的条目
	now := pc.idleAt
	kept := list[:0]
	for _, item := range list {
		if now.Sub(item.idleAt) <= idleConnTimeout {
			kept = append(kept, item)
		} else {
			_ = item.conn.Close()
		}
	}
	if len(kept) >= maxIdlePerHost {
		// 腾出最老的一条
		_ = kept[0].conn.Close()
		kept = kept[1:]
	}
	h.idle[key] = append(kept, pc)
	h.poolMu.Unlock()
}

func (h *handler) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if h.token != "" {
		got := r.Header.Get(tokenHeader)
		if subtle.ConstantTimeCompare([]byte(got), []byte(h.token)) != 1 {
			http.Error(w, "无效的 X-Clade-Token", http.StatusForbidden)
			return
		}
	}
	if r.Method != http.MethodPost && r.Method != http.MethodGet {
		http.Error(w, "仅支持 GET/POST 请求", http.StatusMethodNotAllowed)
		return
	}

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
	target.Scheme = strings.ToLower(target.Scheme)
	if (target.Scheme != "http" && target.Scheme != "https") || target.Hostname() == "" {
		http.Error(w, "X-Clade-Upstream 必须是有效的 http/https 地址", http.StatusBadRequest)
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

	// 若 Content-Length 未知或不超过可重放上限，读入单份内存（零二次拷贝）以支持空闲连接半关自动重拨；
	// 超大请求体且已知长度时直接流式转发，避免高内存占用。GET 请求无请求体，使用空切片标记可重放。
	var bufferedBody []byte
	var contentLength int64
	if r.Method == http.MethodGet {
		bufferedBody = []byte{}
		contentLength = 0
	} else if r.ContentLength < 0 || r.ContentLength <= replayableBodyLimit {
		bufferedBody, err = io.ReadAll(r.Body)
		if err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		contentLength = int64(len(bufferedBody))
	} else {
		contentLength = r.ContentLength
	}

	// 手写请求行与头，顺序严格对齐 Go net/http 与 agy 抓包：
	// POST: Host / User-Agent / Content-Length / [Authorization] / Content-Type / Accept-Encoding
	// GET:  Host / User-Agent / [Authorization] / Accept-Encoding
	var reqHead bytes.Buffer
	reqHead.Grow(256)
	fmt.Fprintf(&reqHead, "%s %s HTTP/1.1\r\n", r.Method, target.RequestURI())
	fmt.Fprintf(&reqHead, "Host: %s\r\n", target.Host)
	if ua := r.Header.Get("User-Agent"); ua != "" {
		fmt.Fprintf(&reqHead, "User-Agent: %s\r\n", ua)
	}
	if r.Method == http.MethodPost {
		fmt.Fprintf(&reqHead, "Content-Length: %d\r\n", contentLength)
	}
	if auth := r.Header.Get("Authorization"); auth != "" {
		fmt.Fprintf(&reqHead, "Authorization: %s\r\n", auth)
	}
	if r.Method == http.MethodPost {
		ct := strings.TrimSpace(r.Header.Get("Content-Type"))
		if ct == "" {
			ct = "application/json"
		}
		fmt.Fprintf(&reqHead, "Content-Type: %s\r\n", ct)
	}
	reqHead.WriteString("Accept-Encoding: gzip\r\n")
	reqHead.WriteString("\r\n")
	headBytes := reqHead.Bytes()

	poolKey := targetPoolKey(target)
	ctx := r.Context()

	var (
		pc   *pooledConn
		resp *http.Response
		stop func() bool
	)

	// 若命中空闲池连接，先尝试复用；一旦在写请求或读响应头阶段遇到过期半关连接（且允许重放），无缝重建连接重试一次。
	for attempt := 0; attempt < 2; attempt++ {
		fromPool := false
		if attempt == 0 && bufferedBody != nil {
			if idle := h.getIdle(poolKey); idle != nil {
				pc = idle
				fromPool = true
			}
		}
		if pc == nil {
			conn, derr := h.dial(ctx, target)
			if derr != nil {
				http.Error(w, derr.Error(), http.StatusBadGateway)
				return
			}
			pc = &pooledConn{conn: conn, br: bufio.NewReaderSize(conn, 32*1024)}
		}

		// 下游取消时立刻触发 deadline 中断阻塞中的读写，避免连接与 goroutine 悬挂。
		activeConn := pc.conn
		stop = context.AfterFunc(ctx, func() {
			_ = activeConn.SetDeadline(time.Now())
		})

		werr := writeUpstreamRequest(pc.conn, headBytes, bufferedBody, r.Body, contentLength)
		if werr != nil {
			stop()
			_ = pc.conn.Close()
			pc = nil
			if fromPool && ctx.Err() == nil {
				continue
			}
			http.Error(w, werr.Error(), http.StatusBadGateway)
			return
		}

		_ = pc.conn.SetReadDeadline(time.Now().Add(h.effectiveReadTimeout()))
		resp, err = http.ReadResponse(pc.br, &http.Request{Method: r.Method})
		if err != nil {
			stop()
			_ = pc.conn.Close()
			pc = nil
			if fromPool && ctx.Err() == nil && isRetryableStaleConnErr(err) {
				continue
			}
			http.Error(w, err.Error(), http.StatusBadGateway)
			return
		}
		break
	}

	reusable := false
	defer func() {
		if stop != nil {
			stop()
		}
		if resp != nil && resp.Body != nil {
			_ = resp.Body.Close()
		}
		if pc != nil {
			if reusable && ctx.Err() == nil && pc.br.Buffered() == 0 {
				h.putIdle(poolKey, pc)
			} else {
				_ = pc.conn.Close()
			}
		}
	}()

	copyResponseHeaders(w.Header(), resp.Header)
	w.WriteHeader(resp.StatusCode)
	flusher, _ := w.(http.Flusher)
	// 响应头写完立即 Flush，避免慢首包 SSE（如深度思考静默期）卡住下游读取状态码和头。
	if flusher != nil {
		flusher.Flush()
	}

	bufPtr := copyBufPool.Get().(*[]byte)
	buf := *bufPtr
	defer copyBufPool.Put(bufPtr)

	for {
		_ = pc.conn.SetReadDeadline(time.Now().Add(h.effectiveReadTimeout()))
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
				if ctx.Err() != nil {
					return
				}
				// 强制中止下游连接，避免 net/http 补发合法的 chunked 结束块让网关误判为正常 EOF。
				panic(http.ErrAbortHandler)
			}
			// 正常读到 EOF 且响应边界清晰、服务端未要求关闭时，允许归还 HTTP/1.1 Keep-Alive 池。
			if !resp.Close && (resp.ContentLength >= 0 || len(resp.TransferEncoding) > 0) {
				reusable = true
			}
			return
		}
	}
}

func writeUpstreamRequest(conn net.Conn, headBytes, bufferedBody []byte, streamBody io.Reader, contentLength int64) error {
	_ = conn.SetWriteDeadline(time.Now().Add(upstreamWriteTimeout))
	defer func() { _ = conn.SetWriteDeadline(time.Time{}) }()

	if bufferedBody != nil {
		// 小体积合并写出避免 Nagle/双包，大体积分两次写零拷贝。
		if len(bufferedBody) <= 4096 {
			combined := make([]byte, len(headBytes)+len(bufferedBody))
			copy(combined, headBytes)
			copy(combined[len(headBytes):], bufferedBody)
			return writeAll(conn, combined)
		}
		if err := writeAll(conn, headBytes); err != nil {
			return err
		}
		return writeAll(conn, bufferedBody)
	}

	if err := writeAll(conn, headBytes); err != nil {
		return err
	}
	bufPtr := copyBufPool.Get().(*[]byte)
	defer copyBufPool.Put(bufPtr)
	n, err := io.CopyBuffer(conn, io.LimitReader(streamBody, contentLength), *bufPtr)
	if err != nil {
		return err
	}
	if n != contentLength {
		return fmt.Errorf("请求体长度不足：写入 %d，声明 %d", n, contentLength)
	}
	return nil
}

func writeAll(w io.Writer, data []byte) error {
	for len(data) > 0 {
		n, err := w.Write(data)
		if err != nil {
			return err
		}
		data = data[n:]
	}
	return nil
}

func copyResponseHeaders(dst, src http.Header) {
	// 按 RFC 9110 §7.6.1 收集 Connection 头声明的动态 hop-by-hop 字段。
	var connDrop map[string]struct{}
	for _, val := range src.Values("Connection") {
		for _, tok := range strings.Split(val, ",") {
			if t := strings.TrimSpace(tok); t != "" {
				if connDrop == nil {
					connDrop = make(map[string]struct{})
				}
				connDrop[http.CanonicalHeaderKey(t)] = struct{}{}
			}
		}
	}

	for k, vs := range src {
		ck := http.CanonicalHeaderKey(k)
		switch ck {
		case "Connection", "Keep-Alive", "Proxy-Authenticate", "Proxy-Authorization",
			"Proxy-Connection", "Te", "Trailer", "Transfer-Encoding", "Upgrade":
			continue
		}
		if _, skip := connDrop[ck]; skip {
			continue
		}
		for _, v := range vs {
			dst.Add(k, v)
		}
	}
}

func targetPoolKey(target *url.URL) string {
	port := target.Port()
	if port == "" {
		if target.Scheme == "http" {
			port = "80"
		} else {
			port = "443"
		}
	}
	return target.Scheme + "://" + net.JoinHostPort(strings.ToLower(target.Hostname()), port)
}

func (h *handler) dial(ctx context.Context, target *url.URL) (net.Conn, error) {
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
		dialer := &net.Dialer{Timeout: dialTimeout, KeepAlive: 30 * time.Second}
		conn, err = dialer.DialContext(ctx, "tcp", host)
	} else {
		conn, err = h.dialViaProxy(ctx, host)
	}
	if err != nil {
		return nil, err
	}
	if tc, ok := conn.(*net.TCPConn); ok {
		_ = tc.SetNoDelay(true)
	}

	if target.Scheme != "https" {
		return conn, nil
	}
	tconn := tls.Client(conn, &tls.Config{
		ServerName: target.Hostname(),
		NextProtos: []string{"http/1.1"},
	})
	hctx, cancel := context.WithTimeout(ctx, dialTimeout)
	defer cancel()
	if err := tconn.HandshakeContext(hctx); err != nil {
		_ = conn.Close()
		return nil, err
	}
	return tconn, nil
}

func (h *handler) dialViaProxy(ctx context.Context, host string) (net.Conn, error) {
	proxyPort := h.proxy.Port()
	if proxyPort == "" {
		if strings.EqualFold(h.proxy.Scheme, "https") {
			proxyPort = "443"
		} else {
			proxyPort = "80"
		}
	}
	proxyAddr := net.JoinHostPort(h.proxy.Hostname(), proxyPort)
	dialer := &net.Dialer{Timeout: dialTimeout, KeepAlive: 30 * time.Second}
	conn, err := dialer.DialContext(ctx, "tcp", proxyAddr)
	if err != nil {
		return nil, err
	}
	if tc, ok := conn.(*net.TCPConn); ok {
		_ = tc.SetNoDelay(true)
	}

	stop := context.AfterFunc(ctx, func() {
		_ = conn.SetDeadline(time.Now())
	})
	defer stop()

	_ = conn.SetDeadline(time.Now().Add(dialTimeout))
	if strings.EqualFold(h.proxy.Scheme, "https") {
		tconn := tls.Client(conn, &tls.Config{ServerName: h.proxy.Hostname()})
		hctx, cancel := context.WithTimeout(ctx, dialTimeout)
		err := tconn.HandshakeContext(hctx)
		cancel()
		if err != nil {
			_ = conn.Close()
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
	if err := writeAll(conn, connectReq.Bytes()); err != nil {
		_ = conn.Close()
		return nil, err
	}
	br := bufio.NewReader(conn)
	resp, err := http.ReadResponse(br, &http.Request{Method: http.MethodConnect})
	if err != nil {
		_ = conn.Close()
		return nil, err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		_ = conn.Close()
		return nil, fmt.Errorf("代理 CONNECT 返回 %d", resp.StatusCode)
	}
	if err := conn.SetDeadline(time.Time{}); err != nil {
		_ = conn.Close()
		return nil, err
	}
	if errors.Is(ctx.Err(), context.Canceled) || errors.Is(ctx.Err(), context.DeadlineExceeded) {
		_ = conn.Close()
		return nil, ctx.Err()
	}
	// 绝大多数代理 CONNECT 后尚无上游预读字节，直接返回底层连接避免永久额外拷贝。
	if br.Buffered() == 0 {
		return conn, nil
	}
	return &bufferedConn{Conn: conn, r: br}, nil
}

// CONNECT 之后 bufio 可能已经读进了上游 TLS 数据，读完缓冲后自动切回直连 Read。
type bufferedConn struct {
	net.Conn
	r *bufio.Reader
}

func (c *bufferedConn) Read(p []byte) (int, error) {
	if c.r == nil {
		return c.Conn.Read(p)
	}
	n, err := c.r.Read(p)
	if c.r.Buffered() == 0 {
		c.r = nil
	}
	return n, err
}
