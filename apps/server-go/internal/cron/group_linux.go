package cron

import (
	"context"
	"errors"
	"os"
	"strconv"
	"strings"
	"time"

	"golang.org/x/sys/unix"
)

// 组长留待 cmd.Wait 回收，避免最后一次组信号落到复用的 PID 上。
// 存活的主脚本通过 waitid 阻塞等待，不周期扫描进程表。
func waitProcessGroup(ctx context.Context, pid int, grace time.Duration) error {
	if grace <= 0 {
		grace = defaultCancelGrace
	}
	exited := make(chan error, 1)
	go func() {
		var info unix.Siginfo
		for {
			err := unix.Waitid(unix.P_PID, pid, &info, unix.WEXITED|unix.WNOWAIT, nil)
			if !errors.Is(err, unix.EINTR) {
				exited <- err
				return
			}
		}
	}()
	cancel := ctx.Done()
	var kill, check <-chan time.Time
	for {
		select {
		case err := <-exited:
			if err != nil {
				if !errors.Is(err, unix.ECHILD) {
					_ = unix.Kill(-pid, unix.SIGKILL)
				}
				return err
			}
		case <-cancel:
			cancel = nil
			_ = unix.Kill(-pid, unix.SIGTERM)
			kill = time.After(grace)
			continue
		case <-kill:
			kill = nil
			_ = unix.Kill(-pid, unix.SIGKILL)
			continue
		case <-check:
		}
		live, err := groupHasLiveMembers(pid)
		if err != nil {
			_ = unix.Kill(-pid, unix.SIGKILL)
			return err
		}
		if !live {
			return nil
		}
		check = time.After(100 * time.Millisecond)
	}
}

func groupHasLiveMembers(pgid int) (bool, error) {
	entries, err := os.ReadDir("/proc")
	if err != nil {
		return false, err
	}
	group := strconv.Itoa(pgid)
	for _, entry := range entries {
		name := entry.Name()
		if name == group || name[0] < '0' || name[0] > '9' {
			continue
		}
		pid, err := strconv.Atoi(name)
		if err != nil {
			continue
		}
		id, err := unix.Getpgid(pid)
		if errors.Is(err, unix.ESRCH) || err == nil && id != pgid {
			continue
		}
		if err != nil {
			return false, err
		}
		raw, err := os.ReadFile("/proc/" + name + "/stat")
		if os.IsNotExist(err) || errors.Is(err, unix.ESRCH) {
			continue
		}
		if err != nil {
			return false, err
		}
		// comm 允许空格和右括号，其后的字段依次为 state、ppid、pgrp。
		stat := string(raw)
		fields := strings.Fields(stat[strings.LastIndexByte(stat, ')')+1:])
		if len(fields) >= 3 && fields[2] == group && fields[0] != "Z" && fields[0] != "X" {
			return true, nil
		}
	}
	return false, nil
}
