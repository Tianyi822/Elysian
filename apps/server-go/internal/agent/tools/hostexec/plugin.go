package hostexec

import (
	"context"
	"encoding/json"
	"errors"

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
			{"host_exec", "宿主信息、系统目录或命令输出直接使用 command，已有业务操作优先使用面板工具。" + domain.QueryScope() + "脚本用 script、interpreter、args，禁止联网或直接写入。可选 readDir 仅限 /var/lib/ely-agent/input，outputFile 指定 /var/lib/ely-agent/ 下新文件保存标准输出（同步执行，最多 64 KiB）。脚本和变更必须由本人逐次确认。background 可后台运行，用 host_process_output 查询、host_process_cancel 停止。", "execute", exec},
			{"host_process_output", "读取本次运行的宿主进程输出及状态。", "read", process},
			{"host_process_cancel", "确认后停止本次运行的宿主进程。", "write", process},
		} {
			descriptors = append(descriptors, tools.Descriptor{Name: spec.name, Description: spec.description, Parameters: spec.schema, Metadata: tools.Metadata{Domain: "host", Action: spec.name, Effect: spec.effect, Exposure: "agent", Version: "1", ReadOnly: spec.effect == "read", ResourceType: "platform", Default: true}, Handler: func(c *kardia.Context, args tools.Arguments) (any, error) {
				ctx := tools.Lifetime(c)
				id, run := tools.DispatchID(ctx), tools.AuthorizedRunID(ctx)
				if run == "" {
					return nil, errors.New("宿主终端需要任务身份")
				}
				consume := func() error { return tools.ConsumeBackend(ctx, id) }
				plan, human := grants(ctx)
				if spec.name == "host_exec" {
					raw, err := json.Marshal(args)
					if err != nil {
						return nil, err
					}
					return service.Execute(ctx, raw, domain.Dispatch{
						Run: run, ID: id, Plan: plan, Human: human, Consume: consume,
						Revalidate: func() error { return tools.Revalidate(ctx) },
					})
				}
				cancel := spec.name == "host_process_cancel"
				if cancel && human == nil {
					return nil, errors.New("取消进程需要本人确认")
				}
				if err := consume(); err != nil {
					return nil, err
				}
				processID, _ := tools.StringArg(args, "processId")
				return service.Output(ctx, run, processID, cancel)
			}})
		}
		if err := tools.RegisterAll(c, descriptors...); err != nil {
			return nil, err
		}
		return service.Close, nil
	}}
}
