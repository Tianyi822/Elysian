package execution

import (
	"context"

	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"

	"strings"
	"testing"
	"time"

	"elysian/server/internal/agent/execution/config"
	"elysian/server/internal/agent/mcp"
)

func TestMain(m *testing.M) {
	if len(os.Args) > 1 && os.Args[1] == "agent-exec-supervisor" {
		if ServeSupervisor(context.Background(), os.Stdin, os.Stdout) != nil {
			os.Exit(1)
		}
		os.Exit(0)
	}
	os.Exit(m.Run())
}

func TestRealStdioGrantAndIndependentLifetime(t *testing.T) {
	image := os.Getenv("ELYSIAN_EXECUTION_TEST_IMAGE")
	if image == "" {
		t.Skip("设置已有本地 Python 镜像完整摘要后运行真实 stdio 验收")
	}
	origin := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { _, _ = io.WriteString(w, "stdio authorized") }))
	defer origin.Close()
	binary, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	grant := &config.Grant{ID: "grant-" + strings.Repeat("a", 32), Revision: 1, Name: "stdio授权", Enabled: true, Network: []config.NetworkEndpoint{{Scheme: "http", Host: "service.example.com", Port: 80}}}
	e, err := New(Options{SocketPath: "/var/run/docker.sock", SupervisorPath: binary, MountRoot: "/tmp", Authorize: func(context.Context, string) error { return nil }, ResolveGrant: func(id string, revision int) (*config.Grant, error) {
		if id != grant.ID || revision != 1 {
			t.Error("未固定授权修订")
		}
		return grant, nil
	}, LookupIP: func(context.Context, string) ([]net.IPAddr, error) {
		return []net.IPAddr{{IP: net.ParseIP("8.8.8.8")}}, nil
	}, DialContext: func(ctx context.Context, network, address string) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, network, strings.TrimPrefix(origin.URL, "http://"))
	}})
	if err != nil {
		t.Fatal(err)
	}
	defer e.Close(context.Background())
	e.options.MCPDispatchID = func(context.Context) string { return "dispatch-stdio-grant-test" }
	startup, cancel := context.WithCancel(context.Background())
	process, err := e.Open(startup, mcp.Server{ID: "stdio-grant-test", Revision: 1, Stdio: &mcp.ContainerSpec{Image: image, GrantID: grant.ID, GrantRevision: 1, Command: []string{"python3", "-u", "-c", `import os,sys,urllib.request
assert os.getcwd() == '/tmp'
assert not os.path.exists('/workspace')
for line in sys.stdin:
    print(urllib.request.urlopen('http://service.example.com/',timeout=5).read().decode(),flush=True)
`}}})
	if err != nil {
		cancel()
		t.Fatal(err)
	}
	cancel()
	readDone := make(chan string, 1)
	go func() {
		var raw [17]byte
		_, err := io.ReadFull(process.Stdout(), raw[:])
		if err != nil {
			readDone <- err.Error()
			return
		}
		readDone <- string(raw[:])
	}()
	go io.Copy(io.Discard, process.Stderr())
	if _, err = io.WriteString(process.Stdin(), "query\n"); err != nil {
		t.Fatal(err)
	}
	select {
	case got := <-readDone:
		if got != "stdio authorized\n" {
			t.Fatalf("stdio=%q", got)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("stdio request timed out")
	}
	ctx, done := context.WithTimeout(context.Background(), 5*time.Second)
	defer done()
	if err = e.RevokeGrant(ctx, grant.ID, grant.Revision); err != nil {
		t.Fatal(err)
	}
}
