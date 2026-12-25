package security

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"golang.org/x/sys/unix"

	"elysian/server/internal/shared"
)

func TestWriteAuthorizedKeysFDRejectsSymlinkedSSHDir(t *testing.T) {
	base := t.TempDir()
	home := filepath.Join(base, "home")
	victim := filepath.Join(base, "victim")
	if err := os.MkdirAll(home, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(victim, 0o700); err != nil {
		t.Fatal(err)
	}
	victimKeys := filepath.Join(victim, "authorized_keys")
	if err := os.WriteFile(victimKeys, []byte("original-root-key\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(victim, filepath.Join(home, ".ssh")); err != nil {
		t.Fatal(err)
	}

	err := writeAuthorizedKeysFD(home, os.Getuid(), os.Getgid(), nil, "ssh-ed25519 AAAA attacker\n")
	if err == nil || !strings.Contains(err.Error(), "符号链接") {
		t.Fatalf("期望拒绝 .ssh 符号链接，实际 err=%v", err)
	}
	got, readErr := os.ReadFile(victimKeys)
	if readErr != nil {
		t.Fatalf("受害者文件不应被破坏：%v", readErr)
	}
	if string(got) != "original-root-key\n" {
		t.Fatalf("受害者 authorized_keys 被篡改：%q", string(got))
	}
}

func TestWriteAuthorizedKeysFDRejectsSymlinkedFiles(t *testing.T) {
	cases := []struct {
		name     string
		linkName string
		original bool
	}{
		{"target", "authorized_keys", false},
		{"backup", "authorized_keys.bak", true},
		{"tmp", "authorized_keys.elysian-tmp", false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			base := t.TempDir()
			home := filepath.Join(base, "home")
			sshDir := filepath.Join(home, ".ssh")
			outside := filepath.Join(base, "outside")
			if err := os.MkdirAll(sshDir, 0o700); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(outside, []byte("keep\n"), 0o600); err != nil {
				t.Fatal(err)
			}
			if err := os.Symlink(outside, filepath.Join(sshDir, tc.linkName)); err != nil {
				t.Fatal(err)
			}
			var orig *string
			if tc.original {
				v := "old\n"
				orig = &v
			}
			err := writeAuthorizedKeysFD(home, os.Getuid(), os.Getgid(), orig, "new\n")
			if err == nil || !strings.Contains(err.Error(), "符号链接") {
				t.Fatalf("%s 应拒绝符号链接，实际 err=%v", tc.name, err)
			}
			got, _ := os.ReadFile(outside)
			if string(got) != "keep\n" {
				t.Fatalf("外部目标被篡改：%q", string(got))
			}
		})
	}
}

func TestWriteAndReadAuthorizedKeysFDRejectsFIFO(t *testing.T) {
	base := t.TempDir()
	home := filepath.Join(base, "home")
	sshDir := filepath.Join(home, ".ssh")
	if err := os.MkdirAll(sshDir, 0o700); err != nil {
		t.Fatal(err)
	}
	fifo := filepath.Join(sshDir, "authorized_keys")
	if err := unix.Mkfifo(fifo, 0o600); err != nil {
		t.Fatal(err)
	}

	if _, err := readAuthorizedKeysFD(home); err == nil {
		t.Fatalf("读取 FIFO 应返回错误而非阻塞或成功")
	}
	if err := writeAuthorizedKeysFD(home, os.Getuid(), os.Getgid(), nil, "new\n"); err == nil {
		t.Fatalf("写入 FIFO 目标应返回错误")
	}
	if err := removeAuthorizedKeysFD(home, false); err == nil {
		t.Fatalf("删除 FIFO 目标应拒绝非普通文件")
	}
}

func TestWriteAndReadAuthorizedKeysFDNormalAndBackup(t *testing.T) {
	base := t.TempDir()
	home := filepath.Join(base, "home")
	if err := os.MkdirAll(home, 0o755); err != nil {
		t.Fatal(err)
	}

	first := "ssh-ed25519 AAAAone first\n"
	if err := writeAuthorizedKeysFD(home, os.Getuid(), os.Getgid(), nil, first); err != nil {
		t.Fatalf("首次写入失败：%v", err)
	}
	dirInfo, err := os.Lstat(filepath.Join(home, ".ssh"))
	if err != nil || dirInfo.Mode().Perm() != 0o700 {
		t.Fatalf(".ssh 权限应为 0700，实际 err=%v perm=%o", err, dirInfo.Mode().Perm())
	}
	fileInfo, err := os.Lstat(filepath.Join(home, ".ssh", "authorized_keys"))
	if err != nil || fileInfo.Mode().Perm() != 0o600 {
		t.Fatalf("authorized_keys 权限应为 0600，实际 err=%v perm=%o", err, fileInfo.Mode().Perm())
	}
	got, err := readAuthorizedKeysFD(home)
	if err != nil || got == nil || *got != first {
		t.Fatalf("读回内容不符：got=%v err=%v", got, err)
	}

	second := first + "ssh-ed25519 AAAAtwo second\n"
	if err := writeAuthorizedKeysFD(home, os.Getuid(), os.Getgid(), &first, second); err != nil {
		t.Fatalf("带备份二次写入失败：%v", err)
	}
	got, err = readAuthorizedKeysFD(home)
	if err != nil || got == nil || *got != second {
		t.Fatalf("更新后读回不符：got=%v err=%v", got, err)
	}
	bak, err := os.ReadFile(filepath.Join(home, ".ssh", "authorized_keys.bak"))
	if err != nil || string(bak) != first {
		t.Fatalf("备份内容不符：bak=%q err=%v", string(bak), err)
	}
}

func TestRemoveAuthorizedKeysFDRejectsSymlinkedSSHDir(t *testing.T) {
	base := t.TempDir()
	home := filepath.Join(base, "home")
	victim := filepath.Join(base, "victim")
	if err := os.MkdirAll(home, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(victim, 0o700); err != nil {
		t.Fatal(err)
	}
	victimKeys := filepath.Join(victim, "authorized_keys")
	victimBak := filepath.Join(victim, "authorized_keys.bak")
	if err := os.WriteFile(victimKeys, []byte("keep\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(victimBak, []byte("keep-bak\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(victim, filepath.Join(home, ".ssh")); err != nil {
		t.Fatal(err)
	}

	err := removeAuthorizedKeysFD(home, true)
	if err == nil || !strings.Contains(err.Error(), "符号链接") {
		t.Fatalf("删除应拒绝 .ssh 符号链接，实际 err=%v", err)
	}
	if _, statErr := os.Stat(victimKeys); statErr != nil {
		t.Fatalf("受害者 authorized_keys 不应被删：%v", statErr)
	}
	if _, statErr := os.Stat(victimBak); statErr != nil {
		t.Fatalf("受害者 authorized_keys.bak 不应被删：%v", statErr)
	}
}

func TestRemoveAuthorizedKeysFDRemovesRegularFilesOnly(t *testing.T) {
	base := t.TempDir()
	home := filepath.Join(base, "home")
	sshDir := filepath.Join(home, ".ssh")
	if err := os.MkdirAll(sshDir, 0o700); err != nil {
		t.Fatal(err)
	}
	keys := filepath.Join(sshDir, "authorized_keys")
	bak := filepath.Join(sshDir, "authorized_keys.bak")
	other := filepath.Join(sshDir, "id_ed25519.pub")
	for _, p := range []string{keys, bak, other} {
		if err := os.WriteFile(p, []byte("x\n"), 0o600); err != nil {
			t.Fatal(err)
		}
	}

	if err := removeAuthorizedKeysFD(home, false); err != nil {
		t.Fatalf("仅删除 authorized_keys 失败：%v", err)
	}
	if _, err := os.Stat(keys); !os.IsNotExist(err) {
		t.Fatalf("authorized_keys 应已删除")
	}
	if _, err := os.Stat(bak); err != nil {
		t.Fatalf("includeBackup=false 时 .bak 不应删除")
	}

	if err := removeAuthorizedKeysFD(home, true); err != nil {
		t.Fatalf("含备份删除失败：%v", err)
	}
	if _, err := os.Stat(bak); !os.IsNotExist(err) {
		t.Fatalf("authorized_keys.bak 应已删除")
	}
	if _, err := os.Stat(other); err != nil {
		t.Fatalf("其他文件不应受影响")
	}
}

func TestCopySshMetadataRejectsSymlinkAndFIFO(t *testing.T) {
	base := t.TempDir()
	realSrc := filepath.Join(base, "real")
	linkSrc := filepath.Join(base, "link")
	fifoSrc := filepath.Join(base, "fifo")
	target := filepath.Join(base, "target")
	if err := os.WriteFile(realSrc, []byte("a"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(target, []byte("b"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(realSrc, linkSrc); err != nil {
		t.Fatal(err)
	}
	if err := unix.Mkfifo(fifoSrc, 0o600); err != nil {
		t.Fatal(err)
	}

	if err := copySshMetadata(linkSrc, target); err == nil {
		t.Fatalf("copySshMetadata 应拒绝符号链接源")
	}
	if err := copySshMetadata(fifoSrc, target); err == nil {
		t.Fatalf("copySshMetadata 应拒绝 FIFO 源且不阻塞")
	}
}

func TestRealUsersServiceRemoveRejectsSymlinkedSSHDir(t *testing.T) {
	base := t.TempDir()
	home := filepath.Join(base, "ops")
	victim := filepath.Join(base, "root-ssh")
	if err := os.MkdirAll(home, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(victim, 0o700); err != nil {
		t.Fatal(err)
	}
	victimKeys := filepath.Join(victim, "authorized_keys")
	if err := os.WriteFile(victimKeys, []byte("keep-root\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(victim, filepath.Join(home, ".ssh")); err != nil {
		t.Fatal(err)
	}

	deps := newRealUsersDeps(Deps{})
	deleted := false
	deps.runGetent = func(args []string) (string, error) {
		if len(args) == 2 && args[0] == "passwd" && args[1] == "ops" {
			if deleted {
				return "", nil
			}
			return "ops:x:1001:1001::" + home + ":/bin/bash\n", nil
		}
		if len(args) == 2 && args[0] == "group" && args[1] == "sudo" {
			return "sudo:x:27:admin\n", nil
		}
		return "", nil
	}
	deps.runUserdel = func(args []string) (string, error) {
		deleted = true
		return "", nil
	}
	svc := newUsersService(deps)

	err := svc.Remove("ops")
	if err == nil || !strings.Contains(err.Error(), "符号链接") {
		t.Fatalf("删除账号遇到 .ssh 符号链接应失败，实际 err=%v", err)
	}
	if _, statErr := os.Stat(victimKeys); statErr != nil {
		t.Fatalf("受害者 authorized_keys 不应被删除：%v", statErr)
	}
}

func TestOpenHomeDirFDRejectsTrailingSlashSymlinkAndReturns400(t *testing.T) {
	base := t.TempDir()
	victim := filepath.Join(base, "root-home")
	if err := os.MkdirAll(filepath.Join(victim, ".ssh"), 0o700); err != nil {
		t.Fatal(err)
	}
	victimKeys := filepath.Join(victim, ".ssh", "authorized_keys")
	if err := os.WriteFile(victimKeys, []byte("root-key\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	homeLink := filepath.Join(base, "ops-home")
	if err := os.Symlink(victim, homeLink); err != nil {
		t.Fatal(err)
	}

	writeErr := writeAuthorizedKeysFD(homeLink+"/", os.Getuid(), os.Getgid(), nil, "attacker\n")
	if writeErr == nil || !strings.Contains(writeErr.Error(), "符号链接") {
		t.Fatalf("尾斜杠符号链接主目录写入应被拒绝，实际 err=%v", writeErr)
	}
	var invalid *shared.InvalidRequestError
	if !errors.As(writeErr, &invalid) || invalid.Status != 400 {
		t.Fatalf("符号链接拒绝应映射为 400 InvalidRequestError，实际 %T %v", writeErr, writeErr)
	}
	if rmErr := removeAuthorizedKeysFD(homeLink+"/", true); rmErr == nil || !strings.Contains(rmErr.Error(), "符号链接") {
		t.Fatalf("尾斜杠符号链接主目录删除应被拒绝，实际 err=%v", rmErr)
	}
	got, err := os.ReadFile(victimKeys)
	if err != nil || string(got) != "root-key\n" {
		t.Fatalf("受害者 authorized_keys 不应被修改或删除：got=%q err=%v", string(got), err)
	}
}

func TestWriteAuthorizedKeysFDDoesNotOverwriteHardlinkedTmpOrBak(t *testing.T) {
	base := t.TempDir()
	home := filepath.Join(base, "home")
	sshDir := filepath.Join(home, ".ssh")
	if err := os.MkdirAll(sshDir, 0o700); err != nil {
		t.Fatal(err)
	}
	secret := filepath.Join(base, "secret")
	if err := os.WriteFile(secret, []byte("do-not-touch\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Link(secret, filepath.Join(sshDir, "authorized_keys.bak")); err != nil {
		t.Fatal(err)
	}
	orig := "old-key\n"
	if err := writeAuthorizedKeysFD(home, os.Getuid(), os.Getgid(), &orig, "new-key\n"); err != nil {
		t.Fatalf("通过新独占临时文件原子替换 .bak 应成功：%v", err)
	}
	gotSecret, err := os.ReadFile(secret)
	if err != nil || string(gotSecret) != "do-not-touch\n" {
		t.Fatalf("外部硬链接目标不得被截断或覆盖：got=%q err=%v", string(gotSecret), err)
	}
	entries, err := os.ReadDir(sshDir)
	if err != nil {
		t.Fatal(err)
	}
	for _, e := range entries {
		if strings.HasPrefix(e.Name(), "authorized_keys.elysian-tmp") {
			t.Fatalf("写入完成后不应残留临时文件：%s", e.Name())
		}
	}
}

func TestCreateKeyFailsClosedOnAuthorizedKeysReadError(t *testing.T) {
	base := t.TempDir()
	home := filepath.Join(base, "ops")
	sshDir := filepath.Join(home, ".ssh")
	if err := os.MkdirAll(sshDir, 0o700); err != nil {
		t.Fatal(err)
	}
	oversize := strings.Repeat("ssh-ed25519 AAAA existing\n", (maxAuthorizedKeysReadBytes/26)+100)
	keysPath := filepath.Join(sshDir, "authorized_keys")
	if err := os.WriteFile(keysPath, []byte(oversize), 0o600); err != nil {
		t.Fatal(err)
	}
	deps := newRealSshDeps(nil, &sshPaths{keygenWorkspace: filepath.Join(base, "keygen")})
	deps.runGetent = func(args []string) (string, error) {
		if len(args) == 1 && args[0] == "passwd" {
			return "ops:x:1001:1001::" + home + ":/bin/bash\n", nil
		}
		return "", nil
	}
	deps.runSshKeygen = func(args []string) (string, error) {
		if len(args) > 0 && args[0] == "-lf" {
			return "256 SHA256:testfp ops (ED25519)\n", nil
		}
		for i, a := range args {
			if a == "-f" && i+1 < len(args) {
				_ = os.WriteFile(args[i+1], []byte("PRIV"), 0o600)
				_ = os.WriteFile(args[i+1]+".pub", []byte("ssh-ed25519 AAAAnew elysian:newkey\n"), 0o644)
			}
		}
		return "", nil
	}
	svc := newSshService(deps)
	if _, err := svc.CreateKey("newkey", "ops"); err == nil {
		t.Fatal("读取既有 authorized_keys 失败时必须 fail-closed 拒绝写入，不得静默清空")
	}
	after, err := os.ReadFile(keysPath)
	if err != nil || len(after) != len(oversize) {
		t.Fatalf("既有 authorized_keys 不应被覆盖或缩短：before=%d after=%d err=%v", len(oversize), len(after), err)
	}
}
