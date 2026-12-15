package panel

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/config"
)

type retryTestSource struct {
	calls int
}

func (s *retryTestSource) Check(context.Context, UpdateChannel) (Update, error) { return Update{}, nil }
func (s *retryTestSource) History(context.Context, UpdateChannel, int) ([]CommitLog, error) {
	return nil, nil
}
func (s *retryTestSource) Download(_ context.Context, _, dir string) error {
	s.calls++
	if s.calls == 1 {
		return errors.New("模拟下载中断")
	}
	return os.MkdirAll(dir, 0700)
}

type retryTestHost struct {
	*fakeHost
	preflights int
}

func (h *retryTestHost) Preflight(ctx context.Context, old, next config.PanelNetwork) error {
	h.preflights++
	return h.fakeHost.Preflight(ctx, old, next)
}

func failedDownloadRecord(r taskRecord) taskRecord {
	r.TargetCommit = strings.Repeat("b", 40)
	r.UpdateChannel = ChannelRelease
	r.UpdateSource = SourceGitHub
	r.UpdateDelivery = PrecompiledDelivery
	r.ReleaseTag = "v1.2.0"
	r.State = "failed"
	r.Phase = "finished"
	r.FailedPhase = "downloading-release"
	r.Error = "GitHub 安装包下载连续 2 分钟未收到数据，未切换版本"
	r.Download = &downloadProgress{
		FileName: "elysian-linux-amd64.tar.gz", Status: "downloading",
		CompletedBytes: 12, TotalBytes: 100, UpdatedAt: time.Now().UTC(),
	}
	return r
}

func TestRetryDownloadReusesTaskAndDispatches(t *testing.T) {
	worker, record, host := setupWorker(t, "update")
	record = failedDownloadRecord(record)
	if err := worker.Store.save(record); err != nil {
		t.Fatal(err)
	}
	manager := Manager{
		Store: worker.Store, Host: host, Ports: record.OldPorts, Enabled: true,
		Executable: filepath.Join(worker.install(), "releases", "old", "elysian"),
	}
	got, err := manager.RetryDownload(context.Background(), record.ID)
	if err != nil || got.ID != record.ID || got.State != "queued" || got.Phase != "downloading-release" {
		t.Fatalf("重新下载任务状态错误：%+v %v", got, err)
	}
	if host.dispatched != 1 {
		t.Fatalf("重新下载未派发维护任务：%d", host.dispatched)
	}
	stored, err := worker.Store.read(record.ID)
	if err != nil || !stored.RetryDownload || stored.Download != nil || stored.FailedPhase != "" || stored.Error != "" || stored.RequestID != record.RequestID {
		t.Fatalf("重新下载未保留任务并清理失败现场：%+v %v", stored, err)
	}
	if _, err := os.Stat(stored.Worker); err != nil {
		t.Fatalf("未重建维护程序：%v", err)
	}
	logs, err := os.ReadFile(worker.Store.logPath(record.ID))
	if err != nil || !strings.Contains(string(logs), "重新下载安装包") {
		t.Fatalf("重新下载日志缺失：%s %v", logs, err)
	}
	// 响应丢失后的重复请求返回同一活动任务，不重复派发。
	again, err := manager.RetryDownload(context.Background(), record.ID)
	if err != nil || again.ID != record.ID || host.dispatched != 1 {
		t.Fatalf("重复重新下载请求未幂等：%+v %v %d", again, err, host.dispatched)
	}
}

func TestRetryDownloadRejectsIneligibleTask(t *testing.T) {
	worker, record, host := setupWorker(t, "update")
	record.State = "failed"
	record.Phase = "finished"
	record.FailedPhase = "preparing-release"
	if err := worker.Store.save(record); err != nil {
		t.Fatal(err)
	}
	manager := Manager{Store: worker.Store, Host: host, Ports: record.OldPorts, Enabled: true}
	if _, err := manager.RetryDownload(context.Background(), record.ID); err == nil || !strings.Contains(err.Error(), "下载阶段失败") {
		t.Fatalf("非下载阶段失败被接受：%v", err)
	}
	if host.dispatched != 0 {
		t.Fatalf("拒绝请求仍派发任务：%d", host.dispatched)
	}
}

func TestRetryDownloadSkipsEnvironmentCheckAndCompletesSameTask(t *testing.T) {
	worker, record, baseHost := setupWorker(t, "update")
	host := &retryTestHost{fakeHost: baseHost}
	worker.Host = host
	source := &retryTestSource{}
	worker.Source = source
	record = failedDownloadRecord(record)
	record.State = "queued"
	record.Phase = "checking"
	record.FailedPhase = ""
	record.Error = ""
	record.Download = nil
	record.RetryDownload = false
	host.candidate = filepath.Join(worker.install(), "releases", "new", "elysian")
	if err := os.MkdirAll(filepath.Dir(host.candidate), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(host.candidate, []byte("new"), 0755); err != nil {
		t.Fatal(err)
	}
	if err := worker.Store.save(record); err != nil {
		t.Fatal(err)
	}
	// 首次下载失败：走完整检查环境阶段。
	if err := worker.Run(context.Background(), record.ID); err == nil {
		t.Fatal("首次下载应失败")
	}
	first, err := worker.Store.read(record.ID)
	if err != nil || first.State != "failed" || first.FailedPhase != "downloading-release" || host.preflights != 1 || source.calls != 1 {
		t.Fatalf("首次失败现场不符：%+v %v preflights=%d calls=%d", first, err, host.preflights, source.calls)
	}
	manager := Manager{
		Store: worker.Store, Host: host, Ports: first.OldPorts, Enabled: true,
		Executable: filepath.Join(worker.install(), "releases", "old", "elysian"),
	}
	if _, err := manager.RetryDownload(context.Background(), record.ID); err != nil {
		t.Fatal(err)
	}
	if err := worker.Run(context.Background(), record.ID); err != nil {
		t.Fatalf("重新下载未完成：%v", err)
	}
	got, err := worker.Store.read(record.ID)
	if err != nil || got.State != "succeeded" || got.ID != record.ID || source.calls != 2 {
		t.Fatalf("重新下载未复用原任务完成：%+v %v calls=%d", got, err, source.calls)
	}
	// 首次任务调用一次初始预检；重试跳过初始检查，只保留防火墙与停止后的两次切换前预检。
	if host.preflights != 3 {
		t.Fatalf("重新下载仍重复执行了初始环境检查：%d", host.preflights)
	}
	logs, err := os.ReadFile(worker.Store.logPath(record.ID))
	if err != nil {
		t.Fatal(err)
	}
	if strings.Count(string(logs), "检查部署环境") != 1 || !strings.Contains(string(logs), "重新下载安装包") {
		t.Fatalf("重新下载日志顺序不符：%s", logs)
	}
}
