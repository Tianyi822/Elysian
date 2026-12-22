package websites

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"
)

func TestStaticArtifactSelection(t *testing.T) {
	root := t.TempDir()
	putFixture(t, root, map[string]string{"index.html": "root", "build.js": "unpublished", "dist/asset": "no index"})
	if paths, err := findDeploymentArtifacts(root, "", "static", true); err != nil || len(paths) != 0 {
		t.Fatal("Node 构建未输出产物时不能回退源码根目录", paths, err)
	}
	for _, pattern := range []string{"dist", "missing", "out*", "index.html"} {
		paths, e := findDeploymentArtifacts(root, pattern, "static", false)
		if e != nil || len(paths) != 0 {
			t.Fatalf("%q yielded %v %v", pattern, paths, e)
		}
	}
	for _, pattern := range []string{"../x", "a/../b", "/root", "["} {
		if validateArtifactPattern(pattern) == nil {
			t.Errorf("invalid path accepted %q", pattern)
		}
	}
	putFixture(t, root, map[string]string{"dist/index.html": "dist", "out/index.html": "out"})
	for _, tc := range []struct {
		pattern   string
		automatic bool
		want      []string
	}{
		{".", true, []string{".", "dist", "out"}}, {"", true, []string{"dist", "out"}}, {"*", false, []string{"dist", "out"}}, {".", false, []string{"."}}, {"dist", false, []string{"dist"}},
	} {
		got, e := findDeploymentArtifacts(root, tc.pattern, "static", tc.automatic)
		if e != nil || !slices.Equal(got, tc.want) {
			t.Errorf("pattern %q: %v, %v", tc.pattern, got, e)
		}
	}
	dest := t.TempDir()
	m := deploymentManager{}
	if err := m.prepareRelease(context.Background(), root, "dist", dest, projectCandidate{Kind: KindNode}, buildConfig{Target: "static"}); err != nil {
		t.Fatal(err)
	}
	if got, _ := os.ReadFile(filepath.Join(dest, "index.html")); string(got) != "dist" || exists(filepath.Join(dest, "build.js")) {
		t.Fatal("发布目录错误")
	}
}

func TestDeploymentHealthCheck(t *testing.T) {
	for _, invalid := range []string{`{"mode":"tcp","path":"/"}`, `{"mode":"http","expectedStaus":204}`} {
		if json.Unmarshal([]byte(invalid), new(healthCheck)) == nil {
			t.Fatalf("未拒绝无效配置 %s", invalid)
		}
	}
	var h healthCheck
	if err := json.Unmarshal([]byte(`{"mode":"http"}`), &h); err != nil || h.Path != "/" || h.ExpectedStatus != 200 || h.TimeoutSeconds != 30 {
		t.Fatalf("HTTP defaults %+v: %v", h, err)
	}
	for _, path := range []string{"", "https://example.org/", "//example.org", "/%2Fother", "/bad\r\n", "/a#fragment", "/a b"} {
		bad := h
		bad.Path = path
		if validateHealthCheck(&bad) == nil {
			t.Errorf("accepted %q", path)
		}
	}
	for _, v := range []int{0, 199, 500, 501} {
		bad := h
		bad.ExpectedStatus = v
		if validateHealthCheck(&bad) == nil {
			t.Errorf("accepted status %d", v)
		}
	}
	for _, v := range []int{0, 4, 121} {
		bad := h
		bad.TimeoutSeconds = v
		if validateHealthCheck(&bad) == nil {
			t.Errorf("accepted timeout %d", v)
		}
	}
	h.Path, h.ExpectedStatus, h.TimeoutSeconds = "/health?ready=1", 204, 5
	if err := validateHealthCheck(&h); err != nil {
		t.Fatal(err)
	}
	cmd, limit := probeCommand(80, &h)
	if limit != 5*time.Second || !slices.Equal(cmd[4:], []string{"80", h.Path, "204"}) || strings.Contains(cmd[2], h.Path) {
		t.Fatal(cmd)
	}
	if cmd, limit = probeCommand(4000, nil); limit != 75*time.Second || !strings.Contains(cmd[2], "nc -w") {
		t.Fatal("旧版本 TCP 探测失效")
	}
	r := releaseAsRecord(WebsiteRecord{}, releaseRecord{ID: "old", HealthCheck: &h})
	if r.CurrentRelease.HealthCheck != &h {
		t.Fatal("回滚未保留就绪条件")
	}
}

func TestUnconfirmedDeploymentBlocksMutations(t *testing.T) {
	f := fixture(t, nil, nil, nil, nil)
	m := newDeploymentManager(f.service, deploymentEngine{limits: defaultDeploymentLimits()}, t.TempDir(), t.TempDir(), t.TempDir())
	t.Cleanup(func() { _ = m.Close(context.Background()) })
	f.service.deployments = m
	task := deploymentTask{ID: newDeploymentID(), ProjectID: "live", Name: "app", State: "unknown", BuildContainer: testContainerID, Pending: &WebsiteRecord{ID: "live"}}
	m.tasks[task.ID] = &task
	ctx := context.Background()
	_, toggle := f.service.SetRunning(ctx, "live", false)
	_, rollback := m.rollback(ctx, "live")
	_, reconcile := f.service.ReconcileProxy(ctx)
	for _, err := range []error{toggle, rollback, reconcile, f.service.Remove(ctx, "live"), m.cancelTask(task)} {
		if err == nil || (!strings.Contains(err.Error(), "部署任务") && !strings.Contains(err.Error(), "未确认")) {
			t.Fatalf("缺少变更保护: %v", err)
		}
	}
	if !m.blocked("", "app") || m.blocked("another", "other") {
		t.Fatal("任务互斥范围错误")
	}
}

func TestBuildDiagnostics(t *testing.T) {
	plan := planBuild(projectCandidate{Kind: KindJava, Tool: "maven", Wrapper: true}, buildConfig{}, "arm64")
	if !plan.integrated || !strings.Contains(plan.build, "unset MAVEN_CONFIG") || strings.Count(plan.build, "-Dmaven.repo.local=") != 2 || !strings.Contains(plan.build, "dependency:copy-dependencies -DincludeScope=runtime -DoutputDirectory=target/dependencies") {
		t.Fatal(plan.build)
	}
	for _, tc := range []struct{ tool, msg, want string }{
		{"git", "fatal: TLS handshake failed", "证书"}, {"git", "Authentication failed", "授权"}, {"maven", "Could not transfer artifact", "依赖仓库"}, {"gradle", "UnknownHostException", "分发包"},
	} {
		d := diagnostics{}
		_, _ = d.Write([]byte(tc.msg + " PRIVATE"))
		got := d.explain(tc.tool, true, errors.New("exit"))
		if !strings.Contains(got.Error(), tc.want) || strings.Contains(got.Error(), "PRIVATE") {
			t.Error(got)
		}
	}
}

func TestDeploymentCleanupScope(t *testing.T) {
	root := filepath.Join(t.TempDir(), "site")
	putFixture(t, root, map[string]string{"keep": "before"})
	if err := os.Mkdir(filepath.Join(root, ".releases"), 0755); err != nil {
		t.Fatal(err)
	}
	removeEmptyDeploymentDirs(root, deploymentTask{})
	if !hasDirectory(filepath.Join(root, ".releases")) {
		t.Fatal("误删已有空目录")
	}
	removeEmptyDeploymentDirs(root, deploymentTask{CreatedSiteRoot: true, CreatedReleases: true})
	if !exists(filepath.Join(root, "keep")) || hasDirectory(filepath.Join(root, ".releases")) {
		t.Fatal("站点已有文件或空目录处理错误")
	}
}

func TestExpiredDeploymentWorkspace(t *testing.T) {
	f := fixture(t, nil, nil, nil, nil)
	m := newDeploymentManager(f.service, deploymentEngine{limits: defaultDeploymentLimits()}, t.TempDir(), t.TempDir(), t.TempDir())
	t.Cleanup(func() { _ = m.Close(context.Background()) })
	s, err := m.newSource("archive", "source", "archive.zip")
	if err != nil {
		t.Fatal(err)
	}
	s.ExpiresAt = time.Now().Add(-time.Minute).UTC().Format(time.RFC3339)
	id := newDeploymentID()
	m.tasks[id] = &deploymentTask{ID: id, State: "awaiting-config", SourceID: s.ID, CreatedAt: time.Now().UTC().Format(time.RFC3339)}
	workspace := filepath.Join(m.sourceRoot, id+"-output")
	putFixture(t, workspace, map[string]string{".ready": "ready"})
	m.cleanup()
	if task, err := m.getTask(id); err != nil || task.State != "failed" || hasDirectory(workspace) || hasDirectory(m.sourceDir(s.ID)) {
		t.Fatal(task, err)
	}
}
