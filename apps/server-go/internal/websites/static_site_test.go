package websites

import (
	"context"
	"encoding/json"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/contract"
)

func integrationCaddy(t *testing.T) caddyChannel {
	t.Helper()
	socket := os.Getenv("ELYSIAN_TEST_CADDY_SOCKET")
	if socket == "" {
		t.Fatal("请提供独立测试 Caddy 的 ELYSIAN_TEST_CADDY_SOCKET")
	}
	return caddyChannelAdapter{admin: NewCaddyAdmin(socket), listen: CaddyAdminListen(socket)}
}
func TestCaddyStaticProjection(t *testing.T) {
	id := newDeploymentID()
	direct := CaddyManagedSite{ID: id, Root: "/srv/test", Port: 18222, SPA: true}
	domain := CaddyManagedSite{ID: newDeploymentID(), Domain: "static.example.org", Root: "/srv/other"}
	sites := []CaddyManagedSite{domain, direct, {Domain: "service.example.org", Port: 3000}}
	config := parseJSONValue(mustCaddyConfig(t, sites))
	if len(AppliedManagedHosts(sites, config)) != 3 {
		t.Fatal("站点配置不完整")
	}
	direct.Root = "/srv/old"
	if staticApplied(config, direct) {
		t.Fatal("根目录不符")
	}
	domain.SPA = true
	if staticApplied(config, domain) {
		t.Fatal("SPA 漂移")
	}
}
func TestStaticNoLinks(t *testing.T) {
	root := t.TempDir()
	putFixture(t, root, map[string]string{"index.html": "ok"})
	for _, file := range []string{".env", ".git-credentials", "secret.key", "nested/.env.local"} {
		putFixture(t, root, map[string]string{file: "private"})
		if err := walkStatic(t.Context(), root, false, nil); err == nil {
			t.Fatal(file)
		}
		os.Remove(filepath.Join(root, file))
	}
	if err := os.Link(filepath.Join(root, "index.html"), filepath.Join(root, "copy")); err != nil {
		t.Fatal(err)
	}
	if err := walkStatic(t.Context(), root, false, nil); err == nil {
		t.Fatal("硬链接")
	}
}

// 独立 Caddy 以普通用户运行时，需要能穿过测试根，不能放在 0700 的 t.TempDir 下。
func caddyTestRoot(t *testing.T) string {
	t.Helper()
	root, err := os.MkdirTemp("", "elysian-caddy-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(root) })
	if err = os.Chmod(root, 0755); err != nil {
		t.Fatal(err)
	}
	return root
}

func TestStaticCaddyReal(t *testing.T) {
	if os.Getenv("ELYSIAN_TEST_CADDY_SOCKET") == "" {
		t.Skip("需隔离 Caddy")
	}
	root := caddyTestRoot(t)
	s := NewWebsiteService(serviceDeps{registry: NewMemoryWebsiteRegistry(), caddy: integrationCaddy(t), dockerDisabled: true, docker: NewWebsiteDocker(nil, nil), mountRoot: root, listPortBindings: nil})
	s.deps.listPortBindings = func(context.Context) ([]contract.PortBindingView, error) { return nil, errDockerUnavailable }
	ctx := t.Context()
	result, err := s.Create(ctx, nodeDirectRequest(t, KindHTML, 18332, "direct"))
	if err != nil {
		t.Fatal(err)
	}
	id := result.Project.ID
	putFixture(t, result.Project.RootDir, map[string]string{"index.html": "home", "assets/app.js": "code"})
	project, err := s.SetRunning(ctx, id, true)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := s.Remove(context.Background(), id); err != nil {
			t.Error(err)
		}
	})
	if project.ContainerID != nil || !project.RouteApplied || project.RunState != "running" {
		t.Fatal(project)
	}
	row, _ := s.record(ctx, id)
	next := copyRecord(row)
	next.CurrentRelease.SPAFallback = true
	if err = s.applyStatic(ctx, &row, next, nil); err != nil {
		t.Fatal(err)
	}
	client := http.Client{Timeout: time.Second}
	for path, status := range map[string]int{"/": 200, "/dashboard?secret=bad": 200, "/api/missing": 404, "/assets/missing.js": 404, "/missing.css": 404, "/assets/app.js": 200} {
		req, _ := http.NewRequest("GET", "http://127.0.0.1:18332"+path, nil)
		req.Header.Set("Accept", "text/html")
		req.Header.Set("Authorization", "secret")
		res, err := client.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		res.Body.Close()
		if res.StatusCode != status {
			t.Errorf("%s: %d", path, res.StatusCode)
		}
	}
	raw, e := os.ReadFile(filepath.Join(accessRoot, id, "access.log"))
	if e != nil {
		t.Fatal(e)
	}
	lines := strings.Split(strings.TrimSpace(string(raw)), "\n")
	if len(lines) != 6 {
		t.Errorf("日志条数 %d", len(lines))
	}
	for _, line := range lines {
		var fields map[string]any
		if e = json.Unmarshal([]byte(line), &fields); e != nil || len(fields) != 3 || fields["path"] == nil || fields["status"] == nil || fields["duration"] == nil || strings.Contains(line, "secret") {
			t.Fatalf("日志字段有误 %s", line)
		}
	}
	page, e := s.accessLogs(ctx, id, "")
	if e != nil || len(page.Entries) != 6 {
		t.Fatal(e, page)
	}
	if _, err = s.SetRunning(ctx, id, false); err != nil {
		t.Fatal(err)
	}
}
