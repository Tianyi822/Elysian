package hostexec

import (
	"context"
	"encoding/json"
	"errors"
	"strings"

	domain "elysian/server/internal/agent/hostexec"
	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/tools"
)

type Grants func(context.Context) (*domain.Plan, *domain.Approval)

type executor interface {
	Execute(context.Context, []byte, domain.Dispatch) (any, error)
	Output(context.Context, string, string, bool) (any, error)
	Close(context.Context) error
}

func noEffectFailure(code, message, stage string, notStarted bool) *tools.BusinessError {
	execution := "finished"
	if notStarted {
		execution = "not-started"
	}
	return &tools.BusinessError{
		Code: code, Message: message, NoBusinessEffect: true,
		Evidence: &tools.ExecutionEvidence{Execution: execution, Changes: "none", Recovery: "correct", Stage: stage},
	}
}

func hostExecFailure(plan *domain.Plan, err error, consumed, consumeFailed bool) error {
	if err == nil {
		return nil
	}
	if consumeFailed || errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) || errors.Is(err, domain.ErrUnconfirmed) || errors.Is(err, domain.ErrIsolation) {
		return err
	}
	if !consumed {
		message := "宿主终端操作未执行"
		if text := strings.TrimSpace(err.Error()); text != "" {
			message = text + "；本次操作未执行"
		}
		return noEffectFailure("host-exec-rejected", message, "host-preflight", true)
	}
	if plan != nil && plan.Action == "script" {
		message := "脚本执行失败，未产生业务变更"
		if text := strings.TrimSpace(err.Error()); text != "" {
			message = "脚本执行失败：" + text + "，未产生业务变更"
		}
		return noEffectFailure("host-script-failed", message, "host-script", false)
	}
	if plan != nil && plan.ReadOnly {
		message := "宿主只读查询失败"
		if text := strings.TrimSpace(err.Error()); text != "" {
			message += "：" + text
		}
		return noEffectFailure("host-query-failed", message, "host-query", false)
	}
	return err
}

func Plugin(service executor, grants Grants) *kardia.Plugin {
	return &kardia.Plugin{Name: "host", Inject: kardia.InjectMap{tools.ServiceName: nil}, Apply: func(c *kardia.Context, _ any) (kardia.Disposable, error) {
		str := tools.Schema{Type: tools.SchemaString}
		process := tools.Schema{Type: tools.SchemaObject, Properties: map[string]tools.Schema{"processId": str}, Required: []string{"processId"}}
		exec := tools.Schema{Type: tools.SchemaObject, Properties: map[string]tools.Schema{
			"command": str, "script": str, "readDir": str, "outputFile": str, "interpreter": {Type: tools.SchemaString, Enum: tools.EnumOf("bash", "node", "python")}, "args": {Type: tools.SchemaArray, Items: &str}, "background": {Type: tools.SchemaBoolean},
		}}
		var descriptors []tools.Descriptor
		for _, spec := range []struct {
			name, description, effect string
			schema                    tools.Schema
		}{
			{"host_exec", "宿主信息、系统目录或命令输出直接使用 command，已有业务操作优先使用面板工具。" + domain.QueryScope() + "脚本用 script、interpreter、args，仅在只读沙箱中运行，只能读取运行库和公开系统信息（不能列 /boot/grub 等宿主目录，列目录请用 command 的 ls），禁止联网或直接写入。可选 readDir 仅限 /var/lib/ely-agent/input，outputFile 指定 /var/lib/ely-agent/ 下新文件保存标准输出（同步执行，最多 64 KiB）。脚本和变更必须由本人逐次确认。background 可后台运行，用 host_process_output 查询、host_process_cancel 停止。", "execute", exec},
			{"host_process_output", "读取本次运行的宿主进程输出及状态。", "read", process},
			{"host_process_cancel", "确认后停止本次运行的宿主进程。", "write", process},
		} {
			descriptors = append(descriptors, tools.Descriptor{Name: spec.name, Description: spec.description, Parameters: spec.schema, Metadata: tools.Metadata{Domain: "host", Action: spec.name, Effect: spec.effect, Exposure: "agent", Version: "1", ReadOnly: spec.effect == "read", ResourceType: "platform", Default: true}, Handler: func(c *kardia.Context, args tools.Arguments) (any, error) {
				ctx := tools.Lifetime(c)
				id, run := tools.DispatchID(ctx), tools.AuthorizedRunID(ctx)
				if run == "" {
					return nil, errors.New("宿主终端需要任务身份")
				}
				plan, human := grants(ctx)
				if spec.name == "host_exec" {
					raw, err := json.Marshal(args)
					if err != nil {
						return nil, err
					}
					consumed, consumeFailed := false, false
					consume := func() error {
						if err := tools.ConsumeBackend(ctx, id); err != nil {
							consumeFailed = true
							return err
						}
						consumed = true
						return nil
					}
					result, err := service.Execute(ctx, raw, domain.Dispatch{
						Run: run, ID: id, Plan: plan, Human: human, Consume: consume,
						Revalidate: func() error { return tools.Revalidate(ctx) },
					})
					if err != nil {
						return result, hostExecFailure(plan, err, consumed, consumeFailed)
					}
					return result, nil
				}
				cancel := spec.name == "host_process_cancel"
				if cancel && human == nil {
					return nil, errors.New("取消进程需要本人确认")
				}
				if err := tools.ConsumeBackend(ctx, id); err != nil {
					return nil, err
				}
				processID, _ := tools.StringArg(args, "processId")
				result, err := service.Output(ctx, run, processID, cancel)
				if err != nil {
					if errors.Is(err, domain.ErrUnconfirmed) || errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) {
						return nil, err
					}
					message := strings.TrimSpace(err.Error())
					if message == "" {
						message = "当前任务中没有此进程"
					}
					return nil, noEffectFailure("host-process-missing", message, "host-process", false)
				}
				return result, nil
			}})
		}
		if err := tools.RegisterAll(c, descriptors...); err != nil {
			return nil, err
		}
		return service.Close, nil
	}}
}
