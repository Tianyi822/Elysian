//go:build packed_web

package web

import (
	"embed"
	"encoding/json"
	"io"
)

//go:embed all:build/content
var content embed.FS

//go:embed build/manifest.json
var manifest []byte

func Dist() (Bundle, error) {
	var index map[string]Asset
	if err := json.Unmarshal(manifest, &index); err != nil {
		return Bundle{}, err
	}
	return Bundle{Index: index, Open: func(name string) (io.ReadCloser, error) {
		return content.Open("build/content/" + name)
	}}, nil
}
