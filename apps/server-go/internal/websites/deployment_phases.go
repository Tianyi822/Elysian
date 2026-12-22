package websites

import (
	"context"
	"errors"
	"fmt"
	"io"
	"strings"
	"time"
)

func conflictsWithDeployment(t *deploymentTask, id, name string) bool {
	if !activeDeployment(t.State) && t.State != "awaiting-config" {
		return false
	}
	return (id != "" && t.ProjectID == id) || (name != "" && t.Name == name)
}

func (m *deploymentManager) blocked(id, name string) bool {
	if m == nil {
		return false
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	for _, t := range m.tasks {
		if conflictsWithDeployment(t, id, name) {
			return true
		}
	}
	return false
}

func (m *deploymentManager) timed(id, name string, work func() error) error {
	start := time.Now()
	err := work()
	status := "passed"
	if err != nil {
		status = "failed"
	}
	if errors.Is(err, context.Canceled) {
		status = "cancelled"
	}
	phase := deploymentPhase{Name: name, Result: status, DurationMS: time.Since(start).Milliseconds()}
	m.log(id, fmt.Sprintf("%s %s，耗时 %d ms", name, status, phase.DurationMS))
	saveErr := m.mutate(id, func(t *deploymentTask) {
		t.Phases = append(t.Phases, phase)
	})
	return errors.Join(err, saveErr)
}

func (m *deploymentManager) prepareImages(ctx context.Context, id, runtime string) error {
	if runtime == "" {
		return nil
	}
	return m.timed(id, "准备运行和探测镜像", func() error {
		if err := m.engine.pull(ctx, runtime); err != nil {
			return err
		}
		if runtime != websiteProbeImage {
			return m.engine.pull(ctx, websiteProbeImage)
		}
		return nil
	})
}

type buildPlan struct {
	install, tests, build, export, artifact string
	integrated                              bool
}

type stepExit int

func (x stepExit) Error() string { return fmt.Sprintf("容器执行步骤失败，退出码 %d", x) }

// 仅保留有限诊断窗口。日志文本只帮助解释失败，测试结果取自引擎的退出状态。
type diagnostics struct{ tail string }

func (d *diagnostics) Write(b []byte) (int, error) {
	const limit = 32 << 10
	n := len(b)
	if n > limit {
		b = b[n-limit:]
	}
	d.tail += string(b)
	if len(d.tail) > limit {
		d.tail = d.tail[len(d.tail)-limit:]
	}
	return n, nil
}

func (d *diagnostics) explain(tool string, wrapper bool, err error) error {
	if err == nil {
		return nil
	}
	s := strings.ToLower(d.tail)
	has := func(keys ...string) bool {
		for _, k := range keys {
			if strings.Contains(s, k) {
				return true
			}
		}
		return false
	}
	if tool == "git" {
		switch {
		case has("tls", "ssl", "certificate", "gnutls"):
			return errors.New("Git 服务连接失败，请检查网络与证书环境")
		case has("authentication failed", "could not read username", "returned error: 401", "returned error: 403"):
			return errors.New("Git 仓库访问授权失败，请检查仓库权限和认证信息")
		case has("couldn't find remote ref", "not our ref"):
			return errors.New("Git 仓库未找到指定的引用或提交")
		default:
			return errors.New("Git 获取失败，请检查 HTTPS 地址、引用、认证与网络")
		}
	}
	if tool == "maven" && has("could not transfer artifact", "could not resolve dependencies", "non-resolvable parent pom", "pluginresolutionexception", "could not be resolved:") {
		return fmt.Errorf("Maven 依赖仓库访问失败：%w", err)
	}
	if wrapper && has("couldn't download", "failed to download", "could not download", "distributionurl", "wrapperdownloader", "mavenwrappermain", "sslhandshakeexception", "unknownhostexception", "unable to resolve host", "gradlewrappermain", "could not resolve host", "handshake failure", "failed to connect") {
		return fmt.Errorf("构建工具分发包获取失败：%w", err)
	}
	return err
}

func (m *deploymentManager) runBuild(ctx context.Context, id, container string, c projectCandidate, plan buildPlan, log io.Writer) error {
	if _, err := m.engine.json(ctx, "POST", "/containers/"+container+"/start", nil); err != nil {
		return err
	}
	prefix := "set -eu\ncd /app\n"
	switch c.Kind {
	case KindGo:
		prefix += "export GOTOOLCHAIN=local\n"
	case KindPython:
		prefix += "export PATH=/app/.venv/bin:$PATH\n"
	case KindNode:
		prefix += "export PATH=/app/.elysian-tools/npm/bin:$PATH\n"
	}
	for _, step := range []struct{ name, script string }{
		{"安装依赖", plan.install}, {"测试", plan.tests}, {"构建", plan.build}, {"导出产物", plan.export},
	} {
		if step.script == "" {
			if step.name != "测试" || !plan.integrated {
				if err := m.mutate(id, func(t *deploymentTask) {
					t.Phases = append(t.Phases, deploymentPhase{Name: step.name, Result: "skipped"})
				}); err != nil {
					return err
				}
			}
			continue
		}
		if err := m.mutate(id, func(t *deploymentTask) { t.Stage = step.name }); err != nil {
			return err
		}
		diag := &diagnostics{}
		err := m.timed(id, step.name, func() error {
			if _, err := fmt.Fprintf(log, "\n[%s开始]\n", step.name); err != nil {
				return err
			}
			err := m.engine.exec(ctx, container, []string{"sh", "-c", prefix + step.script}, io.MultiWriter(log, diag))
			if ctx.Err() != nil {
				return ctx.Err()
			}
			return err
		})
		if step.name == "测试" || (step.name == "构建" && plan.integrated) {
			result := "passed"
			if err != nil {
				result = "unknown"
				var exit stepExit
				if step.name == "测试" && errors.As(err, &exit) {
					result = "failed"
				}
			}
			if e := m.mutate(id, func(t *deploymentTask) {
				if t.TestResult == "pending" {
					t.TestResult = result
				}
			}); e != nil {
				return errors.Join(err, e)
			}
		}
		if err != nil {
			return fmt.Errorf("%s失败：%w", step.name, diag.explain(c.Tool, c.Wrapper, err))
		}
		if _, err = fmt.Fprintf(log, "\n[%s完成]\n", step.name); err != nil {
			return err
		}
	}
	return nil
}
