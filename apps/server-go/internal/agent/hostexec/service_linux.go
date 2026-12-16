package hostexec

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"sync"
	"syscall"
	"time"
)

type Service struct {
	cred   *syscall.Credential
	cgroup string
	mu     sync.Mutex
	jobs   map[string]*process
	wg     sync.WaitGroup
	writes sync.Mutex
}
type process struct {
	run       string
	cancel    context.CancelFunc
	done      chan struct{}
	mu        sync.Mutex
	buf       bytes.Buffer
	stderr    bytes.Buffer
	exitCodes []int
	status    string
	truncated bool
}

func (p *process) Write(b []byte) (int, error) { return p.capture(&p.buf, b) }

type errorOutput struct{ p *process }

func (w errorOutput) Write(b []byte) (int, error) { return w.p.capture(&w.p.stderr, b) }

func (p *process) capture(dst *bytes.Buffer, b []byte) (int, error) {
	p.mu.Lock()
	defer p.mu.Unlock()
	limit := min(len(b), 65536-p.buf.Len()-p.stderr.Len())
	dst.Write(b[:limit])
	p.truncated = p.truncated || limit < len(b)
	return len(b), nil
}

func (p *process) result(id string) map[string]any {
	p.mu.Lock()
	defer p.mu.Unlock()
	data := map[string]any{"output": p.buf.String(), "status": p.status, "truncated": p.truncated}
	if id != "" {
		data["processId"] = id
	}
	if p.stderr.Len() != 0 {
		data["stderr"] = p.stderr.String()
	}
	if len(p.exitCodes) > 0 {
		data["exitCode"] = p.exitCodes[len(p.exitCodes)-1]
		if len(p.exitCodes) > 1 {
			data["exitCodes"] = p.exitCodes
		}
	}
	return data
}

func (p *process) finish(err error) {
	p.mu.Lock()
	defer p.mu.Unlock()
	switch {
	case errors.Is(err, context.Canceled):
		p.status = "cancelled"
	case errors.Is(err, context.DeadlineExceeded):
		p.status = "timed-out"
	case err != nil:
		p.status = "failed"
		if p.stderr.Len() == 0 {
			message := err.Error()
			n := min(len(message), 65536-p.buf.Len())
			p.stderr.WriteString(message[:n])
			p.truncated = p.truncated || n < len(message)
		}
	default:
		p.status = "completed"
	}
}

func Open(ctx context.Context) (*Service, error) {
	cred, err := ensureAccount(ctx)
	if err != nil {
		return nil, err
	}
	s := &Service{cred: cred, cgroup: "/sys/fs/cgroup", jobs: make(map[string]*process)}
	probe, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	out := &process{}
	if err := s.run(probe, Plan{Argv: []string{"/usr/bin/true"}}, out); err != nil {
		return nil, fmt.Errorf("隔离自检失败: %w %s", err, out.stderr.String())
	}
	return s, nil
}

func (s *Service) StopRun(run string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	for id, j := range s.jobs {
		if j.run == run {
			j.cancel()
			delete(s.jobs, id)
		}
	}
}

func (s *Service) Close(context.Context) error {
	s.mu.Lock()
	for _, j := range s.jobs {
		j.cancel()
	}
	s.jobs = nil
	s.mu.Unlock()
	s.wg.Wait()
	return nil
}

func (s *Service) Output(ctx context.Context, run, id string, cancel bool) (any, error) {
	s.mu.Lock()
	j := s.jobs[id]
	s.mu.Unlock()
	if j == nil || j.run != run {
		return nil, errors.New("当前任务中没有此进程")
	}
	if cancel {
		j.cancel()
		select {
		case <-j.done:
		case <-ctx.Done():
			return nil, errors.Join(ErrUnconfirmed, ctx.Err())
		}
	}
	return j.result(id), nil
}

// Dispatch binds the registry ticket to one operation and its immutable plan.
type Dispatch struct {
	Run, ID             string
	Plan                *Plan
	Human               *Approval
	Consume, Revalidate func() error
}

func (d Dispatch) Resolve(ctx context.Context, raw []byte) (Plan, error) {
	if d.Plan == nil || d.Run == "" || d.ID == "" {
		return Plan{}, errScope
	}
	plan, approval := d.Plan, d.Human
	actual, err := Prepare(ctx, raw)
	if err != nil || actual.Digest != plan.Digest {
		return Plan{}, errors.New("终端计划已变化，需重新提议")
	}
	if !actual.ReadOnly {
		if approval == nil || approval.Digest != actual.Digest || approval.Session == "" || approval.User == "" || approval.Epoch == "" {
			return Plan{}, errors.New("缺少本次人工确认")
		}
		expiry, err := time.Parse(time.RFC3339Nano, approval.ExpiresAt)
		if err != nil || !time.Now().Before(expiry) {
			return Plan{}, errors.New("人工确认已过期")
		}
	}
	return actual, nil
}

func (s *Service) verifyIdentity() error {
	if s.cred == nil {
		return errors.New("宿主终端未初始化")
	}
	current, err := accountCredentials()
	if err != nil || current.Uid != s.cred.Uid || current.Gid != s.cred.Gid || checkMarker(current) != nil {
		return errors.New("ely-agent 身份发生变化，宿主终端已停用")
	}
	return nil
}

func (s *Service) Execute(ctx context.Context, raw []byte, d Dispatch) (any, error) {
	run, id := d.Run, d.ID
	if plan := d.Plan; plan != nil && !plan.ReadOnly && (plan.Action != "script" || plan.OutputFile != "") {
		s.writes.Lock()
		defer s.writes.Unlock()
	}
	actual, err := d.Resolve(ctx, raw)
	if err != nil {
		return nil, err
	}
	if err := s.verifyIdentity(); err != nil {
		return nil, err
	}
	if err := d.Consume(); err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	revalidate := func() error {
		if err := s.verifyIdentity(); err != nil {
			return err
		}
		return d.Revalidate()
	}
	j := &process{run: run, status: "running"}
	if !actual.ReadOnly && actual.Action != "script" {
		if err := s.perform(ctx, actual, j, revalidate); err != nil {
			if !errors.Is(err, errScope) {
				return nil, errors.Join(ErrUnconfirmed, err)
			}
			return nil, err
		}
		return map[string]any{"output": j.buf.String(), "truncated": j.truncated, "status": "completed"}, nil
	}
	if !actual.Background {
		err := s.run(ctx, actual, j)
		j.finish(err)
		if err != nil && !actual.ReadOnly {
			// 脚本在只读沙箱中运行；失败时连同退出状态与错误输出交回调用方，
			// 不能被压成一条无法区分的内部错误。
			if actual.Action == "script" {
				return j.result(""), err
			}
			return nil, err
		}
		if actual.OutputFile != "" {
			if j.truncated {
				failure := errors.New("输出超过 64 KiB，未创建文件")
				if actual.Action == "script" {
					return j.result(""), failure
				}
				return nil, failure
			}
			if err := publishOutput(actual, j.buf.Bytes(), revalidate); err != nil {
				if actual.Action == "script" {
					return j.result(""), err
				}
				return nil, err
			}
		}
		return j.result(""), nil
	}
	s.mu.Lock()
	// Cancel cancels the run before StopRun takes this lock.
	if err := ctx.Err(); err != nil {
		s.mu.Unlock()
		return nil, err
	}
	if len(s.jobs) >= 32 {
		for key, job := range s.jobs {
			job.mu.Lock()
			finished := job.status != "running"
			job.mu.Unlock()
			if finished {
				delete(s.jobs, key)
				break
			}
		}
	}
	if s.jobs == nil || len(s.jobs) >= 32 || s.jobs[id] != nil {
		s.mu.Unlock()
		return nil, errors.New("终端已停用或进程已达上限")
	}
	child, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	j.cancel, j.done = cancel, make(chan struct{})
	s.jobs[id] = j
	s.wg.Add(1)
	s.mu.Unlock()
	go func() {
		defer s.wg.Done()
		defer close(j.done)
		defer cancel()
		j.finish(s.run(child, actual, j))
	}()
	return s.Output(ctx, run, id, false)
}
