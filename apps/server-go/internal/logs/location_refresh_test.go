package logs

import (
	"context"
	"net/netip"
	"path/filepath"
	"slices"
	"testing"
	"testing/synctest"
	"time"
)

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
