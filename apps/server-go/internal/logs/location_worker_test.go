package logs

import (
	"context"
	"net/http"
	"net/netip"
	"path/filepath"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"
)

func waitForLocation(t *testing.T, svc *Service, keyword string, count int64) {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for {
		page, err := svc.LoginLog(loginLogListQuery{logListQuery: logListQuery{HasQ: true, Q: keyword}})
		if err != nil {
			t.Fatal(err)
		}
		if page.Total == count {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("查询 %q 命中 %d 条，期望 %d", keyword, page.Total, count)
		}
		time.Sleep(10 * time.Millisecond)
	}
}

func TestOnlineLocationSettingsAndRestart(t *testing.T) {
	path := filepath.Join(t.TempDir(), "logs.sqlite")
	svc := OpenService(path, nil)
	defer svc.Close()
	app := newLogsApp(svc)
	const endpoint = "/api/logs/login/online-location"
	put := func(body, origin string, status int) {
		t.Helper()
		res := doRequest(t, app, http.MethodPut, endpoint, body, "application/json", origin)
		if res.Code != status {
			t.Fatalf("保存开关状态码 %d：%s", res.Code, res.Body.String())
		}
	}
	put(`{"enabled":true}`, "https://example.org", 403)
	put(`{"enabled":"true"}`, sameOrigin, 400)
	put(`{}`, sameOrigin, 400)
	report := doRequest(t, app, http.MethodGet, "/api/logs/login", "", "", "")
	if jsonBodyOf(t, report)["onlineLocationEnabled"] != false {
		t.Fatal("默认应关闭")
	}
	put(`{"enabled":true}`, sameOrigin, 200)
	if err := svc.Close(); err != nil {
		t.Fatal(err)
	}
	reopened := OpenService(path, nil)
	defer reopened.Close()
	app = newLogsApp(reopened)
	report = doRequest(t, app, http.MethodGet, "/api/logs/login", "", "", "")
	if jsonBodyOf(t, report)["onlineLocationEnabled"] != true {
		t.Fatal("启动未恢复设置")
	}
	put(`{"enabled":false}`, sameOrigin, 200)
	if reopened.locations.enabled() {
		t.Fatal("未停止在线查询")
	}
}

func TestLocationBackfillAndCache(t *testing.T) {
	store := openTestStore(t, nil)
	svc := NewService(store, nil, nil)
	var calls atomic.Int32
	const location = "中国 江苏 徐州 电信"
	svc.locations.init(store, func(_ context.Context, ip netip.Addr) (string, time.Duration) {
		if ip.String() != "8.8.8.8" {
			t.Errorf("意外的查询 %s", ip)
		}
		calls.Add(1)
		return location, 0
	})
	defer svc.Close()
	const at = "2026-12-01T01:02:03.000Z"
	key := "old:1"
	store.InsertLogin(loginInsert{At: at, IP: "8.8.8.8", Location: "未知", UserAgent: "UA", Status: "failure", SourceKey: &key})
	store.InsertLogin(loginInsert{At: at, IP: "8.8.8.8", Location: "已记录", Status: "success"})
	for i := 0; i < 130; i++ {
		svc.RecordLogin(LoginRecord{IP: "192.0.2.1", Status: "failure"})
	}
	svc.RecordLogin(LoginRecord{IP: "::ffff:8.8.8.8", Status: "success"})
	if calls.Load() != 0 {
		t.Fatal("关闭时不应查询")
	}
	if err := svc.SetOnlineLocation(true); err != nil {
		t.Fatal(err)
	}
	waitForLocation(t, svc, "江苏", 2)
	svc.RecordLogin(LoginRecord{IP: "8.8.8.8", Status: "success"})
	waitForLocation(t, svc, "电信", 3)
	if err := svc.SetOnlineLocation(false); err != nil {
		t.Fatal(err)
	}
	if calls.Load() != 1 {
		t.Fatalf("相同公网 IP 查询 %d 次", calls.Load())
	}
	var row loginRecordJSON
	var size int
	if err := store.db.QueryRow("SELECT at, ip, location, user_agent, status, bytes FROM login_logs WHERE source_key = ?", key).Scan(&row.At, &row.IP, &row.Location, &row.UserAgent, &row.Status, &size); err != nil {
		t.Fatal(err)
	}
	if row != (loginRecordJSON{At: at, IP: "8.8.8.8", Location: location, UserAgent: "UA", Status: "failure"}) || size != recordBytes(row) {
		t.Fatalf("回填破坏原记录或字节统计：%+v %d", row, size)
	}
	svc.RecordLogin(LoginRecord{IP: "8.8.8.8", Status: "failure"})
	waitForLocation(t, svc, "已记录", 1)
	var count int
	if err := store.db.QueryRow("SELECT COUNT(*) FROM login_logs WHERE location = '未知'").Scan(&count); err != nil || count != 131 {
		t.Fatalf("关闭后未知归属地应保留 131 条，实际 %d：%v", count, err)
	}
}

func TestLocationCancellationDoesNotBlockLogin(t *testing.T) {
	store := openTestStore(t, nil)
	svc := NewService(store, nil, nil)
	started := make(chan struct{})
	svc.locations.init(store, func(ctx context.Context, _ netip.Addr) (string, time.Duration) {
		close(started)
		<-ctx.Done()
		return "迟到的结果", 0
	})
	defer svc.Close()
	if err := svc.SetOnlineLocation(true); err != nil {
		t.Fatal(err)
	}
	svc.RecordLogin(LoginRecord{IP: "1.1.1.1", Status: "failure", UserAgent: "UA"})
	select {
	case <-started:
	case <-time.After(3 * time.Second):
		t.Fatal("后台未查询")
	}
	svc.RecordLogin(LoginRecord{IP: "8.8.8.8", Status: "success", UserAgent: "UA"})
	waitForLocation(t, svc, "未知", 2)
	if err := svc.SetOnlineLocation(false); err != nil {
		t.Fatal(err)
	}
	waitForLocation(t, svc, "未知", 2)
}

func TestLocationRateLimitAndRecovery(t *testing.T) {
	store := openTestStore(t, nil)
	svc := NewService(store, nil, nil)
	calls := make(chan time.Time, 3)
	svc.locations.init(store, func(ctx context.Context, ip netip.Addr) (string, time.Duration) {
		calls <- time.Now()
		if len(calls) == 1 {
			return "", time.Second
		}
		return "恢复查询", 0
	})
	defer svc.Close()
	svc.RecordLogin(LoginRecord{IP: "1.1.1.1", Status: "failure"})
	if err := svc.SetOnlineLocation(true); err != nil {
		t.Fatal(err)
	}
	waitForLocation(t, svc, "恢复查询", 1)
	first, second := <-calls, <-calls
	if second.Sub(first) < time.Second {
		t.Fatal("限流后过早重试")
	}
}

func TestLocationRetryAndExpiry(t *testing.T) {
	path := filepath.Join(t.TempDir(), "logs.sqlite")
	synctest.Test(t, func(t *testing.T) {
		store, err := openLogStore(path, nil)
		if err != nil {
			t.Fatal(err)
		}
		svc := NewService(store, nil, nil)
		defer svc.Close()
		var calls atomic.Int32
		svc.locations.init(store, func(context.Context, netip.Addr) (string, time.Duration) {
			if calls.Add(1) == 1 {
				return "", 0
			}
			return "查询结果", 0
		})
		if err := svc.SetOnlineLocation(true); err != nil {
			t.Fatal(err)
		}
		login := LoginRecord{IP: "1.1.1.1", Status: "failure", UserAgent: "UA"}
		svc.RecordLogin(login)
		synctest.Wait()
		svc.RecordLogin(login)
		synctest.Wait()
		if calls.Load() != 1 {
			t.Fatal("短期失败不应立即重复请求")
		}
		time.Sleep(locationRetryInterval)
		synctest.Wait()
		waitForLocation(t, svc, "查询结果", 2)
		time.Sleep(23 * time.Hour)
		svc.RecordLogin(login)
		synctest.Wait()
		if calls.Load() != 2 {
			t.Fatal("一天内应复用查询结果")
		}
		time.Sleep(time.Hour)
		svc.RecordLogin(login)
		synctest.Wait()
		if calls.Load() != 3 {
			t.Fatal("满一天后新登录应重新查询")
		}
		waitForLocation(t, svc, "查询结果", 4)
	})
}
