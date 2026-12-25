package app

import (
	"compress/gzip"
	"io"
	"mime"
	"net/http"
	"path"
	"strconv"
	"strings"

	"elysian/server/web"
)

// 元数据请求不打开正文。先准备好读取器再提交响应头，避免污染 SPA 回落。
func serveStatic(dist web.Bundle, w http.ResponseWriter, r *http.Request, name string) bool {
	a, ok := dist.Index[name]
	if !ok {
		return false
	}
	useGz := a.Encoding == "gzip" && acceptsGzip(r)
	size := a.Size
	tag := a.SHA256[:16]
	if useGz {
		tag += "-g"
		size = a.StoredSize
	}
	etag := `"` + tag + `"`
	notModified := etagMatch(r.Header.Get("If-None-Match"), etag)
	var body io.Reader
	if !notModified && r.Method != http.MethodHead {
		file, err := dist.Open(name)
		if err != nil {
			return false
		}
		defer file.Close()
		body = file
		if a.Encoding == "gzip" && !useGz {
			zr, err := gzip.NewReader(file)
			if err != nil {
				return false
			}
			defer zr.Close()
			body = zr
		}
	}
	// Vary 对身份编码与 304 也设，避免中间缓存把 gzip 体发给不支持的客户端。
	h := w.Header()
	h.Set("Vary", "Accept-Encoding")
	h.Set("Cache-Control", staticCacheControl(name))
	h.Set("ETag", etag)
	if ctype := mime.TypeByExtension(path.Ext(name)); ctype != "" {
		h.Set("Content-Type", ctype)
	}
	// 304 不写体，也不写 Content-Length 与 Content-Encoding。
	if notModified {
		w.WriteHeader(http.StatusNotModified)
		return true
	}
	h.Set("Content-Length", strconv.Itoa(size))
	if useGz {
		h.Set("Content-Encoding", "gzip")
	}
	w.WriteHeader(http.StatusOK)
	if body != nil {
		_, _ = io.Copy(w, body)
	}
	return true
}

// acceptsGzip 解析 Accept-Encoding，尊重 q=0 与通配；未声明 gzip 即不压缩。
func acceptsGzip(r *http.Request) bool {
	wildcard := false
	for _, part := range strings.Split(r.Header.Get("Accept-Encoding"), ",") {
		fields := strings.Split(strings.TrimSpace(part), ";")
		token := strings.TrimSpace(fields[0])
		if !strings.EqualFold(token, "gzip") && token != "*" {
			continue
		}
		q := 1.0
		for _, param := range fields[1:] {
			param = strings.TrimSpace(param)
			if strings.HasPrefix(param, "q=") {
				if v, err := strconv.ParseFloat(strings.TrimPrefix(param, "q="), 64); err == nil {
					q = v
				}
			}
		}
		if token != "*" {
			return q > 0
		}
		wildcard = q > 0
	}
	return wildcard
}

// staticCacheControl：带 hash 的 assets 长缓存 immutable；index.html 与 SPA 回落
// 必须 no-cache（维护监控靠新 index.html 引新 hash 感知升级）；其余根文件短缓存。
func staticCacheControl(name string) string {
	if strings.HasPrefix(name, "assets/") {
		return "public, max-age=31536000, immutable"
	}
	if name == "index.html" || name == "theme-init.js" {
		return "no-cache"
	}
	return "public, max-age=3600"
}

func etagMatch(header, etag string) bool {
	for _, part := range strings.Split(header, ",") {
		part = strings.TrimSpace(part)
		if part == "*" || part == etag || strings.TrimPrefix(part, "W/") == etag {
			return true
		}
	}
	return false
}
