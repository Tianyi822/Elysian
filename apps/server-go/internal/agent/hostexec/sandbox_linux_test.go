package hostexec

import (
	"os"
	"os/exec"
	"runtime"
	"strings"
	"syscall"
	"testing"

	"golang.org/x/sys/unix"
)

func TestSandboxChild(t *testing.T) {
	if os.Getenv("ELY_TEST_SANDBOX") != "1" {
		for _, test := range []struct{ path, interpreter, script string }{
			{"/usr/bin/ls", "", ""},
			{"/bin/sh", "", "echo isolated"},
			{"/bin/bash", "bash", "echo $1"},
			{"/usr/bin/python3", "python", "import sys; print(sys.argv[1])"},
			{"/usr/bin/node", "node", "console.log(process.argv[2])"},
		} {
			t.Run(test.path, func(t *testing.T) {
				if _, err := os.Stat(test.path); os.IsNotExist(err) {
					t.Skip("interpreter absent")
				}
				fd, err := unix.PidfdOpen(os.Getpid(), 0)
				if err != nil {
					t.Skip(err)
				}
				parent := os.NewFile(uintptr(fd), "panel")
				defer parent.Close()
				cmd := exec.Command("/proc/self/exe", "-test.run=^TestSandboxChild$")
				if os.Geteuid() == 0 && os.Getenv("ELYSIAN_DOCKER") == "1" {
					cmd.SysProcAttr = &syscall.SysProcAttr{Credential: &syscall.Credential{Uid: 65534, Gid: 65534}}
					cmd.Dir = "/"
				}
				cmd.Env = []string{"ELY_TEST_SANDBOX=1", "ELY_TEST_PROGRAM=" + test.path, "ELY_TEST_INTERPRETER=" + test.interpreter}
				if test.path == "/usr/bin/ls" {
					dir, err := os.MkdirTemp("", "ely-list-")
					if err != nil {
						t.Fatal(err)
					}
					defer os.RemoveAll(dir)
					if err := os.Chmod(dir, 0755); err != nil {
						t.Fatal(err)
					}
					if err := os.WriteFile(dir+"/isolated", []byte("private"), 0644); err != nil {
						t.Fatal(err)
					}
					cmd.Env = append(cmd.Env, "ELY_TEST_LIST="+dir)
				}
				cmd.ExtraFiles = []*os.File{parent}
				cmd.Stdin = strings.NewReader(test.script + "\n")
				out, err := cmd.CombinedOutput()
				if cmd.ProcessState != nil && cmd.ProcessState.ExitCode() == 77 {
					t.Skipf("kernel isolation unavailable: %s", out)
				}
				if err != nil || strings.TrimSpace(string(out)) != "isolated" {
					t.Fatalf("sandbox failed %v %s", err, out)
				}
			})
		}
		return
	}
	runtime.LockOSThread()
	if err := watchParent(3); err != nil {
		t.Fatal(err)
	}
	program := os.Getenv("ELY_TEST_PROGRAM")
	argv := []string{program}
	if interpreter := os.Getenv("ELY_TEST_INTERPRETER"); interpreter != "" {
		plan, err := classify(Request{Interpreter: interpreter, Script: "stdin", Args: []string{"isolated"}})
		if err != nil {
			t.Fatal(err)
		}
		argv = plan.Argv
	}
	if err := unix.Prctl(unix.PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0); err != nil {
		t.Fatal(err)
	}
	abi, _, errno := unix.Syscall(unix.SYS_LANDLOCK_CREATE_RULESET, 0, 0, unix.LANDLOCK_CREATE_RULESET_VERSION)
	if errno != 0 || abi < 3 {
		println("Landlock ABI < 3")
		os.Exit(77)
	}
	if program == "/usr/bin/ls" {
		argv = append(argv, os.Getenv("ELY_TEST_LIST"))
	}
	if err := restrictFiles(argv, ""); err != nil {
		t.Fatal(err)
	}
	if program == "/usr/bin/ls" {
		if _, err := os.ReadFile("isolated"); !os.IsPermission(err) {
			t.Fatalf("listing must not grant file reads: %v", err)
		}
		if _, err := os.ReadDir(".."); !os.IsPermission(err) {
			t.Fatalf("listing must not grant parent reads: %v", err)
		}
	}
	if err := restrictCalls(); err != nil {
		t.Fatal(err)
	}
	if _, err := os.ReadFile("/proc/meminfo"); err != nil {
		t.Fatal(err)
	}
	if _, err := os.ReadFile("/etc/passwd"); err == nil {
		t.Fatal("unexpected credential access")
	}
	if _, err := os.CreateTemp("/tmp", "denied"); err == nil {
		t.Fatal("unexpected write")
	}
	if _, err := unix.Socket(unix.AF_UNIX, unix.SOCK_STREAM, 0); err == nil {
		t.Fatal("unexpected socket")
	}
	if _, err := unix.IoctlGetInt(0, unix.TIOCINQ); err != unix.EPERM {
		t.Fatal("unexpected ioctl result", err)
	}
	if err := unix.Exec(program, argv, environment); err != nil {
		t.Fatal(err)
	}
}
