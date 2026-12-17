package hostexec

import (
	"context"
	"debug/elf"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"syscall"
	"unsafe"

	"elysian/server/internal/shared"

	"golang.org/x/sys/unix"
)

const Child = "__host-exec"

var ErrIsolation = errors.New("宿主终端隔离失败")
var errQueryTarget = errors.New("查询目标不可访问")

var environment = []string{"PATH=/usr/sbin:/usr/bin:/sbin:/bin", "HOME=/nonexistent", "LANG=C", "LC_ALL=C", "SYSTEMD_PAGER=cat", "DEBIAN_FRONTEND=noninteractive"}

// Enter runs only in a fresh PID namespace, after the kernel installed the
// unprivileged credentials. Restrictions follow this thread through execve.
func Enter(argv []string) (err error) {
	unix.CloseOnExec(4)
	defer func() {
		if err != nil {
			marker := byte('Q')
			if !errors.Is(err, errQueryTarget) {
				err = errors.Join(ErrIsolation, err)
				marker = 'I'
			}
			_, _ = unix.Write(4, []byte{marker})
		}
	}()
	runtime.LockOSThread()
	if os.Getpid() != 1 || os.Getuid() == 0 || os.Getgid() == 0 || len(argv) < 2 {
		return errScope
	}
	// The parent is outside this PID namespace. Go's SysProcAttr.Pdeathsig
	// compares getppid() with the outer PID and would kill this child.
	if err := watchParent(3); err != nil {
		return err
	}
	if err := unix.Prctl(unix.PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0); err != nil {
		return err
	}
	readDir := argv[0]
	argv = argv[1:]
	if err := restrictFiles(argv, readDir); err != nil {
		return err
	}
	if err := restrictCalls(); err != nil {
		return err
	}
	if _, err := unix.Write(4, []byte{'R'}); err != nil {
		return err
	}
	return unix.Exec(argv[0], argv, environment)
}

func watchParent(fd int) error {
	defer unix.Close(fd)
	if err := unix.Prctl(unix.PR_SET_PDEATHSIG, uintptr(unix.SIGKILL), 0, 0, 0); err != nil {
		return err
	}
	// Covers the interval between clone and PR_SET_PDEATHSIG.
	n, err := unix.Poll([]unix.PollFd{{Fd: int32(fd), Events: unix.POLLIN}}, 0)
	if err != nil || n != 0 {
		return errors.New("面板父进程不可用")
	}
	return nil
}

func restrictFiles(argv []string, readDir string) error {
	program := argv[0]
	// ABI 3 covers truncate. Deny filesystem mutation including metadata via
	// the syscall filter. Only the selected executable gets EXECUTE.
	abi, _, errno := unix.Syscall(unix.SYS_LANDLOCK_CREATE_RULESET, 0, 0, unix.LANDLOCK_CREATE_RULESET_VERSION)
	if errno != 0 || abi < 3 {
		return errors.New("需要 Landlock ABI 3")
	}
	rights := uint64((1 << 15) - 1)
	if abi >= 5 {
		rights |= unix.LANDLOCK_ACCESS_FS_IOCTL_DEV
	}
	fd, _, errno := unix.Syscall(unix.SYS_LANDLOCK_CREATE_RULESET, uintptr(unsafe.Pointer(&rights)), unsafe.Sizeof(rights), 0)
	if errno != 0 {
		return errno
	}
	defer unix.Close(int(fd))
	add := func(path string, access uint64) error {
		file, err := unix.Open(path, unix.O_PATH|unix.O_CLOEXEC, 0)
		if err != nil {
			return err
		}
		defer unix.Close(file)
		rule := struct {
			Access uint64
			FD     int32
		}{access, int32(file)}
		_, _, errno := unix.Syscall6(unix.SYS_LANDLOCK_ADD_RULE, fd, unix.LANDLOCK_RULE_PATH_BENEATH, uintptr(unsafe.Pointer(&rule)), 0, 0, 0)
		if errno != 0 {
			return errno
		}
		return nil
	}
	const read = unix.LANDLOCK_ACCESS_FS_READ_FILE
	if err := add(program, read|unix.LANDLOCK_ACCESS_FS_EXECUTE); err != nil {
		return err
	}
	binary, err := elf.Open(program)
	if err != nil {
		return err
	}
	defer binary.Close()
	for _, segment := range binary.Progs {
		if segment.Type != elf.PT_INTERP {
			continue
		}
		data, err := io.ReadAll(segment.Open())
		if err != nil {
			return err
		}
		loader := strings.TrimRight(string(data), "\x00")
		if err := add(loader, read|unix.LANDLOCK_ACCESS_FS_EXECUTE); err != nil {
			return err
		}
	}
	for _, dir := range []string{"/lib", "/usr/lib", "/usr/lib64", "/usr/share/nodejs", "/usr/share/zoneinfo"} {
		if err := add(dir, read|unix.LANDLOCK_ACCESS_FS_READ_DIR); err != nil && !errors.Is(err, unix.ENOENT) {
			return err
		}
	}
	// Keep the interpreter baseline independent from the public query catalog.
	files := []string{"/etc/ld.so.cache", "/etc/localtime", "/dev/null", "/dev/urandom", "/proc/self/mountinfo", "/proc/self/mounts", "/proc/stat", "/etc/os-release", "/proc/version", "/proc/meminfo", "/proc/loadavg", "/proc/uptime", "/proc/cpuinfo"}
	switch program {
	case "/usr/bin/whoami", "/usr/bin/groups", "/usr/bin/id":
		files = append(files, "/etc/passwd", "/etc/group", "/etc/nsswitch.conf")
	}
	for _, file := range files {
		if err := add(file, read); err != nil && !errors.Is(err, unix.ENOENT) {
			return err
		}
	}
	if readDir != "" {
		if readDir != inputRoot {
			return errScope
		}
		if err := add(readDir, read|unix.LANDLOCK_ACCESS_FS_READ_DIR); err != nil {
			return err
		}
	}
	if err := pinQueryTarget(argv, add); err != nil {
		return err
	}
	_, _, errno = unix.Syscall(unix.SYS_LANDLOCK_RESTRICT_SELF, fd, 0, 0)
	if errno != 0 {
		return errno
	}
	return nil
}

// Resolve as ely-agent. The executable uses the pinned object even if its
// pathname is swapped after authorization. Filters have no file operand.
func pinQueryTarget(argv []string, add func(string, uint64) error) error {
	name := filepath.Base(argv[0])
	target := &argv[len(argv)-1]
	path := *target
	how := unix.OpenHow{Flags: unix.O_PATH, Resolve: unix.RESOLVE_NO_SYMLINKS}
	switch name {
	case "ls", "du":
		how.Flags |= unix.O_DIRECTORY | unix.O_CLOEXEC
	case "readlink", "stat":
		// Both utilities inspect the last component without following it.
		how.Flags |= unix.O_DIRECTORY | unix.O_CLOEXEC
		path = filepath.Dir(path)
	case "realpath":
		how.Resolve = unix.RESOLVE_NO_MAGICLINKS
		how.Flags |= unix.O_CLOEXEC
	case "cat", "sha256sum", "head", "tail", "grep", "wc":
		if len(argv) == 1 || !filepath.IsAbs(path) || (name == "grep" && len(argv) == 4) {
			return nil
		}
		if path == "/etc/os-release" {
			if dest, err := os.Readlink(path); err == nil {
				if dest != "../usr/lib/os-release" && dest != "/usr/lib/os-release" {
					return errScope
				}
				path = "/usr/lib/os-release"
			}
		}
	case "df", "findmnt":
		if !filepath.IsAbs(path) {
			return nil
		}
	default:
		return nil
	}
	fd, err := unix.Openat2(unix.AT_FDCWD, path, &how)
	if err != nil {
		return fmt.Errorf("%w %s: %w", errQueryTarget, path, err)
	}
	ref := "/proc/self/fd/" + strconv.Itoa(fd)
	switch name {
	case "ls", "du":
		defer unix.Close(fd)
		if err := unix.Fchdir(fd); err != nil {
			return fmt.Errorf("%w %s: %w", errQueryTarget, path, err)
		}
		*target = "."
		return add(".", unix.LANDLOCK_ACCESS_FS_READ_DIR)
	case "realpath":
		defer unix.Close(fd)
		resolved, err := os.Readlink(ref)
		if err != nil || !metadataPath(resolved) {
			return errScope
		}
		// No second traversal of the returned path.
		*target = resolved
	case "stat", "readlink":
		defer unix.Close(fd)
		if err := unix.Fchdir(fd); err != nil {
			return fmt.Errorf("%w %s: %w", errQueryTarget, path, err)
		}
		*target = "./" + filepath.Base(*target)
	case "df", "findmnt":
		*target = ref
	default:
		var st unix.Stat_t
		if err := unix.Fstat(fd, &st); err != nil {
			return err
		}
		if st.Mode&unix.S_IFMT != unix.S_IFREG || strings.HasPrefix(path, inputRoot+"/") && st.Nlink != 1 {
			return errScope
		}
		*target = ref
		return add(ref, unix.LANDLOCK_ACCESS_FS_READ_FILE)
	}
	return nil
}

func restrictCalls() error {
	arch := uint32(unix.AUDIT_ARCH_X86_64)
	if runtime.GOARCH == "arm64" {
		arch = unix.AUDIT_ARCH_AARCH64
	}
	const load = unix.BPF_LD | unix.BPF_W | unix.BPF_ABS
	const eq = unix.BPF_JMP | unix.BPF_JEQ | unix.BPF_K
	const ret = unix.BPF_RET | unix.BPF_K
	const fionbio = 0x5421 // Linux amd64 and arm64
	deny := unix.SockFilter{Code: ret, K: unix.SECCOMP_RET_ERRNO | uint32(unix.EPERM)}
	filters := []unix.SockFilter{
		{Code: load, K: 4}, {Code: eq, K: arch, Jt: 1}, {Code: ret, K: unix.SECCOMP_RET_KILL_PROCESS}, {Code: load},
		{Code: unix.BPF_JMP | unix.BPF_JGE | unix.BPF_K, K: 0x40000000, Jf: 1}, deny,
		// Node uses FIONBIO to make the standard pipes nonblocking.
		{Code: eq, K: unix.SYS_IOCTL, Jf: 6},
		{Code: load, K: 16}, {Code: unix.BPF_JMP | unix.BPF_JGT | unix.BPF_K, K: 2, Jt: 3},
		{Code: load, K: 24}, {Code: eq, K: fionbio, Jf: 1},
		{Code: ret, K: unix.SECCOMP_RET_ALLOW}, deny,
		{Code: eq, K: unix.SYS_CLONE3, Jf: 1}, {Code: ret, K: unix.SECCOMP_RET_ERRNO | uint32(unix.ENOSYS)},
		{Code: eq, K: unix.SYS_CLONE, Jf: 3}, {Code: load, K: 16}, {Code: unix.BPF_JMP | unix.BPF_JSET | unix.BPF_K, K: unix.CLONE_NEWUSER | unix.CLONE_NEWNS | unix.CLONE_NEWPID | unix.CLONE_NEWNET | unix.CLONE_NEWIPC | unix.CLONE_NEWUTS | unix.CLONE_NEWCGROUP, Jf: 1}, deny, {Code: load},
	}
	blocked := []uint32{
		unix.SYS_SOCKET, unix.SYS_SOCKETPAIR, unix.SYS_CONNECT, unix.SYS_SENDMSG, unix.SYS_RECVMSG, unix.SYS_IO_URING_SETUP,
		unix.SYS_PTRACE, unix.SYS_PROCESS_VM_WRITEV, unix.SYS_PROCESS_VM_READV, unix.SYS_PIDFD_GETFD, unix.SYS_PIDFD_OPEN,
		unix.SYS_MOUNT, unix.SYS_UNSHARE, unix.SYS_SETNS, unix.SYS_OPEN_BY_HANDLE_AT, unix.SYS_BPF, unix.SYS_PERF_EVENT_OPEN,
		unix.SYS_KEYCTL, unix.SYS_ADD_KEY, unix.SYS_REQUEST_KEY, unix.SYS_USERFAULTFD,
		unix.SYS_FCHMOD, unix.SYS_FCHMODAT, unix.SYS_FCHMODAT2, unix.SYS_FCHOWN, unix.SYS_FCHOWNAT, unix.SYS_UTIMENSAT,
		unix.SYS_SETXATTR, unix.SYS_LSETXATTR, unix.SYS_FSETXATTR, unix.SYS_REMOVEXATTR, unix.SYS_LREMOVEXATTR, unix.SYS_FREMOVEXATTR,
		unix.SYS_FLOCK, unix.SYS_FANOTIFY_INIT, unix.SYS_INOTIFY_INIT1, unix.SYS_MEMFD_CREATE,
	}
	if runtime.GOARCH == "amd64" {
		blocked = append(blocked, 90, 92, 94, 132, 235, 261, 253)
	}
	for _, nr := range blocked {
		filters = append(filters, unix.SockFilter{Code: eq, K: nr, Jf: 1}, deny)
	}
	filters = append(filters, unix.SockFilter{Code: ret, K: unix.SECCOMP_RET_ALLOW})
	prog := unix.SockFprog{Len: uint16(len(filters)), Filter: &filters[0]}
	return unix.Prctl(unix.PR_SET_SECCOMP, unix.SECCOMP_MODE_FILTER, uintptr(unsafe.Pointer(&prog)), 0, 0)
}

func (s *Service) launch(ctx context.Context, p Plan, out *process) (err error) {
	defer func() {
		var exit *exec.ExitError
		if err != nil && !errors.As(err, &exit) {
			err = errors.Join(ErrIsolation, err)
		}
	}()
	if s.cred == nil || s.cred.Uid == 0 || s.cred.Gid == 0 {
		return errScope
	}
	var first *exec.Cmd
	if p.Action == "host-query" || p.Action == "service-status" {
		first = shared.SystemCommandContext(ctx, p.Argv[0], p.Argv[1:]...)
		first.Dir, first.Env, first.SysProcAttr.Credential = "/", environment, s.cred
		if len(p.Filter) == 0 {
			return runStages(first, nil, p, out)
		}
	}
	dir, err := os.MkdirTemp(s.cgroup, "ely-")
	if err != nil {
		return err
	}
	defer func() {
		if removeErr := os.Remove(dir); removeErr != nil {
			err = errors.Join(err, ErrIsolation, removeErr)
		}
	}()
	for name, value := range map[string]string{"pids.max": "64", "memory.max": "268435456"} {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(value), 0600); err != nil {
			return err
		}
	}
	cg, err := os.Open(dir)
	if err != nil {
		return err
	}
	defer cg.Close()
	fd, err := unix.PidfdOpen(os.Getpid(), 0)
	if err != nil {
		return err
	}
	parent := os.NewFile(uintptr(fd), "panel")
	defer parent.Close()
	status := make([]int, 2)
	if err := unix.Pipe2(status, unix.O_CLOEXEC|unix.O_NONBLOCK); err != nil {
		return err
	}
	defer unix.Close(status[0])
	ready := os.NewFile(uintptr(status[1]), "host-isolation")
	defer ready.Close()
	isolatedStages := 0
	isolated := func(argv []string) *exec.Cmd {
		isolatedStages++
		cmd := exec.CommandContext(ctx, "/proc/self/exe", append([]string{Child, p.ReadDir}, argv...)...)
		cmd.ExtraFiles = []*os.File{parent, ready}
		cmd.SysProcAttr = &syscall.SysProcAttr{Credential: s.cred, Cloneflags: unix.CLONE_NEWPID | unix.CLONE_NEWNS | unix.CLONE_NEWNET | unix.CLONE_NEWIPC | unix.CLONE_NEWUTS, UseCgroupFD: true, CgroupFD: int(cg.Fd())}
		cmd.Env, cmd.Dir = environment, "/"
		cmd.Cancel = func() error {
			if err := os.WriteFile(filepath.Join(dir, "cgroup.kill"), []byte("1"), 0600); err != nil {
				return cmd.Process.Kill()
			}
			return nil
		}
		return cmd
	}
	if first == nil {
		first = isolated(p.Argv)
	}
	if p.Script != "" {
		first.Stdin = strings.NewReader(p.Script)
	}
	var filter *exec.Cmd
	if len(p.Filter) != 0 {
		filter = isolated(p.Filter)
	}
	err = runStages(first, filter, p, out)
	// 描述符在 exec 时关闭，命令和脚本无法伪造隔离准备结果。
	var markers [8]byte
	n, _ := unix.Read(status[0], markers[:])
	prepared := 0
	for _, marker := range markers[:max(n, 0)] {
		if marker == 'R' || marker == 'Q' {
			prepared++
		} else {
			err = errors.Join(ErrIsolation, err)
		}
	}
	if prepared != isolatedStages {
		err = errors.Join(ErrIsolation, err)
	}
	return err
}
