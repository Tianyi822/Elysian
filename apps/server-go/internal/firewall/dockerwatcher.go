package firewall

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

// stageDockerHelper retains the last working file across an interrupted handoff.
// The lifecycle lock covers both files and the watcher verification.
func stageDockerHelper(dir string, source *os.File, uid uint32) (pending bool, err error) {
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
	same, err := sameDockerHelper(current, source)
	if err != nil || same {
		return pending, err
	}
	if !pending {
		if err := writeDockerFirewallHelper(backup, current); err != nil {
			// A failed directory sync can follow a successful rename. The
			// installed helper has not been replaced in that case.
			return false, err
		}
	}
	return true, writeDockerFirewallHelper(path, source)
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
	sum := func(file *os.File) ([sha256.Size]byte, error) {
		hash := sha256.New()
		var digest [sha256.Size]byte
		if _, err := io.Copy(hash, file); err != nil {
			return digest, err
		}
		copy(digest[:], hash.Sum(nil))
		_, err := file.Seek(0, io.SeekStart)
		return digest, err
	}
	first, err := sum(left)
	if err != nil {
		return false, err
	}
	second, err := sum(right)
	return first == second, err
}

func restoreDockerHelper(dir string, uid uint32) error {
	backup := filepath.Join(dir, dockerHelperBackup)
	saved, err := trustedDockerHelper(backup, uid)
	if err != nil {
		return err
	}
	defer saved.Close()
	// Keep the durable backup until the restored watcher is verified.
	return writeDockerFirewallHelper(filepath.Join(dir, dockerHelperName), saved)
}

func finishDockerHelper(dir string) error {
	if err := atomicfile.SyncDirectory(dir); err != nil {
		return err
	}
	// If cleanup is interrupted and the backup reappears, the next startup
	// verifies the currently selected watcher before retiring it again.
	return os.Remove(filepath.Join(dir, dockerHelperBackup))
}

func (d *dockerFirewall) verifyDockerWatcher(ctx context.Context, helper string) error {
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

func (d *dockerFirewall) ensureDockerWatcher(ctx context.Context, helper string) error {
	if err := d.verifyDockerWatcher(ctx, helper); err == nil {
		return nil
	}
	if _, err := d.systemctl(ctx, "restart", dockerWatchService); err != nil {
		return err
	}
	return d.verifyDockerWatcher(ctx, helper)
}
