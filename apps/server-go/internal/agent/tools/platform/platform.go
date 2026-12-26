package platform

import (
	"context"
	"errors"

	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/tools"
	domain "elysian/server/internal/platform"
)

const ServiceName = "platform"

type Deps struct{ Facade *domain.AgentFacade }
type Config struct{}
type Service struct {
	kardia.Service
	deps Deps
}

func New(c *kardia.Context, deps Deps, _ Config) (*Service, error) {
	if deps.Facade == nil {
		return nil, errors.New("平台能力缺少共享域服务")
	}
	s := &Service{deps: deps}
	base, err := kardia.NewService(c, ServiceName, s, nil)
	if err != nil {
		return nil, err
	}
	s.Service = base
	descriptors := []tools.Descriptor{{
		Name: "platform_dependencies", Description: "现场读取 Docker 与 Caddy 依赖状态，不执行安装",
		Parameters: tools.Schema{Type: tools.SchemaObject},
		Metadata:   tools.Metadata{Domain: "platform", Action: "dependencies", Effect: "read", Exposure: "agent", ReadOnly: true, Default: true, Version: "1"},
		Handler: func(c *kardia.Context, _ tools.Arguments) (any, error) {
			return deps.Facade.Dependencies(tools.Lifetime(c))
		},
	}, {
		Name:        "platform_sample",
		Description: "读取平台运行采样：scope=process 读面板进程内存（RSS、Go 堆与 GC）与面板进程 CPU 使用率（约 200ms 采样窗口，含单核口径 cpu.usagePercent、折合全部核心占比 cpu.hostSharePercent 及累计 CPU 秒数，缺省）；scope=host 读运行环境内存、CPU 使用率与负载、磁盘挂载占用（约 200ms 采样窗口）；scope=both 共用同一次 200ms 采样窗口同时返回两者，查询平台占用或平台性能时使用。读数为 Linux 内核视角，容器内不代表物理宿主",
		Parameters: tools.Schema{Type: tools.SchemaObject, Properties: map[string]tools.Schema{
			"scope": {Type: tools.SchemaString, Enum: tools.EnumOf("process", "host", "both"), Description: "采样范围，缺省 process"},
		}},
		Metadata:    tools.Metadata{Domain: "platform", Action: "sample", Effect: "read", Exposure: "agent", ReadOnly: true, Default: true, Version: "2"},
		SearchNames: []string{"平台占用", "平台性能", "进程内存", "面板内存", "进程 CPU", "面板 CPU", "CPU 占比", "系统概览", "CPU 使用率", "系统负载", "磁盘占用"},
		Handler: func(c *kardia.Context, args tools.Arguments) (any, error) {
			scope, _ := tools.StringArg(args, "scope")
			wantProcess, wantHost, err := sampleScope(scope)
			if err != nil {
				return nil, err
			}
			ctx := tools.Lifetime(c)
			process, host, err := deps.Facade.Sample(ctx, wantProcess, wantHost)
			if err != nil {
				return nil, err
			}
			if wantProcess && wantHost {
				return map[string]any{"process": process, "host": host}, nil
			}
			if wantHost {
				return host, nil
			}
			return process, nil
		},
	}}
	if err := tools.RegisterAll(c, descriptors...); err != nil {
		return nil, errors.Join(err, s.Close(context.Background()))
	}
	return s, nil
}
func Plugin(deps Deps, cfg Config) *kardia.Plugin {
	return kardia.ServicePlugin(ServiceName, kardia.InjectMap{tools.ServiceName: nil}, func(c *kardia.Context, _ any) (any, error) { return New(c, deps, cfg) })
}
func From(c *kardia.Context) (*Service, error) { return tools.Use[*Service](c, ServiceName) }

// sampleScope 服务端强校验 scope 枚举：缺省取进程采样的轻量路径。
func sampleScope(scope string) (wantProcess, wantHost bool, err error) {
	switch scope {
	case "", "process":
		return true, false, nil
	case "host":
		return false, true, nil
	case "both":
		return true, true, nil
	default:
		return false, false, errors.New("scope 必须是 process、host 或 both")
	}
}
