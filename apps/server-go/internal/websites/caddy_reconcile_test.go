package websites

import (
	"context"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/contract"
)

// 通过真实条件写入客户端，分别模拟写入前失败、写入后丢失响应及恢复时的并发变更。
type recoveryCaddy struct {
	current      any
	writes       []any
	onWrite      func(int) int
	failNextRead bool
}

func (c *recoveryCaddy) channel(t *testing.T) caddyChannel {
	client := &caddyClient{requestFunc: func(r *http.Request) (*http.Response, error) {
		if r.URL.Path != "/config/" {
			t.Fatalf("意外的 Caddy 请求路径 %s", r.URL.Path)
		}
		if r.Method == http.MethodGet {
			if c.failNextRead {
				c.failNextRead = false
				return jsonResponse(503, ""), nil
			}
			data, err := json.Marshal(c.current)
			if err != nil {
				t.Fatal(err)
			}
			res := jsonResponse(200, string(data))
			res.Header.Set("ETag", "test-tag")
			return res, nil
		}
		if r.Method != http.MethodPost || r.Header.Get("If-Match") != "test-tag" {
			t.Fatal("未使用条件写入")
		}
		data, err := io.ReadAll(r.Body)
		if err != nil {
			t.Fatal(err)
		}
		c.writes = append(c.writes, parseJSONValue(data))
		if c.onWrite != nil {
			if status := c.onWrite(len(c.writes)); status == 0 {
				return nil, io.ErrUnexpectedEOF
			} else if status != 200 {
				return jsonResponse(status, ""), nil
			}
		}
		c.current = parseJSONValue(data)
		return jsonResponse(200, ""), nil
	}}
	return caddyChannelAdapter{admin: client, listen: testAdminListen}
}

type recoveryFixture struct {
	s                     *websiteService
	caddy                 *recoveryCaddy
	old, candidate, other WebsiteRecord
}

func recoveryRelease(t *testing.T, root, version string) *releaseRecord {
	t.Helper()
	id := newDeploymentID()
	dir := filepath.Join(root, ".releases", id, "app")
	putFixture(t, dir, map[string]string{"index.html": version})
	return &releaseRecord{ID: id, Directory: dir, Target: "static"}
}

func newRecoveryFixture(t *testing.T) *recoveryFixture {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = io.WriteString(w, "v1")
	}))
	t.Cleanup(server.Close)
	root := t.TempDir()
	c := &recoveryCaddy{}
	s := NewWebsiteService(serviceDeps{
		registry: NewMemoryWebsiteRegistry(), caddy: c.channel(t), mountRoot: root,
		listPortBindings: func(context.Context) ([]contract.PortBindingView, error) { return nil, nil },
	})
	site := func(name string, port int) WebsiteRecord {
		r := WebsiteRecord{ID: newDeploymentID(), Name: name, Kind: KindHTML, Enabled: true,
			AccessMode: AccessModeDirect, Port: port, RootDir: filepath.Join(root, "wwwroot", name)}
		r.CurrentRelease = recoveryRelease(t, r.RootDir, "v1")
		if err := s.deps.registry.Put(t.Context(), r); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() {
			if err := removeSiteLogs(r.ID); err != nil {
				t.Error(err)
			}
		})
		return r
	}
	old := site("primary", server.Listener.Addr().(*net.TCPAddr).Port)
	other := site("other", 18352)
	candidate := copyRecord(old)
	candidate.PreviousRelease = old.CurrentRelease
	candidate.CurrentRelease = recoveryRelease(t, old.RootDir, "v2")
	return &recoveryFixture{s, c, old, candidate, other}
}

func (f *recoveryFixture) config(t *testing.T, rows ...WebsiteRecord) any {
	t.Helper()
	raw, err := f.s.renderSites(t.Context(), rows)
	if err != nil {
		t.Fatal(err)
	}
	return parseJSONValue(raw)
}

func (f *recoveryFixture) manager(t *testing.T) *deploymentManager {
	t.Helper()
	if f.s.deployments != nil {
		return f.s.deployments
	}
	m := newDeploymentManager(f.s, deploymentEngine{limits: defaultDeploymentLimits()}, t.TempDir(), t.TempDir(), t.TempDir())
	f.s.deployments = m
	t.Cleanup(func() { _ = m.Close(context.Background()) })
	return m
}

func (f *recoveryFixture) publishFailure(t *testing.T, id string, prev *WebsiteRecord) deploymentTask {
	t.Helper()
	m := f.manager(t)
	task := deploymentTask{ID: id, Name: f.candidate.Name, State: "queued", CreatedAt: isoNowUTC()}
	m.tasks[id] = &task
	var persisted bool
	err := m.publishStatic(t.Context(), id, prev, f.candidate, task, &persisted)
	if !persisted || err == nil {
		t.Fatalf("未按预期在切换后失败 %v", err)
	}
	m.fail(id, err, false)
	got, err := m.getTask(id)
	if err != nil {
		t.Fatal(err)
	}
	return got
}

func TestStaticRestoreMissingOldRoute(t *testing.T) {
	f := newRecoveryFixture(t)
	f.caddy.current = f.config(t, f.old, f.other)
	delete(caddyServers(f.caddy.current), "elysian_"+f.other.ID)
	f.caddy.onWrite = func(n int) int {
		if n == 1 {
			return 500
		}
		return 200
	}
	task := f.publishFailure(t, f.candidate.CurrentRelease.ID, &f.old)
	if task.State != "failed" || !strings.Contains(task.Error, "HTTP 500") || task.Pending != nil || task.Previous != nil {
		t.Fatalf("state=%s error=%s", task.State, task.Error)
	}
	if len(f.caddy.writes) != 2 || !reflect.DeepEqual(f.caddy.writes[0], f.config(t, f.candidate, f.other)) ||
		!reflect.DeepEqual(f.caddy.current, f.config(t, f.old, f.other)) {
		t.Fatal("没有先尝试候选配置再补发完整旧配置")
	}
	if f.s.foreignConfig.Load() || f.s.deployments.hasPendingSwitch() || f.s.deployments.blocked(f.old.ID, f.old.Name) {
		t.Fatal("已确认恢复仍被保护")
	}
	if _, err := os.Stat(filepath.Dir(f.candidate.CurrentRelease.Directory)); !os.IsNotExist(err) {
		t.Fatal("候选版本未清理")
	}
}

func TestStaticRestoreRecognizedConfigurations(t *testing.T) {
	for _, state := range []string{"original", "old-site-only", "candidate", "candidate-subset", "empty", "baseline", "readback"} {
		t.Run(state, func(t *testing.T) {
			f := newRecoveryFixture(t)
			want := f.config(t, f.old, f.other)
			f.caddy.current = want
			f.caddy.onWrite = func(n int) int {
				if n > 1 {
					return 200
				}
				switch state {
				case "old-site-only":
					f.caddy.current = f.config(t, f.old)
				case "candidate":
					f.caddy.current = f.caddy.writes[0]
					return 0 // 写入已生效，但没有收到响应。
				case "readback":
					f.caddy.failNextRead = true
					return 200
				case "candidate-subset":
					f.caddy.current = f.config(t, f.candidate)
				case "empty":
					f.caddy.current = f.config(t)
				case "baseline":
					f.caddy.current = map[string]any{"admin": map[string]any{"listen": testAdminListen}}
				}
				return 502
			}
			task := f.publishFailure(t, f.candidate.CurrentRelease.ID, &f.old)
			writes := 2
			if state == "original" {
				writes = 1
			}
			if task.State != "failed" || len(f.caddy.writes) != writes || !reflect.DeepEqual(f.caddy.current, want) || f.s.foreignConfig.Load() {
				t.Fatalf("state=%s writes=%d error=%s", task.State, len(f.caddy.writes), task.Error)
			}
		})
	}
}

func TestStaticRestoreUnconfirmed(t *testing.T) {
	for _, change := range []string{"server", "handler", "extra-field", "mixed", "registry-change", "registry-delete", "etag", "write-failed", "read-failed", "readback"} {
		t.Run(change, func(t *testing.T) {
			f := newRecoveryFixture(t)
			ctx := t.Context()
			f.caddy.current = f.config(t, f.old)
			if change == "mixed" {
				f.candidate.CurrentRelease.SPAFallback = true
			}
			f.caddy.onWrite = func(n int) int {
				if n > 1 {
					if change == "etag" {
						return http.StatusPreconditionFailed
					}
					if change == "readback" {
						f.caddy.failNextRead = true
						return 200
					}
					return 503
				}
				switch change {
				case "server":
					caddyServers(f.caddy.current)["external"] = map[string]any{}
				case "handler":
					server := object(caddyServers(f.caddy.current)["elysian_"+f.old.ID])
					server["routes"] = []any{map[string]any{"handle": []any{map[string]any{"handler": "static_response"}}}}
				case "extra-field":
					object(f.caddy.current)["custom"] = true
				case "mixed":
					mixed := copyRecord(f.old)
					mixed.CurrentRelease.SPAFallback = true
					f.caddy.current = f.config(t, mixed)
				case "read-failed":
					f.caddy.failNextRead = true
				case "registry-change":
					changed := copyRecord(f.old)
					changed.Port++
					if err := f.s.deps.registry.Put(ctx, changed); err != nil {
						t.Fatal(err)
					}
				case "registry-delete":
					if err := f.s.deps.registry.Remove(ctx, f.old.ID); err != nil {
						t.Fatal(err)
					}
				}
				return 500
			}
			task := f.publishFailure(t, f.candidate.CurrentRelease.ID, &f.old)
			writes := 1
			if change == "etag" || change == "write-failed" || change == "readback" {
				writes = 2
			}
			if task.State != "unknown" || task.Pending == nil || task.Previous == nil || len(f.caddy.writes) != writes || !strings.Contains(task.Error, "HTTP 500") {
				t.Fatalf("state=%s writes=%d error=%s", task.State, len(f.caddy.writes), task.Error)
			}
			foreign := change == "server" || change == "handler" || change == "extra-field" || change == "mixed"
			if f.s.foreignConfig.Load() != foreign {
				t.Fatalf("错误的外部配置判定 %s", task.Error)
			}
			if _, err := os.Stat(f.candidate.CurrentRelease.Directory); err != nil {
				t.Fatal(err)
			}
			m := f.s.deployments
			if !m.blocked(f.old.ID, "") || m.cancelTask(task) == nil {
				t.Fatal("未确认的任务失去保护")
			}
			if _, err := f.s.ReconcileProxy(ctx); err == nil {
				t.Fatal("允许对账覆盖未确认的切换")
			}
			status, err := (&AgentFacade{service: f.s}).InspectTask(ctx, task.ID)
			if err != nil || status.Terminal {
				t.Fatal("Agent 在待核实时返回终态", err)
			}
		})
	}
}

func TestNormalChangeRejectsCandidateSubset(t *testing.T) {
	f := newRecoveryFixture(t)
	f.caddy.current = f.config(t, f.candidate)
	_, _, err := f.s.changeRoutes(t.Context(), []WebsiteRecord{f.old, f.other}, []WebsiteRecord{f.candidate, f.other})
	if err == nil || !f.s.foreignConfig.Load() || len(f.caddy.writes) != 0 {
		t.Fatal("正常发布不允许仅按候选配置的子集判断归属")
	}
}

func TestStaticRestoreReleaseOwnership(t *testing.T) {
	for _, op := range []string{"create", "rollback", "stopped"} {
		t.Run(op, func(t *testing.T) {
			ctx := t.Context()
			f := newRecoveryFixture(t)
			prev, id := &f.old, f.candidate.CurrentRelease.ID
			switch op {
			case "create":
				prev = nil
				f.candidate.PreviousRelease = nil
				if err := f.s.deps.registry.Remove(ctx, f.old.ID); err != nil {
					t.Fatal(err)
				}
			case "rollback":
				id = newDeploymentID()
				prev.PreviousRelease = f.candidate.CurrentRelease
			case "stopped":
				prev.Enabled = false
			}
			if prev != nil {
				if err := f.s.deps.registry.Put(ctx, *prev); err != nil {
					t.Fatal(err)
				}
			}
			f.caddy.current = f.config(t, f.old, f.other)
			if prev == nil {
				f.caddy.current = f.config(t, f.other)
			}
			want := f.caddy.current
			f.caddy.onWrite = func(n int) int {
				if n == 1 {
					f.caddy.current = f.caddy.writes[0]
					return 502
				}
				return 200
			}
			task := f.publishFailure(t, id, prev)
			if task.State != "failed" || task.Pending != nil || !reflect.DeepEqual(want, f.caddy.current) {
				t.Fatal(task.State, task.Error)
			}
			row, err := f.s.record(ctx, f.old.ID)
			if prev == nil && err == nil || prev != nil && (err != nil || !reflect.DeepEqual(*prev, row)) {
				t.Fatal("原登记恢复不一致", err)
			}
			_, err = os.Stat(f.candidate.CurrentRelease.Directory)
			if op == "rollback" && err != nil || op != "rollback" && !os.IsNotExist(err) {
				t.Fatal("候选版本清理范围有误", err)
			}
		})
	}
}

func TestStaticRestoreRestart(t *testing.T) {
	for _, state := range []string{"before-write", "after-write", "after-registration", "unknown", "external"} {
		t.Run(state, func(t *testing.T) {
			f := newRecoveryFixture(t)
			ctx := t.Context()
			root, sources, logs := t.TempDir(), t.TempDir(), t.TempDir()
			task := deploymentTask{ID: f.candidate.CurrentRelease.ID, ProjectID: f.old.ID, State: "publishing",
				CreatedAt: isoNowUTC(), Pending: &f.candidate, Previous: &f.old}
			f.caddy.current = f.config(t, f.old)
			switch state {
			case "after-write", "after-registration":
				f.caddy.current = f.config(t, f.candidate, f.other)
				if state == "after-registration" {
					if err := f.s.deps.registry.Put(ctx, f.candidate); err != nil {
						t.Fatal(err)
					}
				}
			case "unknown", "external":
				task.State = "unknown"
				if state == "external" {
					caddyServers(f.caddy.current)["custom"] = map[string]any{}
				}
			}
			if err := writeDeploymentJSON(filepath.Join(root, task.ID+".json"), task); err != nil {
				t.Fatal(err)
			}
			start := func() *deploymentManager {
				m := newDeploymentManager(f.s, deploymentEngine{limits: defaultDeploymentLimits()}, root, sources, logs)
				f.s.deployments = m
				t.Cleanup(func() { _ = m.Close(context.Background()) })
				return m
			}
			if state == "external" {
				m := start()
				got, err := m.getTask(task.ID)
				if err != nil || got.State != "unknown" || got.Pending == nil || len(f.caddy.writes) != 0 || !f.s.foreignConfig.Load() {
					t.Fatal(err, got.State, got.Error)
				}
				if err = m.Close(ctx); err != nil {
					t.Fatal(err)
				}
				delete(caddyServers(f.caddy.current), "custom")
			}
			for range 2 {
				m := start()
				got, err := m.getTask(task.ID)
				if err != nil || got.State != "interrupted" || got.Pending != nil || got.Previous != nil || m.blocked(f.old.ID, "") {
					t.Fatal(err, got.State, got.Error)
				}
				restored, err := f.s.record(ctx, f.old.ID)
				if err != nil || !reflect.DeepEqual(restored, f.old) || !reflect.DeepEqual(f.caddy.current, f.config(t, f.old, f.other)) || len(f.caddy.writes) != 1 {
					t.Fatal("重启恢复结果有误", err)
				}
				if _, err = os.Stat(filepath.Dir(f.candidate.CurrentRelease.Directory)); !os.IsNotExist(err) {
					t.Fatal("重启后仍有候选版本", err)
				}
				if err = m.Close(ctx); err != nil {
					t.Fatal(err)
				}
			}
		})
	}
}

func TestStaticRestoreKeepsOtherPendingSwitch(t *testing.T) {
	f := newRecoveryFixture(t)
	m := f.manager(t)
	id := newDeploymentID()
	m.tasks[id] = &deploymentTask{ID: id, State: "unknown", ProjectID: f.other.ID, Pending: &f.other}
	f.caddy.current = f.config(t, f.old)
	f.caddy.onWrite = func(n int) int {
		if n == 1 {
			return 500
		}
		return 200
	}
	got := f.publishFailure(t, f.candidate.CurrentRelease.ID, &f.old)
	if got.State != "failed" || got.Pending != nil {
		t.Fatal(got.State, got.Error)
	}
	if _, err := f.s.ReconcileProxy(t.Context()); err == nil || !m.hasPendingSwitch() || m.blocked(f.old.ID, "") || !m.blocked(f.other.ID, "") {
		t.Fatal("项目互斥和全局路由保护范围错误")
	}
}

func TestStaticRestoreHomeMismatch(t *testing.T) {
	f := newRecoveryFixture(t)
	want := f.config(t, f.old, f.other)
	f.caddy.current = want
	// 测试服务始终返回旧首页。缩短候选检查时间，恢复核实仍使用独立上下文。
	ctx, cancel := context.WithTimeout(t.Context(), 500*time.Millisecond)
	defer cancel()
	err := f.s.applyStatic(ctx, &f.old, f.candidate, nil)
	if err == nil || !strings.Contains(err.Error(), "首页内容与候选") ||
		len(f.caddy.writes) != 2 || !reflect.DeepEqual(f.caddy.current, want) || f.s.foreignConfig.Load() {
		t.Fatal("首页内容不符时未恢复旧站", err)
	}
}
