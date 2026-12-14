//go:build !packed_web

package web

import (
	"bytes"
	"embed"
	"io"
	"io/fs"
	"sync"
)

// 开发构建继续支持原始 dist 和仅有 .gitkeep 的占位目录。
//
//go:embed all:dist
var distFS embed.FS

var Dist = sync.OnceValues(func() (Bundle, error) {
	source, err := fs.Sub(distFS, "dist")
	if err != nil {
		return Bundle{}, err
	}
	files := make(map[string][]byte)
	index, err := Pack(source, func(name string, data []byte) error {
		files[name] = data
		return nil
	})
	return Bundle{Index: index, Open: func(name string) (io.ReadCloser, error) {
		return io.NopCloser(bytes.NewReader(files[name])), nil
	}}, err
})
