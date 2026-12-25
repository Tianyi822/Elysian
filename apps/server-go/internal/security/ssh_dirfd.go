package security

import (
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"

	"golang.org/x/sys/unix"
)

const maxAuthorizedKeysReadBytes = 4 << 20

func symlinkRefuseError(label, path string) error {
	return sharedInvalidRequest(fmt.Sprintf(
		"安全检查未通过：%s（%s）是符号链接，已拒绝操作。面板不跟随符号链接处理系统文件，请人工检查该路径是否被篡改",
		label, path,
	))
}

func nonRegularRefuseError(label, path string) error {
	return sharedInvalidRequest(fmt.Sprintf(
		"安全检查未通过：%s（%s）不是普通文件，已拒绝操作",
		label, path,
	))
}

func openHomeDirFD(home string) (int, error) {
	if home == "" || !filepath.IsAbs(home) {
		return -1, sharedInvalidRequest(fmt.Sprintf("安全检查未通过：账号主目录路径无效（%q）", home))
	}
	cleaned := filepath.Clean(home)
	info, lstatErr := os.Lstat(cleaned)
	if lstatErr != nil {
		if os.IsNotExist(lstatErr) {
			return -1, os.ErrNotExist
		}
		return -1, lstatErr
	}
	if info.Mode()&os.ModeSymlink != 0 {
		return -1, symlinkRefuseError("账号主目录", cleaned)
	}
	if !info.IsDir() {
		return -1, sharedInvalidRequest(fmt.Sprintf("安全检查未通过：账号主目录（%s）不是目录，已拒绝操作", cleaned))
	}

	fd, err := unix.Open(cleaned, unix.O_RDONLY|unix.O_DIRECTORY|unix.O_NOFOLLOW|unix.O_CLOEXEC, 0)
	if err != nil {
		if errors.Is(err, unix.ELOOP) {
			return -1, symlinkRefuseError("账号主目录", cleaned)
		}
		if errors.Is(err, unix.ENOTDIR) {
			if st, stErr := os.Lstat(cleaned); stErr == nil && st.Mode()&os.ModeSymlink != 0 {
				return -1, symlinkRefuseError("账号主目录", cleaned)
			}
		}
		if errors.Is(err, unix.ENOENT) {
			return -1, os.ErrNotExist
		}
		return -1, err
	}
	return fd, nil
}

// openSSHDirFD 在已锚定的主目录 FD 内打开（按需创建）.ssh 目录 FD，杜绝中间路径
// 符号链接穿越与 TOCTOU。create=true 时同步在 FD 上收紧 0700 权限与属主。
func openSSHDirFD(home string, create bool, uid, gid int) (int, error) {
	homeFD, err := openHomeDirFD(home)
	if err != nil {
		return -1, err
	}
	defer unix.Close(homeFD)

	dirPath := sshDirPath(home)
	var st unix.Stat_t
	statErr := unix.Fstatat(homeFD, ".ssh", &st, unix.AT_SYMLINK_NOFOLLOW)
	switch {
	case statErr == nil:
		switch st.Mode & unix.S_IFMT {
		case unix.S_IFLNK:
			return -1, symlinkRefuseError("账号的 .ssh 目录", dirPath)
		case unix.S_IFDIR:
		default:
			return -1, sharedInvalidRequest(fmt.Sprintf("安全检查未通过：账号的 .ssh 目录（%s）不是目录，已拒绝操作", dirPath))
		}
	case errors.Is(statErr, unix.ENOENT):
		if !create {
			return -1, os.ErrNotExist
		}
		if mkErr := unix.Mkdirat(homeFD, ".ssh", 0o700); mkErr != nil && !errors.Is(mkErr, unix.EEXIST) {
			return -1, mkErr
		}
	default:
		return -1, statErr
	}

	sshFD, err := unix.Openat(homeFD, ".ssh", unix.O_RDONLY|unix.O_DIRECTORY|unix.O_NOFOLLOW|unix.O_CLOEXEC, 0)
	if err != nil {
		if errors.Is(err, unix.ELOOP) {
			return -1, symlinkRefuseError("账号的 .ssh 目录", dirPath)
		}
		if errors.Is(err, unix.ENOTDIR) {
			if unix.Fstatat(homeFD, ".ssh", &st, unix.AT_SYMLINK_NOFOLLOW) == nil && st.Mode&unix.S_IFMT == unix.S_IFLNK {
				return -1, symlinkRefuseError("账号的 .ssh 目录", dirPath)
			}
		}
		if errors.Is(err, unix.ENOENT) {
			return -1, os.ErrNotExist
		}
		return -1, err
	}
	if create {
		if err := unix.Fchmod(sshFD, 0o700); err != nil {
			unix.Close(sshFD)
			return -1, err
		}
		if err := unix.Fchown(sshFD, uid, gid); err != nil {
			unix.Close(sshFD)
			return -1, err
		}
	}
	return sshFD, nil
}

func inspectRegularAtFD(dirFD int, name, label, fullPath string) (bool, error) {
	var st unix.Stat_t
	err := unix.Fstatat(dirFD, name, &st, unix.AT_SYMLINK_NOFOLLOW)
	if err != nil {
		if errors.Is(err, unix.ENOENT) {
			return false, nil
		}
		return false, err
	}
	switch st.Mode & unix.S_IFMT {
	case unix.S_IFLNK:
		return false, symlinkRefuseError(label, fullPath)
	case unix.S_IFREG:
		return true, nil
	default:
		return false, nonRegularRefuseError(label, fullPath)
	}
}

func randomTempName(prefix string) (string, error) {
	var b [8]byte
	if _, err := rand.Read(b[:]); err != nil {
		return "", err
	}
	return prefix + "-" + hex.EncodeToString(b[:]), nil
}

// atomicReplaceAtFD 经 O_CREAT|O_EXCL 独占新临时文件写入并 Renameat 原子替换目标，
// 绝不原地打开/截断/改属主于可能已被硬链接的既有 inode，失败时清理临时文件。
func atomicReplaceAtFD(dirFD int, targetName, label, fullPath, content string, uid, gid int) error {
	if _, err := inspectRegularAtFD(dirFD, targetName, label, fullPath); err != nil {
		return err
	}
	tmpName, err := randomTempName("authorized_keys.elysian-tmp")
	if err != nil {
		return err
	}
	fd, err := unix.Openat(
		dirFD,
		tmpName,
		unix.O_WRONLY|unix.O_CREAT|unix.O_EXCL|unix.O_NOFOLLOW|unix.O_CLOEXEC,
		0o600,
	)
	if err != nil {
		return err
	}
	closed := false
	renamed := false
	defer func() {
		if !closed {
			_ = unix.Close(fd)
		}
		if !renamed {
			_ = unix.Unlinkat(dirFD, tmpName, 0)
		}
	}()

	data := []byte(content)
	for len(data) > 0 {
		n, writeErr := unix.Write(fd, data)
		if writeErr != nil {
			if errors.Is(writeErr, unix.EINTR) {
				continue
			}
			return writeErr
		}
		data = data[n:]
	}
	if err := unix.Fchmod(fd, 0o600); err != nil {
		return err
	}
	if err := unix.Fchown(fd, uid, gid); err != nil {
		return err
	}
	if err := unix.Fsync(fd); err != nil {
		return err
	}
	closed = true
	if err := unix.Close(fd); err != nil {
		return err
	}
	if err := unix.Renameat(dirFD, tmpName, dirFD, targetName); err != nil {
		return err
	}
	renamed = true
	return nil
}

func readAuthorizedKeysFD(home string) (*string, error) {
	sshFD, err := openSSHDirFD(home, false, 0, 0)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil, nil
		}
		return nil, err
	}
	defer unix.Close(sshFD)

	target := authorizedKeysPath(home)
	exists, err := inspectRegularAtFD(sshFD, "authorized_keys", "authorized_keys 文件", target)
	if err != nil {
		return nil, err
	}
	if !exists {
		return nil, nil
	}

	fd, err := unix.Openat(sshFD, "authorized_keys", unix.O_RDONLY|unix.O_NOFOLLOW|unix.O_NONBLOCK|unix.O_CLOEXEC, 0)
	if err != nil {
		if errors.Is(err, unix.ENOENT) {
			return nil, nil
		}
		if errors.Is(err, unix.ELOOP) {
			return nil, symlinkRefuseError("authorized_keys 文件", target)
		}
		return nil, err
	}
	var st unix.Stat_t
	if err := unix.Fstat(fd, &st); err != nil {
		_ = unix.Close(fd)
		return nil, err
	}
	if st.Mode&unix.S_IFMT != unix.S_IFREG {
		_ = unix.Close(fd)
		return nil, nonRegularRefuseError("authorized_keys 文件", target)
	}
	f := os.NewFile(uintptr(fd), target)
	defer f.Close()
	data, err := io.ReadAll(io.LimitReader(f, maxAuthorizedKeysReadBytes+1))
	if err != nil {
		return nil, err
	}
	if len(data) > maxAuthorizedKeysReadBytes {
		return nil, fmt.Errorf("authorized_keys 文件过大，超过安全读取上限：%s", target)
	}
	text := string(data)
	return &text, nil
}

func writeAuthorizedKeysFD(home string, uid, gid int, original *string, next string) error {
	sshFD, err := openSSHDirFD(home, true, uid, gid)
	if err != nil {
		return err
	}
	defer unix.Close(sshFD)

	target := authorizedKeysPath(home)
	if _, err := inspectRegularAtFD(sshFD, "authorized_keys", "authorized_keys 文件", target); err != nil {
		return err
	}
	if _, err := inspectRegularAtFD(sshFD, "authorized_keys.elysian-tmp", "原子写的临时文件", target+".elysian-tmp"); err != nil {
		return err
	}
	if original != nil {
		if err := atomicReplaceAtFD(sshFD, "authorized_keys.bak", "写前备份", target+".bak", *original, uid, gid); err != nil {
			return err
		}
	}
	if err := atomicReplaceAtFD(sshFD, "authorized_keys", "authorized_keys 文件", target, next, uid, gid); err != nil {
		return err
	}
	if err := unix.Fsync(sshFD); err != nil && !errors.Is(err, unix.EINVAL) {
		return err
	}
	return nil
}

func removeAuthorizedKeysFD(home string, includeBackup bool) error {
	sshFD, err := openSSHDirFD(home, false, 0, 0)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil
		}
		return err
	}
	defer unix.Close(sshFD)

	target := authorizedKeysPath(home)
	items := []struct {
		name  string
		label string
		path  string
	}{
		{"authorized_keys", "authorized_keys 文件", target},
	}
	if includeBackup {
		items = append(items, struct {
			name  string
			label string
			path  string
		}{"authorized_keys.bak", "写前备份", target + ".bak"})
	}
	for _, item := range items {
		exists, err := inspectRegularAtFD(sshFD, item.name, item.label, item.path)
		if err != nil {
			return err
		}
		if !exists {
			continue
		}
		if err := unix.Unlinkat(sshFD, item.name, 0); err != nil && !errors.Is(err, unix.ENOENT) {
			return err
		}
	}
	return nil
}
