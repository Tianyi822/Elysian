//go:build linux || darwin

package cli

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"elysian/server/internal/cli/client"
	"github.com/creack/pty"
)

func TestUpgradeMonitorPTYExitAndResume(t *testing.T) {
	master, tty, err := pty.Open()
	if err != nil {
		t.Skip(err)
	}
	defer master.Close()
	defer tty.Close()
	f := &fakeMaintenance{}
	runtime, state := upgradeFixture(t, f)
	runtime.pause = pauseUpgrade
	f.report = func(string, int64) (client.PanelTaskReport, error) {
		task := completedUpgrade()
		task.State = "running"
		task.Phase = "building"
		return client.PanelTaskReport{Task: task, Logs: "构建仍在执行\n"}, nil
	}
	out := &signalWriter{first: make(chan struct{})}
	done := make(chan int, 1)
	go func() { code, _ := monitorUpgrade(context.Background(), tty, out, true, runtime, state); done <- code }()
	waitFor(t, out, "构建进度", func(s string) bool { return strings.Contains(s, "构建新版本") })
	if _, err := master.Write([]byte{3}); err != nil {
		t.Fatal(err)
	}
	select {
	case code := <-done:
		if code != 130 {
			t.Fatalf("Ctrl+C code=%d", code)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("退出监控没有收敛")
	}
	if strings.Contains(out.String(), "\x1b[?1049h") {
		t.Fatal("不应进入全屏替代缓冲区")
	}
	saved, err := runtime.store.read(state.BaseURL, state.PanelHome)
	if err != nil || saved == nil || saved.TaskID == "" {
		t.Fatalf("恢复指针=%+v err=%v", saved, err)
	}
	f.report = nil
	var resumed bytes.Buffer
	code, err := monitorUpgrade(context.Background(), nil, &resumed, false, runtime, *saved)
	if code != 0 || err != nil || f.submits != 1 {
		t.Fatalf("恢复结果 code=%d err=%v submits=%d", code, err, f.submits)
	}
	if !strings.Contains(resumed.String(), "运行版本已核对") {
		t.Fatalf("缺少最终核对：%s", &resumed)
	}
}

func TestUpgradeLoginViaPTY(t *testing.T) {
	const password = "maintenance-test-password"
	for _, tc := range []struct {
		name, saved, cancel  string
		nonInteractive       bool
		logins, probes, info int32
		code                 int
	}{
		{name: "first login", logins: 1, info: 1},
		{name: "saved session", saved: "current", probes: 1, info: 1},
		{name: "expired session", saved: "expired", probes: 1, logins: 1, info: 1},
		{name: "escape", cancel: "\x1b"},
		{name: "interrupt", cancel: "\x03", code: 130},
		{name: "non-interactive saved session", saved: "current", nonInteractive: true, info: 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			home := t.TempDir()
			t.Setenv("HOME", home)
			panelHome := filepath.Join(home, "panel")
			var logins, probes, info atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				switch r.URL.Path {
				case "/api/health":
					fmt.Fprint(w, `{"ok":true}`)
				case "/api/auth/session":
					probes.Add(1)
					if r.URL.Query().Get("passive") != "1" {
						t.Error("已保存的会话须被动判活")
					}
					fmt.Fprintf(w, `{"authenticated":%t}`, r.Header.Get("Cookie") == "elysian_session=current")
				case "/api/auth/login":
					logins.Add(1)
					var body map[string]string
					if json.NewDecoder(r.Body).Decode(&body) != nil || body["username"] != "admin" || body["password"] != password || body["client"] != "cli" {
						t.Error("维护登录请求不符合契约")
						w.WriteHeader(http.StatusUnauthorized)
						return
					}
					http.SetCookie(w, &http.Cookie{Name: "elysian_session", Value: "current"})
					fmt.Fprint(w, `{"ok":true}`)
				case "/api/panel/":
					info.Add(1)
					if r.Header.Get("Cookie") != "elysian_session=current" {
						t.Error("更新请求没有使用有效 CLI 会话")
						w.WriteHeader(http.StatusUnauthorized)
						return
					}
					fmt.Fprint(w, `{"available":true}`)
				case "/api/panel/update":
					fmt.Fprint(w, `{"available":false,"source":"github","delivery":"precompiled/v1","channel":"release","message":"已是最新版本"}`)
				default:
					t.Errorf("更新发出了意外请求：%s %s", r.Method, r.URL.Path)
					http.NotFound(w, r)
				}
			}))
			defer server.Close()
			writeNetworkConfig(t, panelHome, srvPort(t, server))
			store, err := newCLIStore("")
			if err != nil {
				t.Fatal(err)
			}
			if tc.saved != "" {
				if err := store.WriteSession(StoredSession{BaseURL: server.URL, Cookie: tc.saved}); err != nil {
					t.Fatal(err)
				}
			}
			legacyPath := filepath.Join(store.dir, "state.json")
			const legacyState = `{"version":2,"drafts":{"session":"用户的旧草稿"}}`
			if err := os.MkdirAll(store.dir, 0o700); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(legacyPath, []byte(legacyState), 0o600); err != nil {
				t.Fatal(err)
			}
			d := fakeDeps()
			d.getenv = func(string) string { return panelHome }
			opts := upgradeOptions{Channel: "release", Yes: true}
			out := &signalWriter{first: make(chan struct{})}
			var stderr bytes.Buffer
			if tc.nonInteractive {
				if code := runUpgrade(opts, nil, out, &stderr, d); code != tc.code {
					t.Fatalf("非交互更新退出码 %d：%s", code, &stderr)
				}
			} else {
				master, tty, err := pty.Open()
				if err != nil {
					t.Skip(err)
				}
				defer master.Close()
				defer tty.Close()
				if err := pty.Setsize(tty, &pty.Winsize{Rows: 24, Cols: 80}); err != nil {
					t.Fatal(err)
				}
				done := make(chan int, 1)
				go func() { done <- runUpgrade(opts, tty, out, &stderr, d) }()
				if tc.saved != "current" {
					waitFor(t, out, "管理员登录", func(s string) bool { return strings.Contains(s, "管理员登录") })
					if tc.cancel != "" {
						if _, err := master.Write([]byte(tc.cancel)); err != nil {
							t.Fatal(err)
						}
					} else {
						if _, err := master.Write([]byte("\t" + password)); err != nil {
							t.Fatal(err)
						}
						waitFor(t, out, "密码遮蔽", func(s string) bool { return strings.Contains(s, "••") })
						if _, err := master.Write([]byte("\r")); err != nil {
							t.Fatal(err)
						}
					}
				}
				select {
				case code := <-done:
					if code != tc.code {
						t.Fatalf("更新退出码 %d，期望 %d：%s", code, tc.code, &stderr)
					}
				case <-time.After(10 * time.Second):
					t.Fatal("更新登录未退出")
				}
			}
			if strings.Contains(out.String(), password) || strings.Contains(stderr.String(), password) {
				t.Fatal("终端输出包含密码明文")
			}
			if tc.saved == "current" && strings.Contains(out.String(), "管理员登录") {
				t.Fatal("有效的本地会话应直接复用")
			}
			if logins.Load() != tc.logins || probes.Load() != tc.probes || info.Load() != tc.info {
				t.Fatalf("请求数错误：登录 %d、判活 %d、维护 %d", logins.Load(), probes.Load(), info.Load())
			}
			saved, err := store.ReadSession()
			if err != nil || tc.info != 0 && saved.Cookie != "current" || tc.info == 0 && saved.Cookie != "" {
				t.Fatal("本地登录保存结果错误")
			}
			if data, err := os.ReadFile(legacyPath); err != nil || string(data) != legacyState {
				t.Fatal("面板更新改变了旧草稿文件")
			}
		})
	}
}
