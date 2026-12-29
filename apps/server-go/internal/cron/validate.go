package cron

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"time"
	"unicode/utf8"

	"elysian/server/internal/contract"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

const (
	MaxJobNameLen       = 80
	MaxJobDescLen       = 500
	MaxInlineContentLen = 64 * 1024
	MaxFileArgs         = 64
	MaxFileArgLen       = 4 * 1024
	DefaultTimeoutSecs  = 600
	MinTimeoutSecs      = 5
	MaxTimeoutSecs      = 86400
	MaxEnvCount         = 50
	DefaultRunAs        = "root"
	DefaultOverlap      = "skip"
	ManagedUIDMin       = 1000
	ManagedUIDMax       = 60000
)

var (
	envKeyPattern    = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*$`)
	allowedRuntimes  = map[string]bool{"bash": true, "sh": true, "python3": true, "node": true}
	reservedAccounts = map[string]bool{
		"ely-agent":      true,
		"elysian-sqlite": true,
		"elysian-build":  true,
	}
	protectedEnvKeys = map[string]bool{
		"HOME":            true,
		"USER":            true,
		"LOGNAME":         true,
		"LD_PRELOAD":      true,
		"LD_LIBRARY_PATH": true,
		"LD_AUDIT":        true,
		"BASH_ENV":        true,
		"ENV":             true,
		"NODE_OPTIONS":    true,
		"PYTHONPATH":      true,
		"PYTHONSTARTUP":   true,
	}
)

// 仅字段缺省时保留零值，显式 null 或空串不得降级为无标识执行。
type runRequestID string

func (id *runRequestID) UnmarshalJSON(data []byte) error {
	var raw string
	if err := json.Unmarshal(data, &raw); err != nil {
		return err
	}
	if err := validateRunRequestID(raw); err != nil {
		return err
	}
	*id = runRequestID(raw)
	return nil
}

func validateRunRequestID(id string) error {
	if len(id) > MaxRequestIDLen || strings.TrimSpace(id) == "" || strings.ContainsAny(id, "\x00\r\n") {
		return shared.InvalidRequest("请求标识格式非法")
	}
	return nil
}

// JobMutationInput 创建或更新定时任务的业务输入。
type JobMutationInput struct {
	Name              string
	Description       string
	Enabled           *bool
	Schedule          string
	Payload           contract.CronPayload
	RunAs             string
	WorkingDir        string
	TimeoutSeconds    *int
	OverlapPolicy     string
	Env               []contract.CronEnvInput
	ExpectedUpdatedAt string
	ForAgent          bool
}

// StoredEnv 数据库内持有的环境变量记录；Secret 为 true 时仅允许在后端内部执行期使用。
type StoredEnv struct {
	Key    string `json:"key"`
	Value  string `json:"value"`
	Secret bool   `json:"secret"`
}

// ValidatedJob 校验与归一化后的定时任务配置。
type ValidatedJob struct {
	Name           string
	Description    string
	Enabled        bool
	Schedule       string
	Payload        contract.CronPayload
	RunAs          string
	WorkingDir     string
	TimeoutSeconds int
	OverlapPolicy  string
	Env            []StoredEnv
}

// ValidateJobInput 按规格 §4.1 逐项校验并归一化定时任务配置。
func ValidateJobInput(
	ctx context.Context,
	input JobMutationInput,
	existing *StoredJob,
	accounts seam.SystemAccounts,
	lookupBin func(string) (string, error),
) (ValidatedJob, error) {
	if lookupBin == nil {
		lookupBin = exec.LookPath
	}

	name := strings.TrimSpace(input.Name)
	if name == "" {
		return ValidatedJob{}, shared.InvalidRequest("任务名称不能为空")
	}
	if utf8.RuneCountInString(name) > MaxJobNameLen {
		return ValidatedJob{}, shared.InvalidRequest(fmt.Sprintf("任务名称不能超过 %d 个字符", MaxJobNameLen))
	}
	if strings.ContainsAny(name, "\x00\r\n") {
		return ValidatedJob{}, shared.InvalidRequest("任务名称不能包含换行或空字符")
	}

	desc := strings.TrimSpace(input.Description)
	if utf8.RuneCountInString(desc) > MaxJobDescLen {
		return ValidatedJob{}, shared.InvalidRequest(fmt.Sprintf("任务备注不能超过 %d 个字符", MaxJobDescLen))
	}
	if strings.ContainsRune(desc, '\x00') {
		return ValidatedJob{}, shared.InvalidRequest("任务备注不能包含空字符")
	}

	enabled := true
	if existing != nil {
		enabled = existing.Enabled
	}
	if input.Enabled != nil {
		enabled = *input.Enabled
	}

	sched, err := ParseSchedule(input.Schedule)
	if err != nil {
		return ValidatedJob{}, shared.InvalidRequest(err.Error())
	}
	if _, err := sched.NextAfter(time.Now()); err != nil {
		return ValidatedJob{}, shared.InvalidRequest(err.Error())
	}

	payload, err := validatePayload(input.Payload, lookupBin)
	if err != nil {
		return ValidatedJob{}, err
	}

	runAs, err := validateRunAs(ctx, input.RunAs, accounts)
	if err != nil {
		return ValidatedJob{}, err
	}

	workingDir, err := validateWorkingDir(input.WorkingDir)
	if err != nil {
		return ValidatedJob{}, err
	}

	timeoutSeconds := DefaultTimeoutSecs
	if input.TimeoutSeconds != nil {
		timeoutSeconds = *input.TimeoutSeconds
	}
	if timeoutSeconds < MinTimeoutSecs || timeoutSeconds > MaxTimeoutSecs {
		return ValidatedJob{}, shared.InvalidRequest(fmt.Sprintf("超时时间必须在 %d–%d 秒之间", MinTimeoutSecs, MaxTimeoutSecs))
	}

	overlapPolicy := strings.TrimSpace(input.OverlapPolicy)
	if overlapPolicy == "" {
		overlapPolicy = DefaultOverlap
	}
	if overlapPolicy != "skip" && overlapPolicy != "allow" {
		return ValidatedJob{}, shared.InvalidRequest("防重叠策略仅支持 skip 或 allow")
	}

	env, err := validateEnv(input.Env, existing, input.ForAgent)
	if err != nil {
		return ValidatedJob{}, err
	}

	return ValidatedJob{
		Name:           name,
		Description:    desc,
		Enabled:        enabled,
		Schedule:       sched.String(),
		Payload:        payload,
		RunAs:          runAs,
		WorkingDir:     workingDir,
		TimeoutSeconds: timeoutSeconds,
		OverlapPolicy:  overlapPolicy,
		Env:            env,
	}, nil
}

func validatePayload(p contract.CronPayload, lookupBin func(string) (string, error)) (contract.CronPayload, error) {
	mode := strings.TrimSpace(p.Mode)
	switch mode {
	case "inline":
		if p.FilePath != "" || p.Interpreter != "" || len(p.Args) > 0 {
			return contract.CronPayload{}, shared.InvalidRequest("内联模式不得同时设置 filePath、interpreter 或 args")
		}
		runtime := strings.TrimSpace(p.Runtime)
		if !allowedRuntimes[runtime] {
			return contract.CronPayload{}, shared.InvalidRequest("内联模式运行环境仅支持 bash、sh、python3 或 node")
		}
		if strings.TrimSpace(p.Content) == "" {
			return contract.CronPayload{}, shared.InvalidRequest("内联脚本内容不能为空")
		}
		if len(p.Content) > MaxInlineContentLen {
			return contract.CronPayload{}, shared.InvalidRequest("内联脚本内容不能超过 64 KiB")
		}
		if strings.ContainsRune(p.Content, '\x00') {
			return contract.CronPayload{}, shared.InvalidRequest("内联脚本内容不能包含空字符")
		}
		if _, err := lookupBin(runtime); err != nil {
			return contract.CronPayload{}, shared.InvalidRequest("宿主机未找到可用运行环境：" + runtime)
		}
		return contract.CronPayload{
			Mode:    "inline",
			Runtime: runtime,
			Content: p.Content,
		}, nil

	case "file":
		if p.Runtime != "" || p.Content != "" {
			return contract.CronPayload{}, shared.InvalidRequest("文件模式不得同时设置 runtime 或 content")
		}
		filePath := p.FilePath
		if filePath == "" {
			return contract.CronPayload{}, shared.InvalidRequest("文件模式必须填写脚本或可执行文件路径")
		}
		if strings.ContainsAny(filePath, "\x00\r\n") {
			return contract.CronPayload{}, shared.InvalidRequest("文件路径不能包含换行或空字符")
		}
		if !filepath.IsAbs(filePath) {
			return contract.CronPayload{}, shared.InvalidRequest("文件路径必须是绝对路径")
		}
		interpreter := strings.TrimSpace(p.Interpreter)
		if interpreter != "" && !allowedRuntimes[interpreter] {
			return contract.CronPayload{}, shared.InvalidRequest("文件解释器仅支持 bash、sh、python3 或 node")
		}
		if interpreter != "" {
			if _, err := lookupBin(interpreter); err != nil {
				return contract.CronPayload{}, shared.InvalidRequest("宿主机未找到可用解释器：" + interpreter)
			}
		}
		info, err := os.Stat(filePath)
		if err != nil {
			return contract.CronPayload{}, shared.InvalidRequest("目标脚本文件不存在或无法访问")
		}
		if !info.Mode().IsRegular() {
			return contract.CronPayload{}, shared.InvalidRequest("目标路径必须是普通文件")
		}
		if interpreter == "" && info.Mode().Perm()&0o111 == 0 {
			return contract.CronPayload{}, shared.InvalidRequest("未指定解释器时，目标文件须具备可执行权限")
		}
		if len(p.Args) > MaxFileArgs {
			return contract.CronPayload{}, shared.InvalidRequest(fmt.Sprintf("文件参数不能超过 %d 项", MaxFileArgs))
		}
		args := make([]string, len(p.Args))
		for i, arg := range p.Args {
			if len(arg) > MaxFileArgLen {
				return contract.CronPayload{}, shared.InvalidRequest("单个文件参数长度不能超过 4 KiB")
			}
			if strings.ContainsRune(arg, '\x00') {
				return contract.CronPayload{}, shared.InvalidRequest("文件参数不能包含空字符")
			}
			args[i] = arg
		}
		return contract.CronPayload{
			Mode:        "file",
			FilePath:    filePath,
			Interpreter: interpreter,
			Args:        args,
		}, nil

	default:
		return contract.CronPayload{}, shared.InvalidRequest("执行模式仅支持 inline 或 file")
	}
}

func validateRunAs(ctx context.Context, raw string, accounts seam.SystemAccounts) (string, error) {
	runAs := strings.TrimSpace(raw)
	if runAs == "" {
		return DefaultRunAs, nil
	}
	if strings.ContainsAny(runAs, "\x00\r\n \t") {
		return "", shared.InvalidRequest("执行账号名称非法")
	}
	if runAs == DefaultRunAs {
		return DefaultRunAs, nil
	}
	if reservedAccounts[runAs] {
		return "", shared.InvalidRequest("禁止使用面板或系统专用账号执行定时任务：" + runAs)
	}
	if accounts == nil {
		return "", shared.Unavailable("宿主账号校验通道不可用")
	}
	rec, err := accounts.PasswdByName(ctx, runAs)
	if err != nil {
		return "", fmt.Errorf("核验执行账号失败：%w", err)
	}
	if rec == nil {
		return "", shared.InvalidRequest("执行账号不存在：" + runAs)
	}
	// 裸机环境下的 elysian 面板专用账号禁止执行定时任务；开发容器普通登录账号 elysian 仍需通过 UID 与家目录检查。
	if rec.Name != runAs {
		return "", shared.InvalidRequest("执行账号身份不符")
	}
	if runAs == "elysian" && (filepath.Clean(rec.Home) == "/var/lib/elysian" || isNoLoginShell(rec.Shell)) {
		return "", shared.InvalidRequest("禁止使用面板专用账号执行定时任务：elysian")
	}
	if rec.UID < ManagedUIDMin || rec.UID > ManagedUIDMax {
		return "", shared.InvalidRequest("执行账号仅支持 root 或 UID 1000–60000 的普通宿主账号")
	}
	return runAs, nil
}

func isNoLoginShell(shell string) bool {
	base := filepath.Base(shell)
	return base == "nologin" || base == "false"
}

func validateWorkingDir(raw string) (string, error) {
	if raw == "" {
		return "", nil
	}
	if strings.ContainsAny(raw, "\x00\r\n") {
		return "", shared.InvalidRequest("工作目录不能包含换行或空字符")
	}
	if !filepath.IsAbs(raw) {
		return "", shared.InvalidRequest("工作目录必须是绝对路径")
	}
	return filepath.Clean(raw), nil
}

func validateEnv(inputs []contract.CronEnvInput, existing *StoredJob, forAgent bool) ([]StoredEnv, error) {
	existingSecrets := make(map[string]StoredEnv)
	if existing != nil {
		for _, item := range existing.Env {
			if item.Secret {
				existingSecrets[item.Key] = item
			}
		}
	}

	seen := make(map[string]bool, len(inputs))
	handledSecrets := make(map[string]bool, len(existingSecrets))
	result := make([]StoredEnv, 0, len(inputs)+len(existingSecrets))

	for _, item := range inputs {
		if !envKeyPattern.MatchString(item.Key) {
			return nil, shared.InvalidRequest("环境变量键名格式非法：" + item.Key)
		}
		if seen[item.Key] {
			return nil, shared.InvalidRequest("环境变量键名重复：" + item.Key)
		}
		seen[item.Key] = true
		if protectedEnvKeys[item.Key] {
			return nil, shared.InvalidRequest("禁止覆盖受保护的运行时环境变量：" + item.Key)
		}

		action := strings.TrimSpace(item.Action)
		if action != "" && action != "keep" && action != "replace" && action != "remove" {
			return nil, shared.InvalidRequest("敏感环境变量操作仅支持 keep、replace 或 remove")
		}
		if forAgent && item.Secret {
			return nil, shared.InvalidRequest("Ely 不可提交或修改敏感环境变量，请在定时任务面板中配置")
		}

		origSecret, wasSecret := existingSecrets[item.Key]
		if wasSecret && forAgent {
			return nil, shared.InvalidRequest("Ely 不可修改或覆盖敏感环境变量，请在定时任务面板中配置：" + item.Key)
		}

		if action == "remove" {
			if existing == nil {
				return nil, shared.InvalidRequest("新建任务不支持 remove 环境变量操作")
			}
			if wasSecret {
				handledSecrets[item.Key] = true
			}
			continue
		}

		if action == "keep" {
			if existing == nil {
				return nil, shared.InvalidRequest("新建任务不支持 keep 环境变量操作")
			}
			if !item.Secret {
				return nil, shared.InvalidRequest("仅敏感环境变量支持 keep 操作：" + item.Key)
			}
			if !wasSecret {
				return nil, shared.InvalidRequest("未找到可保留的敏感环境变量：" + item.Key)
			}
			handledSecrets[item.Key] = true
			result = append(result, origSecret)
			continue
		}

		if action == "replace" && existing == nil {
			return nil, shared.InvalidRequest("新建任务不支持 replace 环境变量操作")
		}

		if existing != nil && wasSecret && !item.Secret {
			return nil, shared.InvalidRequest("不可将敏感环境变量降级为普通变量，请明确指定 remove 或保留敏感标记：" + item.Key)
		}

		if strings.ContainsRune(item.Value, '\x00') {
			return nil, shared.InvalidRequest("环境变量值不能包含空字符：" + item.Key)
		}

		if item.Secret {
			if !wasSecret && action != "replace" && item.Value == "" {
				return nil, shared.InvalidRequest("敏感环境变量值不能为空：" + item.Key)
			}
			if action == "replace" && item.Value == "" {
				return nil, shared.InvalidRequest("敏感环境变量替换值不能为空：" + item.Key)
			}
			if wasSecret && action == "" {
				return nil, shared.InvalidRequest("更新敏感环境变量须明确指定 keep、replace 或 remove：" + item.Key)
			}
		}

		if wasSecret {
			handledSecrets[item.Key] = true
		}
		result = append(result, StoredEnv{
			Key:    item.Key,
			Value:  item.Value,
			Secret: item.Secret,
		})
	}

	// 自动保留未显式移除或替换的原有敏感项，防止编辑其他字段或 Ely 更新时误删密钥。
	if existing != nil {
		for _, item := range existing.Env {
			if item.Secret && !handledSecrets[item.Key] {
				result = append(result, item)
			}
		}
	}

	if len(result) > MaxEnvCount {
		return nil, shared.InvalidRequest(fmt.Sprintf("环境变量数量不能超过 %d 项", MaxEnvCount))
	}

	return result, nil
}
