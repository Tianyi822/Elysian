package main

import (
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"debug/elf"
	"encoding/binary"
	"fmt"
	"io"
	"os"
	"runtime"
	"strings"
	"testing"
)

func fixtureImage(t *testing.T, machine elf.Machine) (helperImage, []byte) {
	t.Helper()
	data := make([]byte, 4096)
	copy(data, "\x7fELF\x02\x01")
	binary.LittleEndian.PutUint16(data[16:], uint16(elf.ET_EXEC))
	binary.LittleEndian.PutUint16(data[18:], uint16(machine))
	var buf bytes.Buffer
	zw := gzip.NewWriter(&buf)
	if _, err := zw.Write(data); err != nil {
		t.Fatal(err)
	}
	if err := zw.Close(); err != nil {
		t.Fatal(err)
	}
	return helperImage{size: int64(len(data)), digest: fmt.Sprintf("%x", sha256.Sum256(data)), compressed: buf.String()}, data
}

func TestVerifiedHelperImage(t *testing.T) {
	machine, other := elf.EM_X86_64, elf.EM_AARCH64
	if runtime.GOARCH == "arm64" {
		machine, other = other, machine
	}
	img, data := fixtureImage(t, machine)
	dir := t.TempDir()
	f, err := img.open(dir)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	if got, err := io.ReadAll(f); err != nil || !bytes.Equal(got, data) {
		t.Fatal("交接内容不匹配", err)
	}
	wrong, _ := fixtureImage(t, other)
	for name, mutate := range map[string]func(*helperImage){
		"wrong-arch":   func(i *helperImage) { *i = wrong },
		"bad-hash":     func(i *helperImage) { i.digest = strings.Repeat("0", 64) },
		"truncated":    func(i *helperImage) { i.compressed = i.compressed[:len(i.compressed)-1] },
		"extra-member": func(i *helperImage) { i.compressed += i.compressed },
		"smaller":      func(i *helperImage) { i.size-- },
		"larger":       func(i *helperImage) { i.size++ },
		"missing":      func(i *helperImage) { *i = helperImage{} },
	} {
		t.Run(name, func(t *testing.T) {
			invalid := img
			mutate(&invalid)
			if f, err := invalid.open(dir); err == nil {
				f.Close()
				t.Fatal("接受了错误的守护程序")
			}
		})
	}
	if entries, err := os.ReadDir(dir); err != nil || len(entries) > 0 {
		t.Fatal("遗留临时文件", entries, err)
	}
}
