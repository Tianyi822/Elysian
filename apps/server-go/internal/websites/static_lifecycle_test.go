package websites

import (
	"archive/zip"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"elysian/server/internal/contract"
	"github.com/go-chi/chi/v5"
)

func TestStaticLogsPageRotation(t *testing.T) {
	root := t.TempDir()
	name := filepath.Join(root, "access.log")
	f, err := os.Create(name)
	if err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 430; i++ {
		fmt.Fprintf(f, "{\"path\":\"/%d?omit=1\",\"duration\":0.005,\"status\":200}\n", i)
	}
	if err = f.Close(); err != nil {
		t.Fatal(err)
	}
	read := func(cursor string, last, count int) string {
		t.Helper()
		page, e := readAccessPage(t.Context(), root, cursor)
		if e != nil || len(page.Entries) != count {
			t.Fatalf("分页错误 %d %v", len(page.Entries), e)
		}
		for i, entry := range page.Entries {
			if entry.Path != fmt.Sprintf("/%d", last-i) || entry.DurationMS != 5 || entry.Status != 200 {
				t.Fatalf("第 %d 项不正确 %+v", i, entry)
			}
		}
		return page.Next
	}
	cursor := read("", 429, 200)
	if err = os.Rename(name, filepath.Join(root, "access-2026-12-22.log")); err != nil {
		t.Fatal(err)
	}
	putFixture(t, root, map[string]string{"access.log": "{\"path\":\"/430\",\"duration\":0.005,\"status\":200}\n"})
	cursor = read(cursor, 229, 200)
	if read(cursor, 29, 30) != "" {
		t.Fatal("日志末页不应提供下一页")
	}
	read("", 430, 200)
	other := t.TempDir()
	putFixture(t, other, map[string]string{"access.log": "{\"path\":\"/other\",\"duration\":0.005,\"status\":200}\n"})
	if _, e := readAccessPage(t.Context(), other, cursor); e == nil {
		t.Fatal("不应接受其他站点的游标")
	}
}

func TestStaticTargetAndPrivateState(t *testing.T) {
	node := WebsiteRecord{Kind: KindNode, DeploymentTarget: "static", ProbeToken: "internal-token"}
	if checkTarget(node, "service") == nil || checkTarget(node, "static") != nil {
		t.Fatal("Node 部署目标必须固定")
	}
	html := projectCandidate{Kind: KindHTML}
	if !acceptsSource(node, html, "artifact") || acceptsSource(node, html, "source") {
		t.Fatal("Node 静态项目只允许跨类型提交已构建静态目录")
	}
	node.DeploymentTarget = "service"
	if checkTarget(node, "static") == nil || acceptsSource(node, html, "artifact") {
		t.Fatal("动态服务不允许改为静态托管")
	}
	task := deploymentTask{Pending: &node, Previous: &node, StagedCertificate: &WebsiteCertificateRef{Ref: "internal-cert"}}
	data, err := json.Marshal(deploymentResponse(task))
	if err != nil || bytes.Contains(data, []byte("internal-")) {
		t.Fatal("向客户端暴露内部发布状态")
	}
}

func TestStaticManagedSubset(t *testing.T) {
	s := NewWebsiteService(serviceDeps{registry: NewMemoryWebsiteRegistry(), caddy: &fakeCaddyChannel{}})
	id := newDeploymentID()
	rows := []WebsiteRecord{{ID: id, Kind: KindHTML, Port: 18201, Enabled: true, CurrentRelease: &releaseRecord{Target: "static", Directory: "/srv/wwwroot/test"}}}
	full, e := s.renderSites(t.Context(), rows)
	if e != nil {
		t.Fatal(e)
	}
	partial := parseJSONValue(full)
	delete(caddyServers(partial), "elysian_"+id)
	if !s.ownedSubset(t.Context(), partial, parseJSONValue(full), rows) {
		t.Fatal("未识别缺失路由")
	}
	caddyServers(partial)["custom"] = map[string]any{"listen": []any{":8031"}}
	if s.ownedSubset(t.Context(), partial, parseJSONValue(full), rows) {
		t.Fatal("不应接管外部配置")
	}
}

func staticLifecycleService(t *testing.T) (*websiteService, testChain) {
	t.Helper()
	if os.Getenv("ELYSIAN_TEST_CADDY_SOCKET") == "" {
		t.Skip("需隔离 Caddy")
	}
	chain := makeTestChain(t)
	s := NewWebsiteService(serviceDeps{registry: NewFileWebsiteRegistry(filepath.Join(t.TempDir(), "sites.json")), caddy: integrationCaddy(t), dockerDisabled: true, docker: NewWebsiteDocker(nil, nil), mountRoot: caddyTestRoot(t), certificates: NewMemoryWebsiteCertificateStore(), trustedRoots: parseTrustedRoots(t, chain.RootPEM), listPortBindings: func(context.Context) ([]contract.PortBindingView, error) { return nil, errDockerUnavailable }})
	return s, chain
}

func waitStaticTask(t *testing.T, m *deploymentManager, task deploymentTask, err error) deploymentTask {
	t.Helper()
	deadline := time.Now().Add(16 * time.Second)
	for err == nil && activeDeployment(task.State) && task.State != "unknown" && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
		task, err = m.getTask(task.ID)
	}
	if err != nil {
		t.Fatal(err)
	}
	return task
}

func staticUpload(t *testing.T, m *deploymentManager, version string) sourceRecord {
	t.Helper()
	var b bytes.Buffer
	z := zip.NewWriter(&b)
	for path, body := range map[string]string{"site/index.html": version, "site/health": "ok"} {
		w, e := z.Create(path)
		if e != nil {
			t.Fatal(e)
		}
		_, _ = io.WriteString(w, body)
	}
	_ = z.Close()
	src, e := m.archive(t.Context(), "site.zip", "artifact", &b)
	if e != nil {
		t.Fatal(e)
	}
	return src
}

func TestStaticLifecycleReal(t *testing.T) {
	s, chain := staticLifecycleService(t)
	ctx := t.Context()
	root, sources, logs := t.TempDir(), t.TempDir(), t.TempDir()
	start := func() *deploymentManager {
		s.deployments = newDeploymentManager(s, deploymentEngine{limits: defaultDeploymentLimits()}, root, sources, logs)
		return s.deployments
	}
	m := start()
	defer func() { _ = m.Close(context.Background()) }()
	r := chi.NewRouter()
	mountDeploymentRoutes(r, m)
	project := ""
	defer func() {
		if project != "" {
			if err := s.Remove(context.Background(), project); err != nil {
				t.Error(err)
			}
		}
	}()
	wait := func(task deploymentTask, err error) deploymentTask {
		t.Helper()
		return waitStaticTask(t, m, task, err)
	}
	submit := func(version, artifact string, check *healthCheck) deploymentTask {
		t.Helper()
		src := staticUpload(t, m, version)
		in := deploymentInput{SourceID: src.ID, RequestID: newDeploymentID(), ProjectID: project, Name: "site", Access: accessInput{Mode: "domain", Domain: "example.com"}, Config: buildConfig{Target: "static", Artifact: artifact, CandidateID: src.Report.Candidates[0].ID, HealthCheck: check}}
		if project == "" {
			in.Access.CertificatePEM = &chain.CertificatePEM
			in.Access.PrivateKeyPEM = &chain.PrivateKeyPEM
		}
		return wait(m.submit(ctx, in))
	}
	first := submit("v1", "dist", nil)
	if first.State != "awaiting-config" {
		t.Fatal(first.State, first.Error)
	}
	rows, e := s.deps.registry.List(ctx)
	if e != nil || len(rows) > 0 {
		t.Fatal("等待期间提前登记")
	}
	first.Config.Artifact = "."
	data, _ := json.Marshal(first.Config)
	req := httptest.NewRequest("POST", "/deployments/"+first.ID+"/resume", bytes.NewReader(data))
	req.Header.Set("Content-Type", "application/json")
	rec := httptest.NewRecorder()
	r.ServeHTTP(rec, req)
	if rec.Code != 202 {
		t.Fatal(rec.Code, rec.Body.String())
	}
	first = wait(m.getTask(first.ID))
	if first.State != "succeeded" || first.Port != 0 || first.Release == nil || first.Release.ID != first.ID {
		t.Fatal(first.State, first.Error)
	}
	project = first.ProjectID
	check := func(want string) WebsiteRecord {
		t.Helper()
		row, e := s.record(ctx, project)
		if e != nil {
			t.Fatal(e)
		}
		if err := s.verifyStatic(ctx, row); err != nil {
			t.Fatal(err)
		}
		if row.CurrentRelease.ID != want || row.ContainerID != nil {
			t.Fatal("版本或容器异常")
		}
		return row
	}
	row := check(first.ID)
	report, e := s.List(ctx)
	if e != nil || len(report.Projects) != 1 || report.Projects[0].Port != nil || report.Projects[0].RunState != "running" {
		t.Fatal("域名站点状态异常", e)
	}
	second := submit("v2", ".", &healthCheck{Mode: "http", Path: "/health", ExpectedStatus: 200, TimeoutSeconds: 5})
	if second.State != "succeeded" {
		t.Fatal(second.Error)
	}
	current := check(second.ID)
	if current.PreviousRelease.ID != first.ID {
		t.Fatal("上一版本异常")
	}
	fail := submit("bad", ".", &healthCheck{Mode: "http", Path: "/missing", ExpectedStatus: 200, TimeoutSeconds: 5})
	if fail.State != "failed" || !strings.Contains(fail.Error, "404") {
		t.Fatal(fail.State, fail.Error)
	}
	check(second.ID)
	if _, e := os.Stat(filepath.Join(row.RootDir, ".releases", fail.ID)); !os.IsNotExist(e) {
		t.Fatal("失败版本未清理")
	}
	rolled := wait(m.rollback(ctx, project))
	if rolled.State != "succeeded" {
		t.Fatal(rolled.Error)
	}
	check(first.ID)
	if _, e = s.SetAccess(ctx, project, accessInput{Mode: "direct"}); e == nil {
		t.Fatal("切换直连必须填写端口")
	}
	direct, e := s.SetAccess(ctx, project, accessInput{Mode: "direct", Port: 18341})
	if e != nil || direct.Project.Port == nil || *direct.Project.Port != 18341 {
		t.Fatal(e)
	}
	row = check(first.ID)
	if row.Certificate != nil || row.Domain != nil {
		t.Fatal("证书未回收")
	}
	if _, e = s.SetRunning(ctx, project, false); e != nil {
		t.Fatal(e)
	}
	if _, e = s.SetRunning(ctx, project, true); e != nil {
		t.Fatal(e)
	}
	// 模拟已切到候选路由、登记提交之前发生重启。回滚任务不得删除已有版本。
	pending := copyRecord(row)
	pending.CurrentRelease, pending.PreviousRelease = row.PreviousRelease, row.CurrentRelease
	if _, _, e = s.changeRoutes(ctx, []WebsiteRecord{row}, []WebsiteRecord{pending}); e != nil {
		t.Fatal(e)
	}
	stamp := isoNowUTC()
	id := newDeploymentID()
	interrupted := deploymentTask{ID: id, ProjectID: project, State: "publishing", CreatedAt: stamp, UpdatedAt: stamp, Pending: &pending, Previous: &row}
	if e = m.Close(ctx); e != nil {
		t.Fatal(e)
	}
	if e = writeDeploymentJSON(m.ledger().Path(id), &interrupted); e != nil {
		t.Fatal(e)
	}
	m = start()
	restored, e := m.getTask(id)
	if e != nil || restored.State != "interrupted" || restored.Pending != nil {
		t.Fatal(e, restored.State, restored.Error)
	}
	check(first.ID)
	empty, _ := BuildCaddyConfig(nil, s.deps.caddy.AdminListen())
	if ce := s.deps.caddy.Load(ctx, empty); ce != nil {
		t.Fatal(ce)
	}
	s.startCaddyMonitor()
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		report, e = s.List(ctx)
		if e == nil && report.Projects[0].RunState == "running" {
			break
		}
		time.Sleep(20 * time.Millisecond)
	}
	if report.Projects[0].RunState != "running" {
		t.Fatal("未自动恢复")
	}
	res, e := http.Get("http://127.0.0.1:18341/")
	if e != nil {
		t.Fatal(e)
	}
	body, _ := io.ReadAll(res.Body)
	res.Body.Close()
	if string(body) != "v1" {
		t.Fatal("实际首页错误")
	}
	if e = s.Remove(ctx, project); e != nil {
		t.Fatal(e)
	}
	project = ""
	for _, p := range []string{row.RootDir, filepath.Join(accessRoot, row.ID)} {
		if _, e = os.Stat(p); !os.IsNotExist(e) {
			t.Fatal("残留", p, e)
		}
	}
}

// 两个站点共用一份真实 Caddy 配置。只拦截一次候选 POST，后续恢复仍走 Unix socket 和 If-Match。
func TestStaticRecoveryReal(t *testing.T) {
	s, chain := staticLifecycleService(t)
	ctx := t.Context()
	caddy := s.deps.caddy
	client := caddy.(caddyChannelAdapter).admin.(*caddyClient)
	var reject atomic.Bool
	client.requestFunc = func(req *http.Request) (*http.Response, error) {
		if req.Method == http.MethodPost && req.URL.Path == "/config/" && reject.Swap(false) {
			return jsonResponse(500, ""), nil
		}
		return client.client.Do(req)
	}
	m := newDeploymentManager(s, deploymentEngine{limits: defaultDeploymentLimits()}, t.TempDir(), t.TempDir(), t.TempDir())
	s.deployments = m
	t.Cleanup(func() { _ = m.Close(context.Background()) })
	deploy := func(r WebsiteRecord, version string) deploymentTask {
		t.Helper()
		src := staticUpload(t, m, version)
		in := deploymentInput{
			RequestID: newDeploymentID(), SourceID: src.ID, ProjectID: r.ID, Name: r.Name, Port: r.Port,
			Access: accessInput{Mode: r.AccessMode}, Config: buildConfig{Target: "static", Artifact: ".", CandidateID: src.Report.Candidates[0].ID},
		}
		if r.ID == "" && r.Domain != nil {
			in.Access.Domain = *r.Domain
			in.Access.CertificatePEM = &chain.CertificatePEM
			in.Access.PrivateKeyPEM = &chain.PrivateKeyPEM
		}
		task, err := m.submit(ctx, in)
		return waitStaticTask(t, m, task, err)
	}
	sites := []WebsiteRecord{
		{Name: "direct", Port: 18351, AccessMode: AccessModeDirect},
		{Name: "domain", AccessMode: AccessModeDomain, Domain: stringPtr("example.com")},
	}
	record := func(task deploymentTask) WebsiteRecord {
		t.Helper()
		row, err := s.record(ctx, task.ProjectID)
		if err != nil || task.State != "succeeded" || row.CurrentRelease == nil || row.CurrentRelease.ID != task.ID {
			t.Fatal(err, task.State, task.Error)
		}
		return row
	}
	for i, site := range sites {
		sites[i] = record(deploy(site, site.Name+"-v1"))
		id := sites[i].ID
		t.Cleanup(func() {
			if err := s.Remove(context.Background(), id); err != nil {
				t.Error(err)
			}
		})
	}
	drop := func(site WebsiteRecord) {
		t.Helper()
		raw, e := caddy.CurrentConfig(ctx)
		if e != nil {
			t.Fatal(e)
		}
		partial := parseJSONValue(raw)
		servers := caddyServers(partial)
		if site.Domain == nil {
			delete(servers, "elysian_"+site.ID)
		} else {
			for _, name := range []string{caddyServerName, caddyRedirectServer} {
				object(servers[name])["routes"] = []any{}
			}
		}
		data, err := marshalJSONCompact(partial)
		if err != nil {
			t.Fatal(err)
		}
		if err = s.replaceConfig(ctx, parseJSONValue(raw), data); err != nil {
			t.Fatal(err)
		}
	}
	verify := func() {
		t.Helper()
		for _, site := range sites {
			row, err := s.record(ctx, site.ID)
			if err != nil || !reflect.DeepEqual(row, site) {
				t.Fatal("登记已改变", err)
			}
			if err = s.verifyStatic(ctx, row); err != nil {
				t.Fatal(err)
			}
		}
	}
	for i, site := range sites {
		drop(sites[1-i])
		if err := s.verifyStatic(ctx, site); err != nil {
			t.Fatal(err)
		}
		reject.Store(true)
		task := deploy(site, site.Name+"-v2")
		if reject.Load() || task.State != "failed" || !strings.Contains(task.Error, "HTTP 500") ||
			task.Pending != nil || task.Previous != nil || s.foreignConfig.Load() || m.hasPendingSwitch() {
			t.Fatal(site.Name, task.State, task.Error)
		}
		if _, err := os.Stat(filepath.Join(site.RootDir, ".releases", task.ID)); !os.IsNotExist(err) {
			t.Fatal("失败候选仍然存在", err)
		}
		verify()
		sites[i] = record(deploy(site, site.Name+"-v2"))
		verify()
	}
	drop(sites[0])
	if _, err := s.ReconcileProxy(ctx); err != nil {
		t.Fatal(err)
	}
	verify()
	drop(sites[1])
	s.startCaddyMonitor()
	verify()
}
