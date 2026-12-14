package main

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"
	"testing/fstest"

	"elysian/server/web"
)

func TestPackedRepresentations(t *testing.T) {
	src := fstest.MapFS{
		"index.html":        {Data: bytes.Repeat([]byte("a"), 1024)},
		"assets/small.js":   {Data: make([]byte, 1023)},
		"assets/font.woff2": {Data: make([]byte, 4096)},
	}
	dir := t.TempDir()
	if err := pack(src, dir); err != nil {
		t.Fatal(err)
	}
	data, err := os.ReadFile(filepath.Join(dir, "manifest.json"))
	if err != nil {
		t.Fatal(err)
	}
	var index map[string]web.Asset
	if err := json.Unmarshal(data, &index); err != nil {
		t.Fatal(err)
	}
	if len(index) != len(src) || index["index.html"].Encoding != "gzip" ||
		index["assets/small.js"].Encoding != "" || index["assets/font.woff2"].Encoding != "" {
		t.Fatalf("打包条目与压缩规则不一致：%+v", index)
	}
	for _, name := range []string{"manifest.json", "content/index.html", "content/assets/small.js"} {
		path := filepath.Join(dir, name)
		orig, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, orig[:len(orig)-1], 0644); err != nil {
			t.Fatal(err)
		}
		if verify(src, os.DirFS(dir)) == nil {
			t.Fatalf("未检测到 %s 已截断", name)
		}
		if err := os.WriteFile(path, orig, 0644); err != nil {
			t.Fatal(err)
		}
	}
	delete(src, "assets/small.js")
	if verify(src, os.DirFS(dir)) == nil {
		t.Fatal("未检测到多余条目")
	}
	delete(src, "index.html")
	if pack(src, t.TempDir()) == nil {
		t.Fatal("未拒绝缺少入口文件的构建")
	}
}
