package logs

import (
	"context"
	"encoding/json"
	"net/http"
	"net/netip"
	"path/filepath"
	"slices"
	"testing"
	"testing/synctest"
	"time"
)

func TestRefreshLoginLocationsRoute(t *testing.T) {
	store := openTestStore(t, nil)
	svc := NewService(store, nil, nil)
	const location = "中国 江苏 \"徐州\" 电信"
	var calls []string
	svc.locations.init(store, func(_ context.Context, ip netip.Addr) (string, time.Duration) {
		calls = append(calls, ip.String())
		if ip.String() == "8.8.8.8" {
			return location, 0
		}
		return "", 0
	})
	defer svc.Close()
	app := newLogsApp(svc)
	const endpoint = "/api/logs/login/locations/refresh"
	const at = "2026-12-01T01:02:03.000Z"
	store.InsertLogin(loginInsert{At: at, IP: "::ffff:8.8.8.8", Location: "旧地区", UserAgent: "UA", Status: "success"})
	for range 130 {
		svc.RecordLogin(LoginRecord{IP: "8.8.8.8", Status: "failure"})
	}
	store.InsertLogin(loginInsert{At: at, IP: "1.1.1.1", Location: "保留地区", Status: "success"})
	for _, raw := range []string{"127.0.0.1", "192.168.1.1", "192.0.2.1", "无效地址"} {
		svc.RecordLogin(LoginRecord{IP: raw, Status: "success"})
	}

	if res := doRequest(t, app, http.MethodPost, endpoint, "{}", "application/json", "https://example.org"); res.Code != http.StatusForbidden {
		t.Fatalf("跨源请求状态码 %d", res.Code)
	}
	res := doRequest(t, app, http.MethodPost, endpoint, "{}", "application/json", sameOrigin)
	var report LoginLocationReport
	if res.Code != http.StatusOK || json.Unmarshal(res.Body.Bytes(), &report) != nil ||
		report != (LoginLocationReport{TotalIPs: 2, ResolvedIPs: 1, UpdatedRows: 131}) {
		t.Fatalf("获取结果 %d %s", res.Code, res.Body.String())
	}
	if svc.locations.enabled() || !slices.Equal(calls, []string{"1.1.1.1", "8.8.8.8"}) {
		t.Fatalf("意外修改自动开关或重复查询：%v", calls)
	}
	waitForLocation(t, svc, "徐州", 131)
	waitForLocation(t, svc, "保留地区", 1)
	var size int
	err := store.db.QueryRow("SELECT bytes FROM login_logs WHERE ip = ?", "::ffff:8.8.8.8").Scan(&size)
	want := recordBytes(loginRecordJSON{At: at, IP: "::ffff:8.8.8.8", Location: location, UserAgent: "UA", Status: "success"})
	if err != nil || size != want {
		t.Fatalf("更新字节数 %d，期望 %d：%v", size, want, err)
	}
}

func TestRefreshLoginLocationsSharesBatchAndCommitsOnce(t *testing.T) {
	path := filepath.Join(t.TempDir(), "logs.sqlite")
	synctest.Test(t, func(t *testing.T) {
		store, err := openLogStore(path, nil)
		if err != nil {
			t.Fatal(err)
		}
		svc := NewService(store, nil, nil)
		defer svc.Close()
		calls := make(chan string, 4)
		svc.locations.init(store, func(_ context.Context, ip netip.Addr) (string, time.Duration) {
			calls <- ip.String()
			return "新地区", 0
		})
		for _, ip := range []string{"1.1.1.1", "2606:4700:4700::1111", "2606:4700:4700:0:0:0:0:1111"} {
			store.InsertLogin(loginInsert{At: "2026-12-01T01:02:03.000Z", IP: ip, Location: "旧地区", Status: "success"})
		}
		results := make(chan LoginLocationReport, 2)
		refresh := func() {
			report, err := svc.RefreshLoginLocations(t.Context())
			if err != nil {
				t.Errorf("获取失败：%v", err)
			}
			results <- report
		}
		go refresh()
		synctest.Wait()
		// 第二个地址正在等待配额，读操作应看到整批的旧值。
		if len(calls) != 1 || <-calls != "2606:4700:4700::1111" {
			t.Fatal("预期只查完第一个 IP")
		}
		waitForLocation(t, svc, "旧地区", 3)
		go refresh()
		for range 2 {
			if report := <-results; report != (LoginLocationReport{TotalIPs: 2, ResolvedIPs: 2, UpdatedRows: 3}) {
				t.Fatalf("未共享整批结果：%+v", report)
			}
		}
		waitForLocation(t, svc, "新地区", 3)
		if len(calls) != 1 || <-calls != "1.1.1.1" {
			t.Fatal("剩余应只查询第二个 IP")
		}
	})
}

func TestRefreshLoginLocationsCancelledAndRetried(t *testing.T) {
	store := openTestStore(t, nil)
	svc := NewService(store, nil, nil)
	started := make(chan struct{})
	svc.locations.init(store, func(ctx context.Context, _ netip.Addr) (string, time.Duration) {
		select {
		case <-started:
			return "重试成功", 0
		default:
			close(started)
			<-ctx.Done()
			return "取消的结果", 0
		}
	})
	defer svc.Close()
	svc.RecordLogin(LoginRecord{IP: "10.0.0.1", Status: "success"})
	if report, err := svc.RefreshLoginLocations(t.Context()); err != nil || report != (LoginLocationReport{}) {
		t.Fatalf("仅内网应直接返回空统计：%+v %v", report, err)
	}
	svc.RecordLogin(LoginRecord{IP: "8.8.8.8", Status: "success"})
	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	finished := make(chan error, 1)
	go func() {
		_, err := svc.RefreshLoginLocations(ctx)
		finished <- err
	}()
	<-started
	cancel()
	if err := <-finished; err != context.Canceled {
		t.Fatalf("应取消手动查询：%v", err)
	}
	report, err := svc.RefreshLoginLocations(t.Context())
	if err != nil || report.UpdatedRows != 1 {
		t.Fatalf("取消后重新获取失败：%+v %v", report, err)
	}
	waitForLocation(t, svc, "重试成功", 1)
}

func TestRefreshLoginLocationsSharesPendingAutomaticLookupAndHonorsRateLimit(t *testing.T) {
	path := filepath.Join(t.TempDir(), "logs.sqlite")
	synctest.Test(t, func(t *testing.T) {
		store, err := openLogStore(path, nil)
		if err != nil {
			t.Fatal(err)
		}
		svc := NewService(store, nil, nil)
		defer svc.Close()
		finish := make(chan struct{})
		var calls []string
		svc.locations.init(store, func(ctx context.Context, ip netip.Addr) (string, time.Duration) {
			calls = append(calls, ip.String())
			if ip.String() == "8.8.8.8" {
				select {
				case <-ctx.Done():
					return "", 0
				case <-finish:
					return "新地区", 0
				}
			}
			return "", time.Minute
		})
		for _, ip := range []string{"1.1.1.1", "9.9.9.9", "8.8.8.8"} {
			store.InsertLogin(loginInsert{At: "2026-12-01T01:02:03.000Z", IP: ip, Location: "已保存", Status: "success"})
		}
		svc.RecordLogin(LoginRecord{IP: "8.8.8.8", Status: "failure"})
		if err := svc.SetOnlineLocation(true); err != nil {
			t.Fatal(err)
		}
		synctest.Wait()
		if len(calls) != 1 {
			t.Fatal("自动查询尚未开始")
		}
		go func() {
			synctest.Wait()
			close(finish)
		}()
		report, err := svc.RefreshLoginLocations(t.Context())
		if err != nil || report != (LoginLocationReport{TotalIPs: 3, ResolvedIPs: 1, UpdatedRows: 2, RateLimited: true}) {
			t.Fatalf("限流回执不正确：%+v %v", report, err)
		}
		waitForLocation(t, svc, "新地区", 2)
		waitForLocation(t, svc, "已保存", 2)
		if !slices.Equal(calls, []string{"8.8.8.8", "9.9.9.9"}) {
			t.Fatalf("自动及手动重复请求或限流后仍然访问：%v", calls)
		}
	})
}
