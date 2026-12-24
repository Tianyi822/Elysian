// 面板维护能力的测试：Host 与 Source 都是替身，不跑 systemctl、不访问 GitHub。
package panel

import (
	"context"
	"fmt"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/agent/kardia"
	"elysian/server/internal/agent/tools"
	"elysian/server/internal/config"
	domainpanel "elysian/server/internal/panel"
	"elysian/server/internal/seam"
)

// fakeHost 是 panel.Host 的替身：只记录调用，一切动作都成功。
type fakeHost struct {
	available bool
}

func (f *fakeHost) Available() bool { return f.available }

func (f *fakeHost) Preflight(context.Context, config.PanelNetwork, config.PanelNetwork) error {
	return nil
}

func (f *fakeHost) Dispatch(context.Context, string, string) error { return nil }

func (f *fakeHost) ProbeWorker(context.Context, string) domainpanel.WorkerStatus {
	return domainpanel.WorkerDead
}

func (f *fakeHost) PrepareRelease(context.Context, string, string, string) (string, error) {
	return "", nil
}

func (f *fakeHost) Stop(context.Context) error  { return nil }
func (f *fakeHost) Start(context.Context) error { return nil }

func (f *fakeHost) Healthy(context.Context, config.PanelNetwork, string) error { return nil }

func (f *fakeHost) Rules(context.Context) ([]string, error) { return nil, nil }

func (f *fakeHost) AddRule(context.Context, string) error    { return nil }
func (f *fakeHost) DeleteRule(context.Context, string) error { return nil }

func (f *fakeHost) VerifyRules(context.Context, config.PanelNetwork) error { return nil }

// fakeSource 是 panel.Source 的替身：返回固定的上游事实并记录请求参数。
type fakeSource struct {
	update      domainpanel.Update
	releases    []domainpanel.ReleaseLog
	err         error
	gotChannel  domainpanel.UpdateChannel
	gotLimit    int
	downloadErr error
}

func (f *fakeSource) Check(_ context.Context, channel domainpanel.UpdateChannel) (domainpanel.Update, error) {
	f.gotChannel = channel
	if f.err != nil {
		return domainpanel.Update{}, f.err
	}
	return f.update, nil
}

func (f *fakeSource) Releases(_ context.Context, limit int) ([]domainpanel.ReleaseLog, error) {
	f.gotLimit = limit
	if f.err != nil {
		return nil, f.err
	}
	return f.releases, nil
}

func (f *fakeSource) Download(context.Context, string, string) error { return f.downloadErr }

func install(t *testing.T, deps Deps, cfg Config) (*kardia.Context, *tools.Registry) {
	t.Helper()
	root := kardia.NewContext()
	fibers, err := tools.Install(context.Background(), root, tools.Plugin, Plugin(deps, cfg))
	if err != nil {
		t.Fatalf("装载失败：%v", err)
	}
	t.Cleanup(func() {
		for i := len(fibers) - 1; i >= 0; i-- {
			if err := fibers[i].Dispose(context.Background()); err != nil {
				t.Errorf("销毁失败：%v", err)
			}
		}
	})
	registry, err := tools.RegistryFrom(root)
	if err != nil {
		t.Fatalf("取注册表失败：%v", err)
	}
	return root, registry
}

// manager 拼一个只指向临时目录的面板管理器：任务台账落在 t.TempDir()，测试结束
// 由 testing 统一删除。
func manager(t *testing.T, host domainpanel.Host, source domainpanel.Source) domainpanel.Manager {
	t.Helper()
	return domainpanel.Manager{
		Store:      domainpanel.Store{Root: t.TempDir()},
		Host:       host,
		Source:     source,
		Ports:      config.DefaultPanelNetwork(),
		Enabled:    true,
		Executable: "/usr/local/bin/elysian",
	}
}

func TestPanelInfoReportsAvailability(t *testing.T) {
	root, registry := install(t, Deps{Manager: manager(t, &fakeHost{available: true}, &fakeSource{})}, Config{})

	value, err := registry.Execute(root, "panel_info", nil)
	if err != nil {
		t.Fatalf("执行失败：%v", err)
	}
	info, ok := value.(domainpanel.Info)
	if !ok {
		t.Fatalf("返回值类型不符：%T", value)
	}
	if !info.Available || info.Reason != "" {
		t.Fatalf("维护能力应可用：%v", info)
	}
	if info.Ports.FrontendPort != config.DefaultPanelNetwork().FrontendPort {
		t.Fatalf("端口应来自注入的配置：%v", info.Ports)
	}
	if info.ActiveTask != nil || info.LastTask != nil {
		t.Fatalf("空台账不应带任务：%v", info)
	}
}

func TestPanelInfoReportsUnavailableWithReason(t *testing.T) {
	manager := manager(t, &fakeHost{available: false}, &fakeSource{})
	manager.Enabled = false
	root, registry := install(t, Deps{Manager: manager}, Config{})

	value, err := registry.Execute(root, "panel_info", nil)
	if err != nil {
		t.Fatalf("不可用不是错误：%v", err)
	}
	info := value.(domainpanel.Info)
	if info.Available || strings.TrimSpace(info.Reason) == "" {
		t.Fatalf("应显式标注不可用与中文原因：%v", info)
	}
}

func TestUpdateCheckPassesChannelThrough(t *testing.T) {
	source := &fakeSource{update: domainpanel.Update{
		Channel: domainpanel.ChannelRelease, ReleaseTag: "v1.2.3",
		CurrentCommit: "aaa", TargetCommit: "bbb", Available: true,
	}}
	root, registry := install(t, Deps{Manager: manager(t, &fakeHost{}, source)}, Config{})

	value, err := registry.Execute(root, "panel_update_check", tools.Arguments{"channel": "release"})
	if err != nil {
		t.Fatalf("执行失败：%v", err)
	}
	update, ok := value.(domainpanel.Update)
	if !ok || update.ReleaseTag != "v1.2.3" || !update.Available {
		t.Fatalf("更新信息不符：%v", value)
	}
	if source.gotChannel != domainpanel.ChannelRelease {
		t.Fatalf("策略未透传：%v", source.gotChannel)
	}
}

func TestUpdateCheckRejectsUnknownChannel(t *testing.T) {
	source := &fakeSource{}
	root, registry := install(t, Deps{Manager: manager(t, &fakeHost{}, source)}, Config{})

	if _, err := registry.Execute(root, "panel_update_check", tools.Arguments{"channel": "tag"}); err == nil ||
		!strings.Contains(err.Error(), "不在允许范围内") {
		t.Fatalf("未知策略应被参数模式拒绝：%v", err)
	}
	if _, err := registry.Execute(root, "panel_update_check", nil); err == nil ||
		!strings.Contains(err.Error(), "缺少必填参数") {
		t.Fatalf("缺策略应被拒：%v", err)
	}
	if source.gotChannel != "" {
		t.Fatalf("被拒的调用不得触达上游：%v", source.gotChannel)
	}
}

func TestUpdateHistoryUsesConfiguredAndGivenLimit(t *testing.T) {
	releaseTime := func(seconds int64) *time.Time { value := time.Unix(seconds, 0).UTC(); return &value }
	source := &fakeSource{releases: []domainpanel.ReleaseLog{
		{Tag: "v1.6.0", Notes: "- 第七项", Time: releaseTime(6)},
		{Tag: "v1.5.0", Notes: "- 第六项", Time: releaseTime(5)},
		{Tag: "v1.4.0", Notes: "- 第五项", Time: releaseTime(4)},
		{Tag: "v1.3.0", Notes: "- 第四项", Time: releaseTime(3)},
		{Tag: "v1.2.0", Notes: "- 新增能力封装层", Time: releaseTime(2)},
		{Tag: "v1.1.0", Notes: "- 修正端口校验", Time: releaseTime(1)},
	}}
	root, registry := install(t, Deps{Manager: manager(t, &fakeHost{}, source)}, Config{HistoryLimit: 5})

	value, err := registry.Execute(root, "panel_update_history", tools.Arguments{"channel": "commit"})
	if err != nil {
		t.Fatalf("执行失败：%v", err)
	}
	if releases, ok := value.([]domainpanel.ReleaseLog); !ok || len(releases) != 5 || releases[0].Tag != "v1.6.0" || releases[1].Tag != "v1.5.0" || releases[0].Notes != "- 第七项" {
		t.Fatalf("发行版列表不符：%v", value)
	}
	if source.gotLimit != 100 {
		t.Fatalf("应拉取缓存上限条数，实际 %d", source.gotLimit)
	}

	value, err = registry.Execute(root, "panel_update_history", tools.Arguments{"channel": "commit", "limit": 1})
	if err != nil {
		t.Fatalf("执行失败：%v", err)
	}
	if releases, ok := value.([]domainpanel.ReleaseLog); !ok || len(releases) != 1 || releases[0].Tag != "v1.6.0" {
		t.Fatalf("参数限制未生效：%v", value)
	}
}

func TestReleaseRouteThroughRegisteredTool(t *testing.T) {
	source := &fakeSource{releases: []domainpanel.ReleaseLog{{Tag: "v1.2.0", Notes: "更新说明"}}}
	m := manager(t, &fakeHost{available: true}, source)
	root, registry := install(t, Deps{Manager: m}, Config{})
	called := false
	ctx := seam.WithPanelTools(t.Context(), func(_ context.Context, name string, args map[string]any) (any, error) {
		called = true
		return registry.Execute(root, name, args)
	})
	response := httptest.NewRecorder()
	m.Router().ServeHTTP(response, httptest.NewRequestWithContext(ctx, "GET", "/releases?source=github", nil))
	if !called || response.Code != 200 || !strings.Contains(response.Body.String(), "v1.2.0") {
		t.Fatalf("更新日志工具派发失败：called=%v HTTP %d %s", called, response.Code, response.Body.String())
	}
}

func TestGiteeRoutesThroughSharedRuntime(t *testing.T) {
	gh := &fakeSource{}
	gt := &fakeSource{
		update:   domainpanel.Update{Source: domainpanel.SourceGitee, Channel: domainpanel.ChannelRelease, ReleaseTag: "v1.2.0"},
		releases: []domainpanel.ReleaseLog{{Tag: "v1.2.0", Source: domainpanel.SourceGitee}},
	}
	m := manager(t, &fakeHost{available: true}, gh)
	m.Sources = map[domainpanel.UpdateSource]domainpanel.Source{domainpanel.SourceGitee: gt}
	runtime, err := tools.NewRuntime(t.Context(), Plugin(Deps{Manager: m}, Config{}))
	if err != nil {
		t.Fatal(err)
	}
	defer runtime.Close(context.Background())
	ctx := seam.WithPanelTools(seam.WithPanelScope(t.Context(), "session"), runtime.Execute)
	for _, endpoint := range []string{"/update?source=gitee", "/releases?source=gitee"} {
		response := httptest.NewRecorder()
		m.Router().ServeHTTP(response, httptest.NewRequestWithContext(ctx, "GET", endpoint, nil))
		if response.Code != 200 || !strings.Contains(response.Body.String(), `"source":"gitee"`) {
			t.Fatalf("来源传递失败：%s %d %s", endpoint, response.Code, response.Body.String())
		}
	}
	if gh.gotLimit != 0 || gh.gotChannel != "" || gt.gotLimit != 100 || gt.gotChannel != domainpanel.ChannelRelease {
		t.Fatalf("来源请求不符：%+v %+v", gh, gt)
	}
}

func TestHistoryToolUsesGitHubAndSupportsOneHundredRows(t *testing.T) {
	rows := make([]domainpanel.ReleaseLog, 100)
	for i := range rows {
		rows[i] = domainpanel.ReleaseLog{Tag: "v1.0." + fmt.Sprint(i), Notes: "说明"}
	}
	source := &fakeSource{releases: rows}
	root, registry := install(t, Deps{Manager: manager(t, &fakeHost{}, source)}, Config{})
	var descriptor tools.Descriptor
	for _, candidate := range registry.Schemas() {
		if candidate.Name == "panel_update_history" {
			descriptor = tools.Descriptor{Name: candidate.Name, Description: candidate.Description, Metadata: candidate.Metadata}
			break
		}
	}
	if descriptor.Name == "" || descriptor.Metadata.Version != "3" || !strings.Contains(descriptor.Description, "正式版本") {
		t.Fatalf("历史工具描述或版本不符：%+v", descriptor)
	}
	if _, err := registry.Execute(root, "panel_update_history", tools.Arguments{"channel": "release", "source": "unsupported"}); err == nil {
		t.Fatal("更新日志工具不应接受来源选项")
	}
	value, err := registry.Execute(root, "panel_update_history", tools.Arguments{"channel": "release", "limit": 100})
	if err != nil {
		t.Fatalf("读取 GitHub 失败：%v", err)
	}
	if got := value.([]domainpanel.ReleaseLog); len(got) != 100 || source.gotLimit != 100 {
		t.Fatalf("100 条历史未返回完整：count=%d sourceLimit=%d", len(got), source.gotLimit)
	}
}

func TestUpstreamErrorPropagates(t *testing.T) {
	source := &fakeSource{err: context.DeadlineExceeded}
	root, registry := install(t, Deps{Manager: manager(t, &fakeHost{}, source)}, Config{})

	if _, err := registry.Execute(root, "panel_update_check", tools.Arguments{"channel": "commit"}); err == nil {
		t.Fatal("上游失败应穿透")
	}
}

func TestMissingHostOrSourceFailsClosed(t *testing.T) {
	cases := []struct {
		name    string
		manager domainpanel.Manager
		needle  string
	}{
		{"缺 Host", domainpanel.Manager{Source: &fakeSource{}}, "缺少 Host 实现"},
		{"缺 Source", domainpanel.Manager{Host: &fakeHost{}}, "缺少 Source 实现"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			root := kardia.NewContext()
			_, err := tools.Install(context.Background(), root, tools.Plugin, Plugin(Deps{Manager: tc.manager}, Config{}))
			if err == nil || !strings.Contains(err.Error(), tc.needle) {
				t.Fatalf("期望错误含 %q，实际：%v", tc.needle, err)
			}
		})
	}
}

func TestNegativeHistoryLimitFailsClosed(t *testing.T) {
	root := kardia.NewContext()
	deps := Deps{Manager: manager(t, &fakeHost{}, &fakeSource{})}
	_, err := tools.Install(context.Background(), root, tools.Plugin, Plugin(deps, Config{HistoryLimit: -1}))
	if err == nil || !strings.Contains(err.Error(), "更新日志条数不得为负") {
		t.Fatalf("负条数应被拒：%v", err)
	}
}
