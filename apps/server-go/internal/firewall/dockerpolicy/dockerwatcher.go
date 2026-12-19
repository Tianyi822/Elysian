package dockerpolicy

import (
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"io"
	"math"
	"os"
	"path/filepath"
	"strconv"
	"strings"

	"elysian/server/internal/atomicfile"
)

const (
	dockerHelperName   = "elysian"
	dockerHelperBackup = ".elysian-previous"
)

func trustedDockerHelper(path string, uid uint32) (*os.File, error) {
	return atomicfile.OpenTrusted(path, atomicfile.TrustOptions{
		OwnerUID: &uid, RejectPerm: 0o077, MaxBytes: math.MaxInt64, SingleLink: true,
	})
}

// HelperImage 携带发布清单，而无需打开内嵌 ELF。
// 开发构建只提供 Open，并移交正在运行的可执行文件。
type HelperImage struct {
	Size   int64
	SHA256 string
	Open   func(dir string) (*os.File, error)
}

// stageDockerHelper 在交接中断时保留上一份可用文件。
// 生命周期锁同时覆盖这两个文件与 watcher 校验。
func stageDockerHelper(dir string, image HelperImage, uid uint32) (pending bool, err error) {
	backup := filepath.Join(dir, dockerHelperBackup)
	saved, err := trustedDockerHelper(backup, uid)
	switch {
	case err == nil:
		_ = saved.Close()
		pending = true
	case !errors.Is(err, os.ErrNotExist):
		return false, err
	}

	path := filepath.Join(dir, dockerHelperName)
	current, err := trustedDockerHelper(path, uid)
	if err != nil {
		return false, err
	}
	defer current.Close()
	if image.SHA256 != "" {
		same, err := matchesDockerHelper(current, image.Size, image.SHA256)
		if err != nil || same {
			return pending, err
		}
	}
	source, err := image.Open(filepath.Dir(dir))
	if err != nil {
		return pending, fmt.Errorf("加载 Docker 防火墙程序：%w", err)
	}
	defer source.Close()
	if image.SHA256 == "" {
		same, err := sameDockerHelper(current, source)
		if err != nil || same {
			return pending, err
		}
	}
	if !pending {
		if err := writeDockerFirewallHelper(backup, current); err != nil {
			// 目录同步失败可能发生在 rename 成功之后。此时
			// 已安装的 helper 尚未被替换。
			return false, err
		}
	}
	return true, writeDockerFirewallHelper(path, source)
}

func dockerHelperDigest(file *os.File) (string, error) {
	hash := sha256.New()
	if _, err := io.Copy(hash, file); err != nil {
		return "", err
	}
	_, err := file.Seek(0, io.SeekStart)
	return fmt.Sprintf("%x", hash.Sum(nil)), err
}

func matchesDockerHelper(current *os.File, size int64, digest string) (bool, error) {
	info, err := current.Stat()
	if err != nil || info.Size() != size {
		return false, err
	}
	sum, err := dockerHelperDigest(current)
	return sum == digest, err
}

func sameDockerHelper(left, right *os.File) (bool, error) {
	l, err := left.Stat()
	if err != nil {
		return false, err
	}
	r, err := right.Stat()
	if err != nil {
		return false, err
	}
	if os.SameFile(l, r) {
		return true, nil
	}
	if l.Size() != r.Size() {
		return false, nil
	}
	first, err := dockerHelperDigest(left)
	if err != nil {
		return false, err
	}
	second, err := dockerHelperDigest(right)
	return first == second, err
}

func restoreDockerHelper(dir string, uid uint32) error {
	backup := filepath.Join(dir, dockerHelperBackup)
	saved, err := trustedDockerHelper(backup, uid)
	if err != nil {
		return err
	}
	defer saved.Close()
	// 保留持久备份，直到恢复后的 watcher 验证通过。
	return writeDockerFirewallHelper(filepath.Join(dir, dockerHelperName), saved)
}

func finishDockerHelper(dir string) error {
	if err := atomicfile.SyncDirectory(dir); err != nil {
		return err
	}
	// 如果清理被中断且备份再次出现，下次启动会先校验
	// 当前选中的 watcher，再将其退役。
	return os.Remove(filepath.Join(dir, dockerHelperBackup))
}

func (d *Firewall) verifyDockerWatcher(ctx context.Context, helper string) error {
	if _, err := d.systemctl(ctx, "is-active", "--quiet", dockerWatchService); err != nil {
		return err
	}
	value, err := d.systemctl(ctx, "show", "--property=MainPID", "--value", dockerWatchService)
	if err != nil {
		return err
	}
	pid, err := strconv.ParseUint(strings.TrimSpace(value), 10, 32)
	if err != nil || pid == 0 {
		return errors.New("Docker 防火墙同步进程未启动")
	}
	running, err := os.Stat(fmt.Sprintf("/proc/%d/exe", pid))
	if err != nil {
		return err
	}
	file, err := trustedDockerHelper(helper, 0)
	if err != nil {
		return err
	}
	defer file.Close()
	expected, err := file.Stat()
	if err != nil {
		return err
	}
	if !os.SameFile(running, expected) {
		return errors.New("Docker 防火墙同步进程仍在运行旧构建")
	}
	return nil
}

func (d *Firewall) ensureDockerWatcher(ctx context.Context, helper string) error {
	if err := d.verifyDockerWatcher(ctx, helper); err == nil {
		return nil
	}
	if _, err := d.systemctl(ctx, "restart", dockerWatchService); err != nil {
		return err
	}
	return d.verifyDockerWatcher(ctx, helper)
}
