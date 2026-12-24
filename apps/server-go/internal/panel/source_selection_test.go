package panel

import (
	"context"
	"errors"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	storesqlite "elysian/server/internal/agent/harness/sessionstore/sqlite"
	"elysian/server/internal/config"
	"elysian/server/internal/seam"
)

func TestUpdateUsesGitHubForDefaultAndLegacyAutoRequests(t *testing.T) {
	for _, choice := range []UpdateSource{"", SourceAuto, SourceGitHub} {
		for _, channel := range []UpdateChannel{ChannelRelease} {
			t.Run(string(choice)+"/"+string(channel), func(t *testing.T) {
				worker, original, host := setupWorker(t, "update")
				if err := os.Remove(worker.Store.taskPath(original.ID)); err != nil {
					t.Fatal(err)
				}
				source := &channelSource{}
				manager := Manager{Store: worker.Store, Host: host, Source: source, Ports: original.OldPorts, Enabled: true, Executable: filepath.Join(worker.install(), "releases", "old", "elysian")}
				checked, err := manager.CheckFrom(context.Background(), channel, choice)
				if err != nil || checked.Source != SourceGitHub {
					t.Fatalf("检查未绑定 GitHub：%+v %v", checked, err)
				}
				input := submitInput{RequestID: "source-request", Channel: channel, Source: choice, TargetCommit: checked.TargetCommit, ReleaseTag: checked.ReleaseTag}
				task, err := manager.Submit(context.Background(), "update", input, "")
				if err != nil || task.UpdateSource != SourceGitHub {
					t.Fatalf("新任务未固定 GitHub：%+v %v", task, err)
				}
				again, err := manager.Submit(context.Background(), "update", input, "")
				if err != nil || again.ID != task.ID || host.dispatched != 1 {
					t.Fatalf("精确重试没有复用任务：%+v %v", again, err)
				}
				input.Source = "unsupported"
				if _, err := manager.Submit(context.Background(), "update", input, ""); err == nil {
					t.Fatal("同一请求编号不能改用其他来源")
				}
			})
		}
	}
}

func TestUpdateRoutesAcceptAutomaticAndExplicitSources(t *testing.T) {
	worker, original, host := setupWorker(t, "update")
	if err := os.Remove(worker.Store.taskPath(original.ID)); err != nil {
		t.Fatal(err)
	}
	source := &channelSource{}
	manager := Manager{Store: worker.Store, Host: host, Source: source, Sources: map[UpdateSource]Source{SourceGitee: source}, Ports: original.OldPorts, Enabled: true}
	for _, endpoint := range []struct{ path, query string }{{"/update", "channel=commit&source="}, {"/releases", "source="}} {
		for _, choice := range []string{"", "auto", "github", "gitee", "invalid"} {
			response := httptest.NewRecorder()
			manager.Router().ServeHTTP(response, httptest.NewRequest("GET", endpoint.path+"?"+endpoint.query+choice, nil))
			expected := 200
			if choice == "invalid" {
				expected = 400
			}
			if response.Code != expected {
				t.Fatalf("%s source=%s: %d %s", endpoint.path, choice, response.Code, response.Body.String())
			}
		}
	}
	for _, endpoint := range []string{"/update", "/update/preflight"} {
		response := httptest.NewRecorder()
		req := httptest.NewRequest("POST", "http://127.0.0.1"+endpoint, strings.NewReader(`{"source":"invalid","channel":"release","requestId":"retired-source"}`))
		req.Header.Set("Origin", "http://127.0.0.1")
		req.Header.Set("Content-Type", "application/json")
		manager.Router().ServeHTTP(response, req)
		if response.Code != 400 {
			t.Fatalf("%s: %d %s", endpoint, response.Code, response.Body.String())
		}
	}
	if len(source.checked) != 4 || source.releases != 4 || host.dispatched != 0 {
		t.Fatalf("禁用来源触发了上游调用或派发：%+v", source)
	}
}

func TestForeignSourceCheckCannotAuthorizeGitHubUpdate(t *testing.T) {
	worker, record, host := setupWorker(t, "update")
	manager := Manager{Store: worker.Store, Host: host, Enabled: true}
	input := submitInput{Source: SourceGitHub, Channel: ChannelCommit, TargetCommit: record.TargetCommit}
	u := Update{Repository: panelRepository, Source: "unsupported", Channel: ChannelCommit, Available: true, TargetCommit: record.TargetCommit}
	if err := config.AtomicJSON(worker.Store.updateCheckPath(input.Channel, input.Source), u); err != nil {
		t.Fatal(err)
	}
	if err := manager.checkedUpdate(input); err == nil {
		t.Fatal("其他来源的检查不能授权 GitHub 更新")
	}
}

func TestWorkerRejectsUnsupportedSourceBeforeDownload(t *testing.T) {
	worker, record, _ := setupWorker(t, "update")
	source := &channelSource{}
	worker.Source, record.UpdateSource = source, "unsupported"
	if err := worker.execute(context.Background(), &record); err == nil {
		t.Fatalf("应明确拒绝旧来源：%v", err)
	}
	if source.downloaded != "" || record.Activated || record.PanelStopIntent {
		t.Fatalf("拒绝前产生了外部变更：%+v", record)
	}
}

type failingSource struct {
	channelSource
	checks int
}

func (s *failingSource) Check(context.Context, UpdateChannel) (Update, error) {
	s.checks++
	return Update{}, errors.New("GitHub 不可达")
}
func TestDefaultSourceFailureDoesNotFallBack(t *testing.T) {
	if _, ok := DefaultSource().(GitHubSource); !ok {
		t.Fatal("默认来源应为 GitHub")
	}
	source := &failingSource{}
	manager := Manager{Store: Store{Root: t.TempDir(), Inspector: storesqlite.Inspector{}}, Source: source}
	for _, choice := range []UpdateSource{"", SourceAuto, SourceGitHub} {
		if _, err := manager.CheckFrom(context.Background(), ChannelCommit, choice); err == nil || err.Error() != "GitHub 不可达" {
			t.Fatalf("未保留 GitHub 失败：%v", err)
		}
	}
	if source.checks != 3 {
		t.Fatalf("失败后重复尝试：%d", source.checks)
	}
}

func TestPanelUpdateRoutesDispatchSelectedSource(t *testing.T) {
	_, _, host := setupWorker(t, "update")
	m := Manager{Host: host, Enabled: true}
	for _, item := range []struct{ path, tool string }{{"/update", "panel_update_check"}, {"/releases", "panel_update_history"}} {
		for _, choice := range []string{"", "auto", "github", "gitee"} {
			called := false
			ctx := seam.WithPanelTools(t.Context(), func(ctx context.Context, name string, args map[string]any) (any, error) {
				called = true
				if requestSource(ctx) != normalizeSource(UpdateSource(choice)) {
					t.Fatalf("请求来源丢失：%s", choice)
				}
				if _, hasSource := args["source"]; name != item.tool || hasSource {
					t.Fatalf("%s %+v", name, args)
				}
				if name == "panel_update_check" {
					if args["channel"] != "commit" {
						t.Fatalf("%s %+v", name, args)
					}
					return Update{}, nil
				}
				if args["channel"] != "release" || args["limit"] != releaseDisplayLimit {
					t.Fatalf("%s %+v", name, args)
				}
				return []ReleaseLog{}, nil
			})
			res := httptest.NewRecorder()
			query := "?source=" + choice
			if item.tool == "panel_update_check" {
				query += "&channel=commit"
			}
			m.Router().ServeHTTP(res, httptest.NewRequestWithContext(ctx, "GET", item.path+query, nil))
			if res.Code != 200 || !called {
				t.Fatal(item, choice, res.Code, res.Body.String())
			}
		}
	}
}

func TestGiteeSelectionNeverFallsBackToGitHub(t *testing.T) {
	gh := &channelSource{}
	gt := &failingSource{}
	m := Manager{Store: Store{Root: t.TempDir()}, Source: gh, Sources: map[UpdateSource]Source{SourceGitee: gt}}
	if _, err := m.CheckFrom(t.Context(), ChannelRelease, SourceGitee); err == nil || gt.checks != 1 || len(gh.checked) != 0 {
		t.Fatalf("选择 Gitee 时换源：%v %+v %+v", err, gh, gt)
	}
	m.Sources = nil
	src, err := m.selectSource(SourceGitee)
	if _, ok := src.(GiteeSource); err != nil || !ok {
		t.Fatalf("选择 Gitee 时复用了默认来源：%T %v", src, err)
	}
}

func TestSelectedSourceRejectsDowngradeAndDeliveryChange(t *testing.T) {
	old := ReleaseTag
	t.Cleanup(func() { ReleaseTag = old })
	ReleaseTag = "v1.3.0"
	m := Manager{Store: Store{Root: t.TempDir()}, Sources: map[UpdateSource]Source{SourceGitee: &channelSource{}}}
	if _, err := m.CheckFrom(t.Context(), ChannelRelease, SourceGitee); err == nil || !strings.Contains(err.Error(), "降级") {
		t.Fatalf("未阻止降级：%v", err)
	}
	ReleaseTag = "v1.1.0"
	u, err := m.CheckFrom(t.Context(), ChannelRelease, SourceGitee)
	if err != nil {
		t.Fatal(err)
	}
	input := submitInput{Channel: u.Channel, Source: u.Source, TargetCommit: u.TargetCommit, ReleaseTag: u.ReleaseTag, Delivery: SourceDelivery}
	if m.checkedUpdate(input) == nil {
		t.Fatal("预编译包检查不能授权源码构建")
	}
}

func TestGitHubCacheRejectsPreviousMixedHistory(t *testing.T) {
	store := Store{Root: t.TempDir()}
	store.writeReleaseCache(SourceGitHub, []ReleaseLog{{Tag: "v1.2.0", Source: SourceGitee}})
	m := Manager{Store: store, Source: &releasesTestSource{err: errors.New("offline")}}
	if logs, err := m.ReleasesFrom(t.Context(), SourceGitHub, 30); err == nil || len(logs) != 0 {
		t.Fatalf("旧合并缓存泄漏：%+v %v", logs, err)
	}
}
