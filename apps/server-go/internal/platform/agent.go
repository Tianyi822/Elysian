package platform

import (
	"context"
	"errors"

	"elysian/server/internal/seam"
)

type AgentFacade struct {
	prober    probeService
	usage     func() memoryUsage
	metrics   func() platformMetricsSample
	authorize func(context.Context) error
}

func NewAgentFacade(deps Deps) *AgentFacade {
	if deps.Transports == nil {
		deps.Transports = seam.NoopTransportFactory()
	}
	if deps.CaddyAdmins == nil {
		deps.CaddyAdmins = noopCaddyAdminFactory{}
	}
	if deps.DockerSocket == "" {
		deps.DockerSocket = defaultDockerSocketPath
	}
	if deps.CaddySocket == "" {
		deps.CaddySocket = defaultCaddySocketPath
	}
	f := &AgentFacade{prober: deps.prober, usage: deps.readUsage, metrics: deps.readMetrics, authorize: deps.AgentAuthorize}
	if f.prober == nil {
		f.prober = prober{createTransport: deps.Transports.New, createCaddy: deps.CaddyAdmins.New, dockerSocket: deps.DockerSocket, caddySocket: deps.CaddySocket}
	}
	if f.usage == nil {
		f.usage = processMemoryUsage
	}
	if f.metrics == nil {
		f.metrics = func() platformMetricsSample { return readHostMetrics(defaultHostMetricsSource()) }
	}
	return f
}

// Sample 在一次授权内读取进程和宿主采样。
func (f *AgentFacade) Sample(ctx context.Context, wantProcess, wantHost bool) (process any, host any, err error) {
	if err := ctx.Err(); err != nil {
		return nil, nil, err
	}
	if f == nil || f.authorize == nil {
		return nil, nil, errors.New("平台只读能力未授权")
	}
	if err := f.authorize(ctx); err != nil {
		return nil, nil, err
	}
	if wantProcess {
		process = sampleFromUsage(f.usage())
	}
	if wantHost {
		host = f.metrics()
	}
	return process, host, ctx.Err()
}

func (f *AgentFacade) Dependencies(ctx context.Context) (any, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if f == nil || f.authorize == nil {
		return nil, errors.New("平台只读能力未授权")
	}
	if err := f.authorize(ctx); err != nil {
		return nil, err
	}
	report := f.prober.Probe()
	if seam.PanelScope(ctx) != "" {
		return report, ctx.Err()
	}
	// 探测详情是引擎控制的文本。Agent 只接收状态。
	return map[string]any{"docker": report.Docker.State, "caddy": report.Caddy.State}, ctx.Err()
}
