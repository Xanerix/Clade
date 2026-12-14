package main

import (
	"bufio"
	"context"
	"encoding/base64"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func TestHandlerDropsAcceptAndForwards(t *testing.T) {
	var got *http.Request
	var gotBody string
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		got = r.Clone(context.Background())
		b, _ := io.ReadAll(r.Body)
		gotBody = string(b)
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("data: ok\n\n"))
	}))
	defer upstream.Close()

	h := &handler{}
	req := httptest.NewRequest(http.MethodPost, "/v1internal:streamGenerateContent?alt=sse", strings.NewReader(`{"a":1}`))
	req.Header.Set(upstreamHeader, upstream.URL)
	req.Header.Set("Authorization", "Bearer tok")
	req.Header.Set("User-Agent", "antigravity/cli/1.5.20")
	req.Header.Set("Accept", "*/*")
	req.Header.Set("X-Clade-Other", "nope")
	rr := httptest.NewRecorder()
	h.ServeHTTP(rr, req)

	if rr.Code != http.StatusOK {
		t.Fatalf("状态码 = %d", rr.Code)
	}
	if gotBody != `{"a":1}` {
		t.Fatalf("body = %q", gotBody)
	}
	if v := got.Header.Get("Accept"); v != "" {
		t.Fatalf("Accept 不应转发，实际 %q", v)
	}
	if v := got.Header.Get("X-Clade-Other"); v != "" {
		t.Fatalf("X-Clade-* 不应转发，实际 %q", v)
	}
	if v := got.Header.Get("Authorization"); v != "Bearer tok" {
		t.Fatalf("Authorization = %q", v)
	}
	if v := got.Header.Get("Accept-Encoding"); v != "gzip" {
		t.Fatalf("Accept-Encoding = %q", v)
	}
	if !strings.Contains(rr.Body.String(), "data: ok") {
		t.Fatalf("响应未透传：%q", rr.Body.String())
	}
}

func TestHeaderOrder(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	rawCh := make(chan string, 1)
	go func() {
		conn, err := ln.Accept()
		if err != nil {
			return
		}
		defer conn.Close()
		buf := make([]byte, 8192)
		n, _ := conn.Read(buf)
		rawCh <- string(buf[:n])
		_, _ = conn.Write([]byte("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"))
	}()

	h := &handler{}
	req := httptest.NewRequest(http.MethodPost, "/v1internal:test?alt=sse", strings.NewReader("{}"))
	req.Header.Set(upstreamHeader, "http://"+ln.Addr().String())
	req.Header.Set("Authorization", "Bearer t")
	req.Header.Set("User-Agent", "antigravity/cli/1.5.20")
	rr := httptest.NewRecorder()
	h.ServeHTTP(rr, req)

	raw := <-rawCh
	lines := strings.Split(raw, "\r\n")
	want := []string{
		"POST /v1internal:test?alt=sse HTTP/1.1",
		"Host: ",
		"User-Agent: antigravity/cli/1.5.20",
		"Content-Length: 2",
		"Authorization: Bearer t",
		"Content-Type: application/json",
		"Accept-Encoding: gzip",
	}
	for i, prefix := range want {
		got := ""
		if i < len(lines) {
			got = lines[i]
		}
		if !strings.HasPrefix(got, prefix) {
			t.Fatalf("第 %d 行 = %q，期望以 %q 开头；原始：\n%s", i, got, prefix, raw)
		}
	}
}

func TestHandlerRequiresUpstream(t *testing.T) {
	h := &handler{}
	req := httptest.NewRequest(http.MethodPost, "/x", strings.NewReader("{}"))
	rr := httptest.NewRecorder()
	h.ServeHTTP(rr, req)
	if rr.Code != http.StatusBadRequest {
		t.Fatalf("状态码 = %d", rr.Code)
	}
}

func TestHandlerPreservesUpstreamBasePath(t *testing.T) {
	var gotURI string
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotURI = r.RequestURI
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("ok"))
	}))
	defer upstream.Close()

	h := &handler{}
	for _, tc := range []struct {
		base string
		path string
		want string
	}{
		{upstream.URL + "/codeassist", "/v1internal:streamGenerateContent?alt=sse", "/codeassist/v1internal:streamGenerateContent?alt=sse"},
		{upstream.URL + "/codeassist/", "/v1internal:generateContent", "/codeassist/v1internal:generateContent"},
		{upstream.URL + "/a%2Fb", "/v1internal:test?x=1", "/a%2Fb/v1internal:test?x=1"},
	} {
		req := httptest.NewRequest(http.MethodPost, tc.path, strings.NewReader("{}"))
		req.Header.Set(upstreamHeader, tc.base)
		rr := httptest.NewRecorder()
		h.ServeHTTP(rr, req)
		if rr.Code != http.StatusOK {
			t.Fatalf("base=%s 状态码 = %d", tc.base, rr.Code)
		}
		if gotURI != tc.want {
			t.Fatalf("base=%s got RequestURI = %q, want %q", tc.base, gotURI, tc.want)
		}
	}
}

func TestHandlerAbortsDownstreamOnUpstreamMidStreamError(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	go func() {
		conn, err := ln.Accept()
		if err != nil {
			return
		}
		defer conn.Close()
		br := bufio.NewReader(conn)
		_, _ = http.ReadRequest(br)
		// 发一个不完整的 chunked 响应然后直接断开连接，模拟上游中途断流
		_, _ = conn.Write([]byte("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n9\r\ndata: hi\n\r\n"))
	}()

	sidecar := httptest.NewServer(&handler{})
	defer sidecar.Close()

	req, err := http.NewRequest(http.MethodPost, sidecar.URL+"/v1internal:streamGenerateContent?alt=sse", strings.NewReader("{}"))
	if err != nil {
		t.Fatal(err)
	}
	req.Header.Set(upstreamHeader, "http://"+ln.Addr().String())
	resp, err := sidecar.Client().Do(req)
	if err != nil {
		t.Fatalf("请求失败：%v", err)
	}
	defer resp.Body.Close()
	_, readErr := io.ReadAll(resp.Body)
	if readErr == nil {
		t.Fatalf("上游中途断流时，下游应收到读取错误而非正常 EOF")
	}
}

func TestParseProxyURLAndDialAuth(t *testing.T) {
	u, err := parseProxyURL("127.0.0.1:7890")
	if err != nil || u.Scheme != "http" || u.Host != "127.0.0.1:7890" {
		t.Fatalf("省略协议头解析失败：u=%v err=%v", u, err)
	}
	u, err = parseProxyURL("https://proxy.example.com")
	if err != nil || u.Scheme != "https" || u.Hostname() != "proxy.example.com" {
		t.Fatalf("省略默认端口解析失败：u=%v err=%v", u, err)
	}
	if _, err := parseProxyURL("socks5://127.0.0.1:1080"); err == nil {
		t.Fatalf("socks5 代理应报错")
	}
	if _, err := parseProxyURL("http://"); err == nil {
		t.Fatalf("空主机代理应报错")
	}

	// 启动假代理验证 CONNECT 附带 Proxy-Authorization: Basic
	proxyLn, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer proxyLn.Close()
	gotAuthCh := make(chan string, 1)
	go func() {
		c, err := proxyLn.Accept()
		if err != nil {
			return
		}
		defer c.Close()
		br := bufio.NewReader(c)
		req, err := http.ReadRequest(br)
		if err != nil {
			return
		}
		gotAuthCh <- req.Header.Get("Proxy-Authorization")
		_, _ = c.Write([]byte("HTTP/1.1 200 Connection Established\r\n\r\n"))
	}()

	proxyURL, err := parseProxyURL("http://alice:s3cr3t@" + proxyLn.Addr().String())
	if err != nil {
		t.Fatal(err)
	}
	h := &handler{proxy: proxyURL}
	conn, err := h.dialViaProxy(context.Background(), "example.com:443")
	if err != nil {
		t.Fatalf("dialViaProxy 失败：%v", err)
	}
	conn.Close()

	wantAuth := "Basic " + base64.StdEncoding.EncodeToString([]byte("alice:s3cr3t"))
	if got := <-gotAuthCh; got != wantAuth {
		t.Fatalf("Proxy-Authorization = %q, want %q", got, wantAuth)
	}
}

func TestKeepAlivePoolReusesConnectionAndRecoversStale(t *testing.T) {
	var accepted atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = io.ReadAll(r.Body)
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	upstream.Config.ConnState = func(_ net.Conn, s http.ConnState) {
		if s == http.StateNew {
			accepted.Add(1)
		}
	}
	defer upstream.Close()

	h := newHandler(nil, "")
	for i := 0; i < 3; i++ {
		req := httptest.NewRequest(http.MethodPost, "/v1internal:generateContent", strings.NewReader(`{"n":1}`))
		req.Header.Set(upstreamHeader, upstream.URL)
		rr := httptest.NewRecorder()
		h.ServeHTTP(rr, req)
		if rr.Code != http.StatusOK || rr.Body.String() != `{"ok":true}` {
			t.Fatalf("第 %d 次请求失败：code=%d body=%q", i, rr.Code, rr.Body.String())
		}
	}
	if got := accepted.Load(); got != 1 {
		t.Fatalf("期望复用同一条 HTTP/1.1 Keep-Alive 连接，实际建连 %d 次", got)
	}

	// 关闭服务端所有空闲连接模拟对端静默断开，验证下一次请求自动透明重拨不返 502。
	upstream.CloseClientConnections()
	time.Sleep(20 * time.Millisecond)

	req := httptest.NewRequest(http.MethodPost, "/v1internal:generateContent", strings.NewReader(`{"n":2}`))
	req.Header.Set(upstreamHeader, upstream.URL)
	rr := httptest.NewRecorder()
	h.ServeHTTP(rr, req)
	if rr.Code != http.StatusOK || rr.Body.String() != `{"ok":true}` {
		t.Fatalf("半关空闲连接后自动重拨失败：code=%d body=%q", rr.Code, rr.Body.String())
	}
}

func TestHeadersFlushedBeforeSlowFirstBodyChunk(t *testing.T) {
	releaseBody := make(chan struct{})
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = io.ReadAll(r.Body)
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		if f, ok := w.(http.Flusher); ok {
			f.Flush()
		}
		<-releaseBody
		_, _ = w.Write([]byte("data: late\n\n"))
	}))
	defer upstream.Close()

	sidecar := httptest.NewServer(newHandler(nil, ""))
	defer sidecar.Close()

	req, _ := http.NewRequest(http.MethodPost, sidecar.URL+"/v1internal:streamGenerateContent?alt=sse", strings.NewReader("{}"))
	req.Header.Set(upstreamHeader, upstream.URL)

	done := make(chan *http.Response, 1)
	go func() {
		resp, err := sidecar.Client().Do(req)
		if err == nil {
			done <- resp
		}
	}()

	select {
	case resp := <-done:
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("状态码 = %d", resp.StatusCode)
		}
		close(releaseBody)
		b, err := io.ReadAll(resp.Body)
		resp.Body.Close()
		if err != nil || !strings.Contains(string(b), "data: late") {
			t.Fatalf("读取流体失败：err=%v body=%q", err, string(b))
		}
	case <-time.After(1 * time.Second):
		close(releaseBody)
		t.Fatalf("上游已返回 200 头但未写 body 时，sidecar 应立即 Flush 响应头而不阻塞")
	}
}

func TestValidationTokenAndHopByHopHeaders(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Connection", "X-Custom-Hop, Keep-Alive")
		w.Header().Set("X-Custom-Hop", "secret")
		w.Header().Set("Keep-Alive", "timeout=5")
		w.Header().Set("X-Keep-Me", "yes")
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("ok"))
	}))
	defer upstream.Close()

	h := newHandler(nil, "tok-123")

	// 缺少 token -> 403
	req := httptest.NewRequest(http.MethodPost, "/x", strings.NewReader("{}"))
	req.Header.Set(upstreamHeader, upstream.URL)
	rr := httptest.NewRecorder()
	h.ServeHTTP(rr, req)
	if rr.Code != http.StatusForbidden {
		t.Fatalf("无 token 期望 403，实际 %d", rr.Code)
	}

	// PUT -> 405
	req = httptest.NewRequest(http.MethodPut, "/x", nil)
	req.Header.Set(tokenHeader, "tok-123")
	req.Header.Set(upstreamHeader, upstream.URL)
	rr = httptest.NewRecorder()
	h.ServeHTTP(rr, req)
	if rr.Code != http.StatusMethodNotAllowed {
		t.Fatalf("PUT 期望 405，实际 %d", rr.Code)
	}

	// 无协议头 -> 400
	req = httptest.NewRequest(http.MethodPost, "/x", strings.NewReader("{}"))
	req.Header.Set(tokenHeader, "tok-123")
	req.Header.Set(upstreamHeader, "daily-cloudcode-pa.googleapis.com")
	rr = httptest.NewRecorder()
	h.ServeHTTP(rr, req)
	if rr.Code != http.StatusBadRequest {
		t.Fatalf("无 scheme 期望 400，实际 %d", rr.Code)
	}

	// 正常请求验证 hop-by-hop 剥离
	req = httptest.NewRequest(http.MethodPost, "/x", strings.NewReader("{}"))
	req.Header.Set(tokenHeader, "tok-123")
	req.Header.Set(upstreamHeader, upstream.URL)
	rr = httptest.NewRecorder()
	h.ServeHTTP(rr, req)
	if rr.Code != http.StatusOK {
		t.Fatalf("正常请求失败：%d", rr.Code)
	}
	if rr.Header().Get("X-Custom-Hop") != "" || rr.Header().Get("Keep-Alive") != "" {
		t.Fatalf("hop-by-hop 头未过滤：%v", rr.Header())
	}
	if rr.Header().Get("X-Keep-Me") != "yes" {
		t.Fatalf("普通响应头丢失：%v", rr.Header())
	}
}

func TestOAuthFormPostAndGetHeaderOrder(t *testing.T) {
	captureOne := func(send func(base string)) string {
		ln, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			t.Fatal(err)
		}
		defer ln.Close()
		rawCh := make(chan string, 1)
		go func() {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			defer conn.Close()
			buf := make([]byte, 8192)
			n, _ := conn.Read(buf)
			rawCh <- string(buf[:n])
			_, _ = conn.Write([]byte("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"))
		}()
		send("http://" + ln.Addr().String())
		return <-rawCh
	}

	h := newHandler(nil, "")

	// 1. OAuth token POST form：保留 application/x-www-form-urlencoded，不写 Authorization，严格 Go net/http 头顺序
	rawPost := captureOne(func(base string) {
		body := "client_id=cid&grant_type=refresh_token&refresh_token=rt"
		req := httptest.NewRequest(http.MethodPost, "/token", strings.NewReader(body))
		req.Header.Set(upstreamHeader, base)
		req.Header.Set("User-Agent", "Go-http-client/1.1")
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		req.Header.Set("Accept", "*/*")
		rr := httptest.NewRecorder()
		h.ServeHTTP(rr, req)
		if rr.Code != http.StatusOK {
			t.Fatalf("POST form 状态码 = %d", rr.Code)
		}
	})
	headPost, bodyPost, _ := strings.Cut(rawPost, "\r\n\r\n")
	linesPost := strings.Split(headPost, "\r\n")
	wantPost := []string{
		"POST /token HTTP/1.1",
		"Host: ",
		"User-Agent: Go-http-client/1.1",
		"Content-Length: 55",
		"Content-Type: application/x-www-form-urlencoded",
		"Accept-Encoding: gzip",
	}
	if len(linesPost) != len(wantPost) {
		t.Fatalf("POST 头行数不匹配：got %d (%v)", len(linesPost), linesPost)
	}
	for i, prefix := range wantPost {
		if !strings.HasPrefix(linesPost[i], prefix) {
			t.Fatalf("POST 第 %d 行 = %q，期望前缀 %q", i, linesPost[i], prefix)
		}
	}
	if bodyPost != "client_id=cid&grant_type=refresh_token&refresh_token=rt" {
		t.Fatalf("POST body = %q", bodyPost)
	}

	// 2. OAuth userinfo GET：无 Content-Length/Content-Type/Accept，有 Authorization
	rawGet := captureOne(func(base string) {
		req := httptest.NewRequest(http.MethodGet, "/oauth2/v2/userinfo", nil)
		req.Header.Set(upstreamHeader, base)
		req.Header.Set("User-Agent", "Go-http-client/1.1")
		req.Header.Set("Authorization", "Bearer tok")
		req.Header.Set("Accept", "*/*")
		rr := httptest.NewRecorder()
		h.ServeHTTP(rr, req)
		if rr.Code != http.StatusOK {
			t.Fatalf("GET 状态码 = %d", rr.Code)
		}
	})
	headGet, bodyGet, _ := strings.Cut(rawGet, "\r\n\r\n")
	linesGet := strings.Split(headGet, "\r\n")
	wantGet := []string{
		"GET /oauth2/v2/userinfo HTTP/1.1",
		"Host: ",
		"User-Agent: Go-http-client/1.1",
		"Authorization: Bearer tok",
		"Accept-Encoding: gzip",
	}
	if len(linesGet) != len(wantGet) {
		t.Fatalf("GET 头行数不匹配：got %d (%v)", len(linesGet), linesGet)
	}
	for i, prefix := range wantGet {
		if !strings.HasPrefix(linesGet[i], prefix) {
			t.Fatalf("GET 第 %d 行 = %q，期望前缀 %q", i, linesGet[i], prefix)
		}
	}
	if bodyGet != "" {
		t.Fatalf("GET 不应有 body：%q", bodyGet)
	}
}

