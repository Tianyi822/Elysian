//go:build embedded_firewall

package main

import (
	_ "embed"
	"io"
	"os"
	"strconv"
)

//go:embed build/docker-firewall.gz
var helperCompressed string

// 由发布构建按目标架构提供，缺失或不匹配时禁止回退完整面板。
var helperSHA256, helperBytes string

func embeddedDockerHelper() helperImage {
	size, _ := strconv.ParseInt(helperBytes, 10, 64)
	return helperImage{compressed: helperCompressed, size: size, digest: helperSHA256}
}

func verifyDockerHelper() error { return embeddedDockerHelper().extract(io.Discard) }

func openDockerHelper(dir string) (*os.File, error) {
	return embeddedDockerHelper().open(dir)
}
