package panel

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"
	"testing"
	"time"

	storesqlite "elysian/server/internal/agent/harness/sessionstore/sqlite"
	"elysian/server/internal/config"
	"elysian/server/internal/shared"
)

func TestReleaseResolvesTagAndPinsDownloadAndHistory(t *testing.T) {
	for _, annotated := range []bool{false, true} {
		t.Run(map[bool]string{false: "轻量标签", true: "附注标签"}[annotated], func(t *testing.T) {
			sha, tagSHA := strings.Repeat("d", 40), strings.Repeat("e", 40)
			historyRef := ""
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.Header.Get("User-Agent") != "Elysian-panel-updater" || r.Header.Get("Accept") != "application/vnd.github+json" {
					t.Error("缺少 GitHub 请求头")
				}
				switch r.URL.Path {
				case "/repos/" + panelRepository + "/releases/latest":
					// target_commitish 可以是正在变化的分支，不能用于构建目标。
					_ = json.NewEncoder(w).Encode(map[string]any{"tag_name": "v1.2.0", "name": "正式版本", "draft": false, "prerelease": false, "target_commitish": "main"})
				case "/repos/" + panelRepository + "/git/ref/tags/v1.2.0":
					kind, target := "commit", sha
					if annotated {
						kind, target = "tag", tagSHA
					}
					_ = json.NewEncoder(w).Encode(map[string]any{"object": map[string]string{"type": kind, "sha": target}})
				case "/repos/" + panelRepository + "/git/tags/" + tagSHA:
					_ = json.NewEncoder(w).Encode(map[string]any{"object": map[string]string{"type": "commit", "sha": sha}})
				case "/repos/" + panelRepository + "/releases/tags/build-" + sha:
					writeTestGitHubLegacyAsset(w, sha)
				case "/repos/" + panelRepository + "/commits":
					historyRef = r.URL.Query().Get("sha")
					_, _ = w.Write([]byte(`[]`))
				default:
					t.Errorf("发版策略请求了错误来源：%s", r.URL.String())
					http.NotFound(w, r)
				}
			}))
			defer srv.Close()
			source := GitHubSource{Client: srv.Client(), API: srv.URL}
			result, err := source.Check(context.Background(), ChannelRelease)
			if err != nil || result.Channel != ChannelRelease || result.ReleaseTag != "v1.2.0" || result.TargetCommit != sha || result.Branch != "" || !result.Available {
				t.Fatalf("未锁定发版提交：%+v %v", result, err)
			}
			if _, err := source.History(context.Background(), ChannelRelease, 50); err != nil {
				t.Fatal(err)
			}
			if historyRef != sha {
				t.Fatalf("日志未锁定提交：%s", historyRef)
			}
		})
	}
}

func TestReleaseEmptyAndUpstreamErrorsNeverFallBackToBranch(t *testing.T) {
	for _, tc := range []struct {
		name       string
		status     int
		body       string
		repoStatus int
		wantError  string
	}{
		{"暂无正式发版", 404, "", 200, ""},
		{"仓库不可访问", 404, "", 404, "更新仓库"},
		{"限流", 403, "", 200, "HTTP 403"},
		{"预发布", 200, `{"tag_name":"v2-rc1","draft":false,"prerelease":true}`, 200, "正式发版信息无效"},
		{"草稿", 200, `{"tag_name":"v2","draft":true,"prerelease":false}`, 200, "正式发版信息无效"},
		{"缺失标签", 200, `{"draft":false,"prerelease":false}`, 200, "正式发版信息无效"},
		{"错误响应", 200, `not-json`, 200, "正式发版信息无效"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				switch r.URL.Path {
				case "/repos/" + panelRepository + "/releases/latest":
					w.WriteHeader(tc.status)
					_, _ = w.Write([]byte(tc.body))
				case "/repos/" + panelRepository:
					w.WriteHeader(tc.repoStatus)
					_, _ = w.Write([]byte(`{"default_branch":"main"}`))
				case "/repos/" + panelRepository + "/releases":
					_, _ = w.Write([]byte(`[]`))
				default:
					t.Errorf("不应回落提交或读取标签：%s", r.URL.Path)
					http.NotFound(w, r)
				}
			}))
			defer srv.Close()
			source := GitHubSource{Client: srv.Client(), API: srv.URL}
			result, err := source.Check(context.Background(), ChannelRelease)
			if tc.wantError != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantError) {
					t.Fatalf("错误未透传：%+v %v", result, err)
				}
			} else {
				if err != nil || result.Available || result.TargetCommit != "" || result.Message != "上游仓库暂无正式发版" {
					t.Fatalf("空状态错误：%+v %v", result, err)
				}
				rows, err := source.History(context.Background(), ChannelRelease, 50)
				if err != nil || len(rows) != 0 {
					t.Fatalf("无发版时日志未返回空列表：%v %v", rows, err)
				}
			}
		})
	}
}

func TestReleaseRejectsInvalidTagTargetsAndRecognizesCurrentVersion(t *testing.T) {
	for _, tc := range []struct {
		name, kind, sha string
		status          int
		wantError       bool
	}{
		{"当前提交", "commit", strings.Repeat("a", 40), 200, false},
		{"非法提交", "commit", "short", 200, true},
		{"非提交对象", "tree", strings.Repeat("a", 40), 200, true},
		{"循环附注", "tag", strings.Repeat("a", 40), 200, true},
		{"标签删除", "commit", strings.Repeat("a", 40), 404, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			previous := Commit
			Commit = strings.Repeat("a", 40)
			t.Cleanup(func() { Commit = previous })
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if strings.HasSuffix(r.URL.Path, "/releases/latest") {
					_, _ = w.Write([]byte(`{"tag_name":"v1","draft":false,"prerelease":false}`))
					return
				}
				if r.URL.Path == "/repos/"+panelRepository+"/releases/tags/build-"+tc.sha {
					writeTestGitHubLegacyAsset(w, tc.sha)
					return
				}
				w.WriteHeader(tc.status)
				_ = json.NewEncoder(w).Encode(map[string]any{"object": map[string]string{"type": tc.kind, "sha": tc.sha}})
			}))
			defer srv.Close()
			result, err := (GitHubSource{Client: srv.Client(), API: srv.URL}).Check(context.Background(), ChannelRelease)
			if (err != nil) != tc.wantError {
				t.Fatalf("标签校验错误：%+v %v", result, err)
			}
			if !tc.wantError && result.Available {
				t.Fatal("同一提交被误判为可更新")
			}
		})
	}
}

func writeTestGitHubLegacyAsset(w http.ResponseWriter, sha string) {
	asset := githubAttachment("build-"+sha, "elysian-linux-"+runtime.GOARCH+".tar.gz", []byte("archive"))
	writeGitHubLegacyRelease(w, sha, asset)
}

type channelSource struct {
	fakeSource
	checked    []UpdateChannel
	history    []UpdateChannel
	downloaded string
}

func (s *channelSource) Check(_ context.Context, channel UpdateChannel) (Update, error) {
	s.checked = append(s.checked, channel)
	result := Update{Repository: panelRepository, Channel: channel, TargetCommit: strings.Repeat("f", 40), Available: true}
	if channel == ChannelRelease {
		result.ReleaseTag = "v1.2.0"
	} else {
		result.Branch = "main"
	}
	return result, nil
}
func (s *channelSource) History(_ context.Context, channel UpdateChannel, _ int) ([]CommitLog, error) {
	s.history = append(s.history, channel)
	return []CommitLog{}, nil
}
func (s *channelSource) Download(ctx context.Context, sha, dir string) error {
	s.downloaded = sha
	return s.fakeSource.Download(ctx, sha, dir)
}

func TestUpdateChecksBindStrategyTagAndCommit(t *testing.T) {
	worker, original, host := setupWorker(t, "update")
	if err := os.Remove(worker.Store.taskPath(original.ID)); err != nil {
		t.Fatal(err)
	}
	source := &channelSource{}
	manager := Manager{Store: worker.Store, Host: host, Source: source, Ports: original.OldPorts, Enabled: true, Executable: filepath.Join(worker.install(), "releases", "old", "elysian")}
	commit, err := manager.Check(context.Background(), ChannelCommit)
	if err != nil {
		t.Fatal(err)
	}
	input := submitInput{RequestID: "release-request", Channel: ChannelRelease, ReleaseTag: "v1.2.0", TargetCommit: commit.TargetCommit}
	if _, err := manager.Submit(context.Background(), "update", input, ""); err == nil {
		t.Fatal("提交检查结果不能授权发版更新，即使 SHA 相同")
	}
	release, err := manager.Check(context.Background(), ChannelRelease)
	if err != nil {
		t.Fatal(err)
	}
	for _, bad := range []submitInput{
		{RequestID: input.RequestID, Channel: ChannelRelease, ReleaseTag: "v9", TargetCommit: release.TargetCommit},
		{RequestID: input.RequestID, Channel: ChannelRelease, ReleaseTag: release.ReleaseTag, TargetCommit: strings.Repeat("a", 40)},
		{RequestID: input.RequestID, Channel: "unknown", TargetCommit: release.TargetCommit},
		{RequestID: input.RequestID, Channel: ChannelCommit, ReleaseTag: release.ReleaseTag, TargetCommit: release.TargetCommit},
	} {
		if _, err := manager.Submit(context.Background(), "update", bad, ""); err == nil {
			t.Fatalf("接受了未检查的目标：%+v", bad)
		}
	}
	// 两种检查互不覆盖，提交检查可再次刷新而不撤销已锁定的发版结果。
	if _, err := manager.Check(context.Background(), ChannelCommit); err != nil {
		t.Fatal(err)
	}
	task, err := manager.Submit(context.Background(), "update", input, "")
	if err != nil || task.UpdateChannel != ChannelRelease || task.ReleaseTag != release.ReleaseTag || task.TargetCommit != release.TargetCommit {
		t.Fatalf("未持久化发版策略：%+v %v", task, err)
	}
	again, err := manager.Submit(context.Background(), "update", input, "")
	if err != nil || again.ID != task.ID || host.dispatched != 1 {
		t.Fatalf("幂等提交重复执行：%+v %v", again, err)
	}
	input.Channel = ChannelCommit
	input.ReleaseTag = ""
	if _, err := manager.Submit(context.Background(), "update", input, ""); err == nil {
		t.Fatal("同一请求编号不能跨策略复用")
	}
	stored, err := manager.Store.read(task.ID)
	if err != nil || stored.UpdateChannel != ChannelRelease || stored.ReleaseTag != release.ReleaseTag {
		t.Fatalf("重读任务丢失策略：%+v %v", stored, err)
	}
}

func TestUpdateRoutesSelectAndValidateChannel(t *testing.T) {
	worker, original, host := setupWorker(t, "update")
	source := &channelSource{}
	manager := Manager{Store: worker.Store, Host: host, Source: source, Ports: original.OldPorts, Enabled: true}
	for _, endpoint := range []string{"/update", "/commits"} {
		for _, channel := range []string{"", "commit", "release", "invalid"} {
			response := httptest.NewRecorder()
			manager.Router().ServeHTTP(response, httptest.NewRequest("GET", endpoint+"?channel="+channel, nil))
			expected := 200
			if channel == "invalid" {
				expected = 400
			}
			if response.Code != expected {
				t.Fatalf("%s %s: %d %s", endpoint, channel, response.Code, response.Body.String())
			}
		}
	}
	for _, channels := range [][]UpdateChannel{source.checked, source.history} {
		if len(channels) != 3 || channels[0] != ChannelRelease || channels[1] != ChannelCommit || channels[2] != ChannelRelease {
			t.Fatalf("路由策略传递错误：%v", channels)
		}
	}
}

func TestReleaseWorkerUsesPersistedCommit(t *testing.T) {
	worker, record, host := setupWorker(t, "update")
	source := &channelSource{}
	worker.Source = source
	record.UpdateChannel = ChannelRelease
	record.UpdateSource = SourceGitHub
	record.ReleaseTag = "v1.2.0"
	record.TargetCommit = strings.Repeat("d", 40)
	host.candidate = filepath.Join(worker.install(), "releases", "new", "elysian")
	if err := os.MkdirAll(filepath.Dir(host.candidate), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(host.candidate, []byte("new"), 0755); err != nil {
		t.Fatal(err)
	}
	if err := worker.execute(context.Background(), &record); err != nil {
		t.Fatal(err)
	}
	if source.downloaded != record.TargetCommit || len(source.checked) != 0 || record.State != "succeeded" {
		t.Fatalf("执行时重新解析版本或未使用固定提交：%+v %+v", source, record)
	}
	logs, err := os.ReadFile(worker.Store.logPath(record.ID))
	if err != nil || !strings.Contains(string(logs), "版本：v1.2.0") || !strings.Contains(string(logs), "更新来源：GitHub") {
		t.Fatalf("日志未记录策略：%s %v", logs, err)
	}
}

func TestSubmitDispatchSurvivesClientAbort(t *testing.T) {
	worker, original, host := setupWorker(t, "ports")
	if err := os.Remove(worker.Store.taskPath(original.ID)); err != nil {
		t.Fatal(err)
	}
	m := Manager{Store: worker.Store, Host: host, Source: fakeSource{}, Ports: config.DefaultPanelNetwork(), Enabled: true, Executable: filepath.Join(worker.install(), "releases", "old", "elysian")}
	ctx, cancel := context.WithCancel(context.Background())
	cancel() // 请求上下文已死，服务端仍要持久化任务并派发 worker。
	task, err := m.Submit(ctx, "ports", submitInput{RequestID: "request-abort", FrontendPort: 49000, BackendPort: 49001}, "")
	if err != nil || task.ID == "" || host.dispatched != 1 {
		t.Fatalf("客户端中止不应中断任务创建：%+v %v %d", task, err, host.dispatched)
	}
}

func TestMutationGateWaitsAreBounded(t *testing.T) {
	s := Store{Root: t.TempDir(), Inspector: storesqlite.Inspector{}}
	if err := os.MkdirAll(s.tasksDir(), 0700); err != nil {
		t.Fatal(err)
	}
	f, err := os.OpenFile(filepath.Join(s.tasksDir(), "operations.lock"), os.O_CREATE|os.O_RDWR, 0600)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	// 模拟另一个进程（或长写请求）持有互斥锁：等待必须按上限及时返回中文错误。
	if err = syscall.Flock(int(f.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); err != nil {
		t.Fatal(err)
	}
	defer syscall.Flock(int(f.Fd()), syscall.LOCK_UN)
	previous := exclusiveGateWait
	exclusiveGateWait = 150 * time.Millisecond
	t.Cleanup(func() { exclusiveGateWait = previous })
	start := time.Now()
	err = s.mutationGate(false, func() error { return nil })
	if err == nil || !strings.Contains(err.Error(), "面板正忙") {
		t.Fatalf("独占等待超时未返回中文错误：%v", err)
	}
	var typed *shared.InvalidRequestError
	if !errors.As(err, &typed) || typed.Status != 503 {
		t.Fatalf("独占等待超时未带状态码：%v", err)
	}
	if elapsed := time.Since(start); elapsed > 5*time.Second {
		t.Fatalf("独占等待未按上限及时返回：%v", elapsed)
	}
}

func TestLegacyCommitRequestReconcilesButCannotCreateNewTask(t *testing.T) {
	worker, original, host := setupWorker(t, "update")
	original.UpdateChannel = ChannelCommit
	original.ReleaseTag = ""
	if err := worker.Store.save(original); err != nil {
		t.Fatal(err)
	}
	manager := Manager{Store: worker.Store, Host: host, Enabled: true, Ports: original.OldPorts}
	input := submitInput{RequestID: original.RequestID, Channel: ChannelCommit, TargetCommit: original.TargetCommit}
	got, err := manager.Submit(context.Background(), "update", input, "")
	if err != nil || got.ID != original.ID || host.dispatched != 0 {
		t.Fatalf("旧任务对账失败：%+v %v", got, err)
	}
	input.Channel = ""
	got, err = manager.Submit(context.Background(), "update", input, "")
	if err != nil || got.ID != original.ID {
		t.Fatalf("旧请求省略策略时对账失败：%+v %v", got, err)
	}
	input.Channel = ChannelCommit
	if err := os.Remove(worker.Store.taskPath(original.ID)); err != nil {
		t.Fatal(err)
	}
	if err := config.AtomicJSON(worker.Store.updateCheckPath(ChannelCommit, SourceGitHub), Update{Repository: panelRepository, Channel: ChannelCommit, Source: SourceGitHub, Available: true, TargetCommit: original.TargetCommit}); err != nil {
		t.Fatal(err)
	}
	input.RequestID = "new-legacy-request"
	if _, err := manager.Submit(context.Background(), "update", input, ""); err == nil {
		t.Fatal("旧检查缓存不应授权新任务")
	}
	input.RequestID = ""
	if _, err := manager.PreflightUpdate(context.Background(), input); err == nil {
		t.Fatal("旧策略不应创建预检")
	}
}
