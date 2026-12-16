package hostexec

import (
	"context"
	"errors"
	"fmt"
	"os"
	"os/user"
	"strconv"
	"strings"
	"syscall"

	"elysian/server/internal/shared"
)

const marker = outputRoot + "/.identity"

func ensureAccount(ctx context.Context) (*syscall.Credential, error) {
	if os.Geteuid() != 0 {
		return nil, errors.New("宿主终端需要可降权的面板服务")
	}
	if err := os.MkdirAll(outputRoot, 0755); err != nil {
		return nil, err
	}
	if _, err := directoryIdentity(outputRoot); err != nil {
		return nil, err
	}
	if err := os.MkdirAll(inputRoot, 0755); err != nil {
		return nil, err
	}
	if _, err := directoryIdentity(inputRoot); err != nil {
		return nil, err
	}
	_, err := os.Lstat(marker)
	create := os.IsNotExist(err)
	if create {
		// useradd -U 原子拒绝同名账号或组，不接管系统上的既有身份。
		cmd, _, cancel := shared.SystemCommand(ctx, "/usr/sbin/useradd", "--system", "--user-group", "--no-create-home", "--home-dir", "/nonexistent", "--shell", "/usr/sbin/nologin", Account)
		defer cancel()
		if err := cmd.Run(); err != nil {
			return nil, fmt.Errorf("创建 ely-agent 失败，请检查同名用户或组冲突: %w", err)
		}
	} else if err != nil {
		return nil, err
	}
	cred, err := accountCredentials()
	if err != nil {
		return nil, err
	}
	if create {
		if err := createOutput(marker, accountID(cred)); err != nil {
			return nil, err
		}
	} else if err := checkMarker(cred); err != nil {
		return nil, err
	}
	return cred, nil
}

func accountID(cred *syscall.Credential) []byte {
	return []byte(fmt.Sprintf("%d:%d", cred.Uid, cred.Gid))
}

func checkMarker(cred *syscall.Credential) error {
	info, err := os.Lstat(marker)
	if err != nil {
		return err
	}
	if _, err := trustedFile(info); err != nil {
		return err
	}
	data, err := os.ReadFile(marker)
	if err != nil || string(data) != string(accountID(cred)) {
		return errors.New("ely-agent 与面板登记身份不符")
	}
	return nil
}

func accountCredentials() (*syscall.Credential, error) {
	u, err := user.Lookup(Account)
	if err != nil {
		return nil, err
	}
	group, err := user.LookupGroup(Account)
	if err != nil {
		return nil, err
	}
	groups, err := u.GroupIds()
	uid, _ := strconv.Atoi(u.Uid)
	gid, _ := strconv.Atoi(u.Gid)
	if err != nil || uid < 1 || uid >= 1000 || gid < 1 || gid >= 1000 || group.Gid != u.Gid || len(groups) != 1 || groups[0] != u.Gid || u.HomeDir != "/nonexistent" {
		return nil, errors.New("ely-agent UID、用户组或主目录冲突")
	}
	passwd, err := os.ReadFile("/etc/passwd")
	if err != nil {
		return nil, err
	}
	shadow, err := os.ReadFile("/etc/shadow")
	if err != nil {
		return nil, err
	}
	valid, locked := false, false
	for line := range strings.SplitSeq(string(passwd), "\n") {
		f := strings.Split(line, ":")
		if len(f) != 7 {
			continue
		}
		if f[0] == Account {
			valid = f[2] == u.Uid && f[3] == u.Gid && f[6] == "/usr/sbin/nologin"
		} else if f[2] == u.Uid || f[3] == u.Gid {
			return nil, errScope
		}
	}
	for line := range strings.SplitSeq(string(shadow), "\n") {
		if strings.HasPrefix(line, Account+":!") || strings.HasPrefix(line, Account+":*") {
			locked = true
		}
	}
	if !valid || !locked {
		return nil, errors.New("ely-agent 身份或登录状态异常")
	}
	return &syscall.Credential{Uid: uint32(uid), Gid: uint32(gid)}, nil
}
