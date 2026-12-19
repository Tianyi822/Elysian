//go:build !linux

package workspace

import (
	"errors"
	"os"

	"golang.org/x/sys/unix"
)

// macOS/BSD 不提供 renameat2。所有调用方都持有工作区锁，因此
// 在本地开发与测试中，先检查存在性再 renameat 可为
// 协作的工作区存储保持不覆盖语义。
func renameNoReplace(root *os.File, oldName, newName string) error {
	var info unix.Stat_t
	if err := unix.Fstatat(int(root.Fd()), newName, &info, unix.AT_SYMLINK_NOFOLLOW); err == nil {
		return unix.EEXIST
	} else if !errors.Is(err, unix.ENOENT) {
		return err
	}
	return unix.Renameat(int(root.Fd()), oldName, int(root.Fd()), newName)
}
