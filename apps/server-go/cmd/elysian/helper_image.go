package main

import (
	"compress/gzip"
	"crypto/sha256"
	"debug/elf"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"io"
	"os"
	"runtime"
	"strings"
)

type helperImage struct {
	compressed string
	size       int64
	digest     string
}

// 校验对象是解压后的 ELF。最多输出声明长度，摘要与 gzip 尾部都验证后才允许交接。
func (img helperImage) extract(dst io.Writer) error {
	if img.size < 64 {
		return errors.New("Docker 防火墙程序清单无效")
	}
	reader := strings.NewReader(img.compressed)
	r, err := gzip.NewReader(reader)
	if err != nil {
		return err
	}
	defer r.Close()
	r.Multistream(false)
	var header [64]byte
	if _, err := io.ReadFull(r, header[:]); err != nil {
		return err
	}
	machine := elf.Machine(binary.LittleEndian.Uint16(header[18:]))
	if string(header[:6]) != "\x7fELF\x02\x01" || elf.Type(binary.LittleEndian.Uint16(header[16:])) != elf.ET_EXEC ||
		!(runtime.GOARCH == "arm64" && machine == elf.EM_AARCH64 || runtime.GOARCH == "amd64" && machine == elf.EM_X86_64) {
		return errors.New("Docker 防火墙程序架构不匹配")
	}
	hash := sha256.New()
	target := io.MultiWriter(dst, hash)
	if _, err := target.Write(header[:]); err != nil {
		return err
	}
	if _, err := io.CopyN(target, r, img.size-int64(len(header))); err != nil {
		return err
	}
	var end [1]byte
	if n, err := io.ReadFull(r, end[:]); n != 0 || err != io.EOF || reader.Len() != 0 || hex.EncodeToString(hash.Sum(nil)) != img.digest {
		return errors.New("Docker 防火墙程序大小或摘要校验失败")
	}
	return nil
}

// 使用匿名临时文件复用既有的文件比较、持久备份和原子替换流程。
func (img helperImage) open(dir string) (*os.File, error) {
	f, err := os.CreateTemp(dir, ".docker-firewall-image-")
	if err != nil {
		return nil, err
	}
	if err = os.Remove(f.Name()); err == nil {
		err = img.extract(f)
	}
	if err == nil {
		_, err = f.Seek(0, io.SeekStart)
	}
	if err != nil {
		_ = f.Close()
		return nil, err
	}
	return f, nil
}
