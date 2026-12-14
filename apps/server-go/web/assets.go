// Package web 描述面板静态资源。清单以浏览器请求的相对路径为键。
package web

import (
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"io/fs"
	"path"
)

type Asset struct {
	Size       int
	StoredSize int
	Encoding   string
	SHA256     string
}

type Bundle struct {
	Index map[string]Asset
	Open  func(string) (io.ReadCloser, error)
}

func Compressible(name string, size int) bool {
	if size < 1024 {
		return false
	}
	switch path.Ext(name) {
	case ".js", ".mjs", ".css", ".html", ".svg", ".txt", ".json", ".map", ".webmanifest":
		return true
	}
	return false
}

// Pack 在构建主机和开发模式下使用。正式服务只读取预生成的清单和文件。
func Pack(source fs.FS, write func(string, []byte) error) (map[string]Asset, error) {
	index := make(map[string]Asset)
	err := fs.WalkDir(source, ".", func(name string, entry fs.DirEntry, err error) error {
		if err != nil || entry.IsDir() {
			return err
		}
		if !entry.Type().IsRegular() {
			return fmt.Errorf("静态资源必须是普通文件：%s", name)
		}
		raw, err := fs.ReadFile(source, name)
		if err != nil {
			return err
		}
		sum := sha256.Sum256(raw)
		a := Asset{Size: len(raw), SHA256: hex.EncodeToString(sum[:])}
		data := raw
		if Compressible(name, len(raw)) {
			var buf bytes.Buffer
			zw, err := gzip.NewWriterLevel(&buf, gzip.BestCompression)
			if err != nil {
				return err
			}
			if _, err = zw.Write(raw); err != nil {
				return err
			}
			if err = zw.Close(); err != nil {
				return err
			}
			data, a.Encoding = buf.Bytes(), "gzip"
		}
		a.StoredSize = len(data)
		index[name] = a
		return write(name, data)
	})
	return index, err
}
