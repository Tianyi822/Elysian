package cron

import (
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"syscall"
	"time"

	"elysian/server/internal/contract"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
	"elysian/server/internal/tasklog"
)

const (
	// MaxRunLogBytes 单次定时执行日志的硬上限（2 MiB）。
	MaxRunLogBytes int64 = 2 << 20

	defaultCancelGrace  = 2 * time.Second
	progressFlushPeriod = 500 * time.Millisecond
	cleanDefaultPath    = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
)

// RunResult 单次子进程执行完成后的结算结果。
type RunResult struct {
	Status       string
	ExitCode     *int
	ErrorSummary *string
	LogBytes     int64
	LogTruncated bool
}

// Runner 抽象定时任务单次执行能力，便于调度器在测试中注入可控实现。
type Runner interface {
	Execute(ctx context.Context, job StoredJob, runID string, logPath string, onProgress func(bytes int64, truncated bool)) RunResult
}

// HostRunner 在宿主机上通过独立进程组与干净环境变量执行定时任务。
type HostRunner struct {
	accounts    seam.SystemAccounts
	groupIDs    func(context.Context, string) ([]uint32, error)
	cancelGrace time.Duration
	maxLogBytes int64
}

// NewHostRunner 构造宿主定时任务执行器。
func NewHostRunner(accounts seam.SystemAccounts, groupIDs func(context.Context, string) ([]uint32, error)) Runner {
	return &HostRunner{
		accounts:    accounts,
		groupIDs:    groupIDs,
		cancelGrace: defaultCancelGrace,
		maxLogBytes: MaxRunLogBytes,
	}
}

// Execute 执行单次定时任务，合并捕获脱敏后的 stdout/stderr 并保证退出前回收整个进程组。
func (r *HostRunner) Execute(
	ctx context.Context,
	job StoredJob,
	_ string,
	logPath string,
	onProgress func(bytes int64, truncated bool),
) RunResult {
	timeoutSecs := job.TimeoutSeconds
	if timeoutSecs <= 0 {
		timeoutSecs = DefaultTimeoutSecs
	}
	execCtx, cancelTimeout := context.WithTimeout(ctx, time.Duration(timeoutSecs)*time.Second)
	defer cancelTimeout()

	if res, done := contextEndResult(execCtx, 0, false); done {
		return res
	}

	rec, err := r.resolveAccount(execCtx, job.RunAs)
	if err != nil {
		if res, done := contextEndResult(execCtx, 0, false); done {
			return res
		}
		return failedResult(err.Error(), 0, false)
	}

	workDir, err := resolveWorkingDir(job.WorkingDir, rec.Home)
	if err != nil {
		return failedResult(err.Error(), 0, false)
	}

	cmd, err := buildCommand(execCtx, job.Payload)
	if err != nil {
		return failedResult(err.Error(), 0, false)
	}
	cmd.Dir = workDir
	cmd.Env = buildCleanEnv(rec.Name, rec.Home, job.Env)

	sysAttr := &syscall.SysProcAttr{Setpgid: true}
	if rec.UID != os.Geteuid() {
		cred, err := r.buildCredential(execCtx, rec)
		if err != nil {
			if res, done := contextEndResult(execCtx, 0, false); done {
				return res
			}
			return failedResult(err.Error(), 0, false)
		}
		sysAttr.Credential = cred
	}
	cmd.SysProcAttr = sysAttr

	var (
		killMu    sync.Mutex
		killTimer *time.Timer
		waitDone  bool
	)
	grace := r.cancelGrace
	if grace <= 0 {
		grace = defaultCancelGrace
	}
	cmd.Cancel = func() error {
		if cmd.Process == nil {
			return nil
		}
		pid := cmd.Process.Pid
		killMu.Lock()
		if !waitDone && killTimer == nil {
			killTimer = time.AfterFunc(grace, func() {
				killMu.Lock()
				defer killMu.Unlock()
				if waitDone {
					return
				}
				_ = syscall.Kill(-pid, syscall.SIGKILL)
			})
		}
		killMu.Unlock()
		err := syscall.Kill(-pid, syscall.SIGTERM)
		if errors.Is(err, syscall.ESRCH) {
			return os.ErrProcessDone
		}
		return err
	}
	cmd.WaitDelay = grace + time.Second

	if err := os.MkdirAll(filepath.Dir(logPath), 0o700); err != nil {
		return failedResult("创建执行日志目录失败", 0, false)
	}
	logFile, err := tasklog.OpenAppend(logPath)
	if err != nil {
		return failedResult("打开执行日志文件失败", 0, false)
	}
	defer func() { _ = logFile.Close() }()

	logWriter := NewRedactLimitWriter(logFile, extractSecrets(job.Env), r.maxLogBytes)
	cmd.Stdout = logWriter
	cmd.Stderr = logWriter

	if err := cmd.Start(); err != nil {
		_ = logWriter.Flush()
		logBytes := logWriter.WrittenBytes()
		logTruncated := logWriter.Truncated()
		if res, done := contextEndResult(execCtx, logBytes, logTruncated); done {
			return res
		}
		return failedResult(sanitizeStartError(err), logBytes, logTruncated)
	}

	progressStop := make(chan struct{})
	var progressDone chan struct{}
	if onProgress != nil {
		progressDone = make(chan struct{})
		go func() {
			defer close(progressDone)
			ticker := time.NewTicker(progressFlushPeriod)
			defer ticker.Stop()
			var lastBytes int64 = -1
			var lastTrunc bool
			for {
				select {
				case <-progressStop:
					return
				case <-ticker.C:
					b := logWriter.WrittenBytes()
					tr := logWriter.Truncated()
					if b != lastBytes || tr != lastTrunc {
						lastBytes, lastTrunc = b, tr
						onProgress(b, tr)
					}
				}
			}
		}()
	}

	waitErr := cmd.Wait()

	killMu.Lock()
	waitDone = true
	if killTimer != nil {
		killTimer.Stop()
	}
	killMu.Unlock()

	close(progressStop)
	if progressDone != nil {
		<-progressDone
	}

	flushErr := logWriter.Flush()
	logBytes := logWriter.WrittenBytes()
	logTruncated := logWriter.Truncated()

	if res, done := contextEndResult(execCtx, logBytes, logTruncated); done {
		return res
	}

	if waitErr == nil {
		if flushErr != nil {
			return failedResult("写入执行日志失败", logBytes, logTruncated)
		}
		code := 0
		return RunResult{Status: "succeeded", ExitCode: &code, LogBytes: logBytes, LogTruncated: logTruncated}
	}

	var exitErr *exec.ExitError
	if errors.As(waitErr, &exitErr) {
		code := exitErr.ExitCode()
		if code >= 0 {
			msg := fmt.Sprintf("命令退出，状态码 %d", code)
			return RunResult{Status: "failed", ExitCode: &code, ErrorSummary: &msg, LogBytes: logBytes, LogTruncated: logTruncated}
		}
		msg := "执行进程被信号终止"
		return RunResult{Status: "failed", ErrorSummary: &msg, LogBytes: logBytes, LogTruncated: logTruncated}
	}

	return failedResult("执行进程异常结束", logBytes, logTruncated)
}

func (r *HostRunner) resolveAccount(ctx context.Context, raw string) (*seam.PasswdRecord, error) {
	runAs := strings.TrimSpace(raw)
	if runAs == "" {
		runAs = DefaultRunAs
	}
	if strings.ContainsAny(runAs, "\x00\r\n \t") {
		return nil, shared.InvalidRequest("执行账号名称非法")
	}
	if reservedAccounts[runAs] {
		return nil, shared.InvalidRequest("禁止使用面板或系统专用账号执行定时任务：" + runAs)
	}
	if runAs == DefaultRunAs {
		if r.accounts != nil {
			rec, err := r.accounts.PasswdByName(ctx, DefaultRunAs)
			if err != nil {
				return nil, errors.New("核验执行账号失败")
			}
			if rec != nil {
				if rec.Name != DefaultRunAs || rec.UID != 0 || rec.GID != 0 {
					return nil, errors.New("执行账号身份不符")
				}
				return rec, nil
			}
		}
		home := "/root"
		if os.Geteuid() != 0 {
			if userHome, err := os.UserHomeDir(); err == nil && userHome != "" {
				home = userHome
			}
		}
		return &seam.PasswdRecord{Name: DefaultRunAs, UID: 0, GID: 0, Home: home}, nil
	}

	if r.accounts == nil {
		return nil, shared.Unavailable("宿主账号校验通道不可用")
	}
	rec, err := r.accounts.PasswdByName(ctx, runAs)
	if err != nil {
		return nil, errors.New("核验执行账号失败")
	}
	if rec == nil {
		return nil, shared.InvalidRequest("执行账号不存在：" + runAs)
	}
	if rec.Name != runAs {
		return nil, errors.New("执行账号身份不符")
	}
	if runAs == "elysian" && (filepath.Clean(rec.Home) == "/var/lib/elysian" || isNoLoginShell(rec.Shell)) {
		return nil, shared.InvalidRequest("禁止使用面板专用账号执行定时任务：elysian")
	}
	if rec.UID < ManagedUIDMin || rec.UID > ManagedUIDMax {
		return nil, shared.InvalidRequest("执行账号仅支持 root 或 UID 1000–60000 的普通宿主账号")
	}
	return rec, nil
}

func (r *HostRunner) buildCredential(ctx context.Context, rec *seam.PasswdRecord) (*syscall.Credential, error) {
	if rec.UID < 0 || rec.GID < 0 || uint64(rec.GID) >= 1<<32-1 {
		return nil, shared.InvalidRequest("执行账号 UID/GID 非法")
	}
	if r.groupIDs == nil {
		return nil, errors.New("宿主账号组校验通道不可用")
	}
	groups, err := r.groupIDs(ctx, rec.Name)
	if err != nil || len(groups) == 0 || groups[0] != uint32(rec.GID) {
		return nil, errors.New("核验执行账号所属组失败")
	}
	// 两次 NSS 查询之间账号可能已被重新创建。
	current, err := r.accounts.PasswdByName(ctx, rec.Name)
	if err != nil || current == nil || current.Name != rec.Name || current.UID != rec.UID || current.GID != rec.GID {
		return nil, errors.New("执行账号身份已变化")
	}
	return &syscall.Credential{Uid: uint32(rec.UID), Gid: uint32(rec.GID), Groups: groups}, nil
}

func resolveWorkingDir(raw, home string) (string, error) {
	if raw != "" {
		if strings.ContainsAny(raw, "\x00\r\n") || !filepath.IsAbs(raw) {
			return "", shared.InvalidRequest("工作目录必须是合法的绝对路径")
		}
		clean := filepath.Clean(raw)
		info, err := os.Stat(clean)
		if err != nil || !info.IsDir() {
			return "", shared.InvalidRequest("工作目录不存在或无法访问")
		}
		return clean, nil
	}
	if home != "" {
		if info, err := os.Stat(home); err == nil && info.IsDir() {
			return home, nil
		}
	}
	return "/", nil
}

func buildCommand(ctx context.Context, payload contract.CronPayload) (*exec.Cmd, error) {
	switch payload.Mode {
	case "inline":
		runtime := strings.TrimSpace(payload.Runtime)
		if !allowedRuntimes[runtime] {
			return nil, shared.InvalidRequest("内联模式运行环境仅支持 bash、sh、python3 或 node")
		}
		flag := "-s"
		if runtime == "python3" || runtime == "node" {
			flag = "-"
		}
		cmd := exec.CommandContext(ctx, runtime, flag)
		cmd.Stdin = strings.NewReader(payload.Content)
		return cmd, nil

	case "file":
		if payload.FilePath == "" || strings.ContainsAny(payload.FilePath, "\x00\r\n") || !filepath.IsAbs(payload.FilePath) {
			return nil, shared.InvalidRequest("目标脚本路径必须是合法的绝对路径")
		}
		info, err := os.Stat(payload.FilePath)
		if err != nil || !info.Mode().IsRegular() {
			return nil, shared.InvalidRequest("目标脚本文件不存在或不是普通文件")
		}
		interp := strings.TrimSpace(payload.Interpreter)
		if interp == "" {
			if info.Mode().Perm()&0o111 == 0 {
				return nil, shared.InvalidRequest("未指定解释器时，目标文件须具备可执行权限")
			}
			return exec.CommandContext(ctx, payload.FilePath, payload.Args...), nil
		}
		if !allowedRuntimes[interp] {
			return nil, shared.InvalidRequest("文件解释器仅支持 bash、sh、python3 或 node")
		}
		args := make([]string, 0, len(payload.Args)+1)
		args = append(args, payload.FilePath)
		args = append(args, payload.Args...)
		return exec.CommandContext(ctx, interp, args...), nil

	default:
		return nil, shared.InvalidRequest("执行模式仅支持 inline 或 file")
	}
}

func buildCleanEnv(runAs, home string, custom []StoredEnv) []string {
	if home == "" {
		home = "/"
	}
	envMap := map[string]string{
		"HOME":    home,
		"USER":    runAs,
		"LOGNAME": runAs,
		"PATH":    cleanDefaultPath,
	}
	for _, item := range custom {
		envMap[item.Key] = item.Value
	}
	keys := make([]string, 0, len(envMap))
	for k := range envMap {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	out := make([]string, 0, len(keys))
	for _, k := range keys {
		out = append(out, k+"="+envMap[k])
	}
	return out
}

func extractSecrets(envs []StoredEnv) []string {
	var secrets []string
	for _, item := range envs {
		if item.Secret && len(item.Value) >= minSecretRedactLen {
			secrets = append(secrets, item.Value)
		}
	}
	return secrets
}

func contextEndResult(ctx context.Context, logBytes int64, truncated bool) (RunResult, bool) {
	if ctx.Err() == nil {
		return RunResult{}, false
	}
	if errors.Is(ctx.Err(), context.DeadlineExceeded) {
		msg := "执行超过超时限制，已终止进程组"
		return RunResult{Status: "timed_out", ErrorSummary: &msg, LogBytes: logBytes, LogTruncated: truncated}, true
	}
	msg := "执行已取消"
	return RunResult{Status: "cancelled", ErrorSummary: &msg, LogBytes: logBytes, LogTruncated: truncated}, true
}

func failedResult(summary string, logBytes int64, truncated bool) RunResult {
	msg := summary
	return RunResult{
		Status:       "failed",
		ErrorSummary: &msg,
		LogBytes:     logBytes,
		LogTruncated: truncated,
	}
}

func sanitizeStartError(err error) string {
	switch {
	case errors.Is(err, exec.ErrNotFound):
		return "宿主机未找到可用运行环境"
	case os.IsPermission(err):
		return "没有权限执行目标文件"
	default:
		return "启动执行进程失败"
	}
}
