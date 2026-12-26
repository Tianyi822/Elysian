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
	source    *hostMetricsSource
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
	src := defaultHostMetricsSource()
	f := &AgentFacade{prober: deps.prober, usage: deps.readUsage, metrics: deps.readMetrics, source: &src, authorize: deps.AgentAuthorize}
	if f.prober == nil {
		f.prober = prober{createTransport: deps.Transports.New, createCaddy: deps.CaddyAdmins.New, dockerSocket: deps.DockerSocket, caddySocket: deps.CaddySocket}
	}
	if f.usage == nil {
		f.usage = processMemoryUsage
	}
	return f
}

// Sample 在一次授权内读取进程和宿主采样。
// 面板顶栏 GET /api/platform/memory 携带 PanelScope，仅采进程内存以保持零阻塞；
// Agent 调用在 scope=process 或 scope=both 时补采面板进程 CPU，both 共用同一次 200ms 窗口。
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
	wantProcessCPU := wantProcess && seam.PanelScope(ctx) == ""
	src := defaultHostMetricsSource()
	if f.source != nil {
		src = *f.source
	}
	var procCPU *processCPUSample
	var hostSample *platformMetricsSample
	if wantProcessCPU || (wantHost && f.metrics == nil) {
		procCPU, hostSample, err = samplePlatformWindow(ctx, src, wantProcessCPU, wantHost && f.metrics == nil)
		if err != nil {
			return nil, nil, err
		}
	}
	if wantProcess {
		usageFn := f.usage
		if usageFn == nil {
			usageFn = processMemoryUsage
		}
		sample := sampleFromUsage(usageFn())
		sample.CPU = procCPU
		process = sample
	}
	if wantHost {
		if f.metrics != nil {
			host = f.metrics()
		} else if hostSample != nil {
			host = *hostSample
		}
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
