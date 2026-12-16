package hostexec

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"syscall"
	"time"
)

func (s *Service) run(ctx context.Context, p Plan, out *process) error {
	if p.ReadOnly {
		timeout := 30 * time.Second
		if p.Argv[0] == "/usr/bin/du" {
			timeout = 10 * time.Second
		}
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, timeout)
		defer cancel()
	}
	err := s.launch(ctx, p, out)
	if ctx.Err() != nil {
		return ctx.Err()
	}
	return err
}

// Start the consumer first and close the parent's writer immediately so EOF
// is observable. Keep the reader open until the consumer has been reaped:
// PID 1 in the sandbox may get EPIPE instead of SIGPIPE when head finishes.
func runStages(first, filter *exec.Cmd, p Plan, out *process) error {
	first.Stdout, first.Stderr = out, errorOutput{out}
	if p.OutputFile != "" {
		first.Stderr = io.Discard
	}
	var upstream, downstream error
	var stoppedEarly bool
	if filter == nil {
		upstream = first.Run()
	} else {
		reader, writer, err := os.Pipe()
		if err != nil {
			return err
		}
		filter.Stdin, filter.Stdout, filter.Stderr = reader, out, errorOutput{out}
		first.Stdout = writer
		if err = filter.Start(); err != nil {
			reader.Close()
			writer.Close()
			return err
		}
		if p.Filter[0] == "/usr/bin/head" {
			defer reader.Close()
		} else {
			reader.Close()
		}
		err = first.Start()
		writer.Close()
		if err != nil {
			filter.Process.Kill()
			filter.Wait()
			return err
		}
		downstream = filter.Wait()
		if downstream != nil || p.Filter[0] == "/usr/bin/head" {
			stoppedEarly = first.Process.Kill() == nil
		}
		upstream = first.Wait()
	}
	out.mu.Lock()
	defer out.mu.Unlock()
	if first.ProcessState == nil {
		return upstream
	}
	code := stageCode(first.ProcessState)
	out.exitCodes = []int{code}
	if filter != nil {
		next := stageCode(filter.ProcessState)
		out.exitCodes = append(out.exitCodes, next)
		if next == 0 && stoppedEarly && out.stderr.Len() == 0 && code == 128+int(syscall.SIGKILL) {
			upstream = nil
		}
		downstream = stageError(p.Filter, next, downstream, out.stderr.Len() == 0)
	}
	upstream = stageError(p.Argv, code, upstream, out.stderr.Len() == 0)
	return errors.Join(upstream, downstream)
}

func stageCode(state *os.ProcessState) int {
	if status := state.Sys().(syscall.WaitStatus); status.Signaled() {
		return 128 + int(status.Signal())
	}
	return state.ExitCode()
}

func stageError(argv []string, code int, err error, quiet bool) error {
	if err == nil {
		return nil
	}
	name := filepath.Base(argv[0])
	if quiet {
		switch name {
		case "grep", "pgrep":
			if code == 1 {
				return nil
			}
		case "systemctl":
			switch argv[1] {
			case "is-active", "is-failed":
				if code == 1 || code == 3 || code == 4 {
					return nil
				}
			case "is-enabled":
				if code == 1 {
					return nil
				}
			}
		}
	}
	return fmt.Errorf("%s: %w", name, err)
}
