package app

import (
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"encoding/hex"
	"io"
	"io/fs"
	"mime"
	"net/http"
	"path"
	"strconv"
	"strings"
	"sync"
)

// 静态资源伺服的压缩与缓存层。只服务嵌入的前端产物（spaHandler 调用），挂在 /api
// 之外，因此 SSE、文件下载与终端字节流不经过这里、不会被压缩或缓冲。
// embed 资源在进程生命周期内不变，故每份资源只读一遍生成 ETag 与 gzip。缓存里只留
// gzip 与元数据：原文体积最大（当前产物约 2.95 MiB），不留副本，身份编码每次从
// embed 流式重读。

const staticGzipMinBytes = 1024

var staticGzipExts = map[string]bool{
	".js": true, ".mjs": true, ".css": true, ".html": true, ".svg": true,
	".txt": true, ".json": true, ".map": true, ".webmanifest": true,
}

type staticAsset struct {
	size   int    // 原文字节数，身份表示的 Content-Length
	gz     []byte // nil 表示低于阈值或类型不在压缩名单
	etag   string
	etagGz string
	ctype  string
}

type staticStore struct {
	fsys  fs.FS
	mu    sync.Mutex
	items map[string]*staticAsset
}

func newStaticStore(dist fs.FS) *staticStore {
	return &staticStore{fsys: dist, items: map[string]*staticAsset{}}
}

// open 打开一份内嵌资源；目录与非普通文件按不存在处理，交给调用方回落。
func (s *staticStore) open(name string) (fs.File, fs.FileInfo, error) {
	file, err := s.fsys.Open(path.Join("dist", name))
	if err != nil {
		return nil, nil, err
	}
	info, err := file.Stat()
	if err != nil || !info.Mode().IsRegular() {
		_ = file.Close()
		return nil, nil, fs.ErrNotExist
	}
	return file, info, nil
}

// load 顺序读一遍资源，同时计算原文哈希并按需生成 gzip，元数据与 gzip 按相对名
// 缓存；未命中返回 fs 的错误供回落判定。读取或压缩失败不发布缓存项，下次请求重试。
func (s *staticStore) load(name string) (*staticAsset, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if a, ok := s.items[name]; ok {
		return a, nil
	}
	file, info, err := s.open(name)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	a := &staticAsset{ctype: mime.TypeByExtension(path.Ext(name))}
	hash := sha256.New()
	var compressed bytes.Buffer
	var writer *gzip.Writer
	var sink io.Writer = hash
	if staticGzipExts[path.Ext(name)] && info.Size() >= staticGzipMinBytes {
		if writer, err = gzip.NewWriterLevel(&compressed, gzip.BestCompression); err != nil {
			return nil, err
		}
		sink = io.MultiWriter(hash, writer)
	}
	size, err := io.Copy(sink, file)
	if writer != nil {
		if closeErr := writer.Close(); err == nil {
			err = closeErr
		}
	}
	if err != nil {
		return nil, err
	}
	a.size = int(size)
	sum := hash.Sum(nil)
	a.etag = `"` + hex.EncodeToString(sum[:8]) + `"`
	if writer != nil {
		a.gz = compressed.Bytes()
		a.etagGz = `"` + hex.EncodeToString(sum[:8]) + `-g"`
	}
	s.items[name] = a
	return a, nil
}

// serve 输出一份已缓存的资源。编码选择与 ETag 判定只在局部变量里完成：需要原文
// 正文时先重开文件，成功后才碰响应头；重开失败返回 false 交给调用方回落，旧资源的
// ETag、类型与缓存策略不会残留到入口文件或 404 上。HEAD 与 304 只用元数据，gzip
// 正文用缓存字节；发送正文时不持缓存锁。
func (s *staticStore) serve(w http.ResponseWriter, r *http.Request, name string, a *staticAsset, cache string) bool {
	useGz := a.gz != nil && acceptsGzip(r)
	etag := a.etag
	if useGz {
		etag = a.etagGz
	}
	notModified := false
	if match := r.Header.Get("If-None-Match"); match != "" && etagMatch(match, etag) {
		notModified = true
	}
	size := a.size
	var body io.Reader
	switch {
	case useGz:
		body, size = bytes.NewReader(a.gz), len(a.gz)
	case notModified || r.Method == http.MethodHead:
	default:
		file, _, err := s.open(name)
		if err != nil {
			return false
		}
		defer file.Close()
		body = file
	}
	// Vary 对身份编码与 304 也设，避免中间缓存把 gzip 体发给不支持的客户端。
	h := w.Header()
	h.Set("Vary", "Accept-Encoding")
	h.Set("Cache-Control", cache)
	h.Set("ETag", etag)
	if a.ctype != "" {
		h.Set("Content-Type", a.ctype)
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
	if body != nil && r.Method != http.MethodHead {
		_, _ = io.Copy(w, body)
	}
	return true
}

// acceptsGzip 解析 Accept-Encoding，尊重 q=0 与通配；未声明 gzip 即不压缩。
func acceptsGzip(r *http.Request) bool {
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
		return q > 0
	}
	return false
}

// staticCacheControl：带 hash 的 assets 长缓存 immutable；index.html 与 SPA 回落
// 必须 no-cache（维护监控靠新 index.html 引新 hash 感知升级）；其余根文件短缓存。
func staticCacheControl(name string) string {
	if strings.HasPrefix(name, "assets/") {
		return "public, max-age=31536000, immutable"
	}
	if name == "index.html" {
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
