// Command pack-web 将前端产物单份打包并回读核验，供正式构建内嵌。
package main

import (
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"io/fs"
	"log"
	"os"
	"path/filepath"

	"elysian/server/web"
)

func main() {
	if len(os.Args) != 3 {
		log.Fatal("用法：pack-web <前端 dist> <输出目录>")
	}
	if err := pack(os.DirFS(os.Args[1]), os.Args[2]); err != nil {
		log.Fatal(err)
	}
}

func pack(source fs.FS, out string) error {
	index, err := web.Pack(source, func(name string, data []byte) error {
		dst := filepath.Join(out, "content", name)
		if err := os.MkdirAll(filepath.Dir(dst), 0755); err != nil {
			return err
		}
		return os.WriteFile(dst, data, 0644)
	})
	if err != nil {
		return err
	}
	data, err := json.Marshal(index)
	if err != nil {
		return err
	}
	if err := os.WriteFile(filepath.Join(out, "manifest.json"), data, 0644); err != nil {
		return err
	}
	return verify(source, os.DirFS(out))
}

func verify(source, bundle fs.FS) error {
	data, err := fs.ReadFile(bundle, "manifest.json")
	if err != nil {
		return err
	}
	var index map[string]web.Asset
	if err := json.Unmarshal(data, &index); err != nil {
		return err
	}
	if _, ok := index["index.html"]; !ok {
		return fmt.Errorf("静态资源缺少 index.html")
	}
	err = fs.WalkDir(source, ".", func(name string, entry fs.DirEntry, err error) error {
		if err != nil || entry.IsDir() {
			return err
		}
		raw, err := fs.ReadFile(source, name)
		if err != nil {
			return err
		}
		body, err := fs.ReadFile(bundle, "content/"+name)
		if err != nil {
			return err
		}
		sum := sha256.Sum256(raw)
		want := web.Asset{Size: len(raw), StoredSize: len(body), SHA256: hex.EncodeToString(sum[:])}
		if web.Compressible(name, len(raw)) {
			want.Encoding = "gzip"
			zr, err := gzip.NewReader(bytes.NewReader(body))
			if err != nil {
				return err
			}
			body, err = io.ReadAll(zr)
			if err != nil {
				return err
			}
			if err := zr.Close(); err != nil {
				return err
			}
		}
		if index[name] != want || !bytes.Equal(raw, body) {
			return fmt.Errorf("静态资源核验失败：%s", name)
		}
		delete(index, name)
		return nil
	})
	if err != nil {
		return err
	}
	if len(index) != 0 {
		return fmt.Errorf("清单存在多余资源")
	}
	return nil
}
