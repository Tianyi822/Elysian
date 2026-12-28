package app

import (
	"encoding/json"
	"fmt"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"elysian/server/internal/contract"
	"elysian/server/internal/paths"
)

// 使用真实时钟等待下一整分钟，仅在隔离的 Linux 开发容器显式运行。
func TestCronLiveMinute(t *testing.T) {
	if os.Getenv("ELYSIAN_TEST_CRON_LIVE") != "1" {
		t.Skip("未启用真实定时调度联调")
	}
	runtime, session, _ := newCronAssemblyFixture(t, true)
	request := func(method, path, body string, want int, out any) {
		t.Helper()
		rec := httptest.NewRecorder()
		runtime.ServeHTTP(rec, cronAdminRequest(method, "/api/cron/jobs"+path, body, session))
		if rec.Code != want {
			t.Fatalf("%s %s 状态码 %d", method, path, rec.Code)
		}
		if err := json.Unmarshal(rec.Body.Bytes(), out); err != nil {
			t.Fatal(err)
		}
	}
	var job contract.ScheduledJob
	// 让“中”和时钟图标分别从第 32767、65535 字节偏移开始。
	request("POST", "", `{"name":"整分执行联调","enabled":true,"schedule":"* * * * *","payload":{"mode":"inline","runtime":"sh","content":"markers() { i=0; while [ $i -lt $1 ]; do echo cron-test-marker; i=$((i+1)); done; }; echo begin; markers 1927; printf AA中; markers 1927; echo BBBBBB🕒; markers 1000; echo end=$TEST_MARKER"},"env":[{"key":"TEST_MARKER","value":"cron-test-only-value","secret":true}]}`, 201, &job)
	if job.NextRunAt == nil {
		t.Fatal("缺少首次调度时间")
	}
	due, err := time.Parse(time.RFC3339, *job.NextRunAt)
	if err != nil {
		t.Fatal(err)
	}
	t.Logf("等待服务器触发 %s", *job.NextRunAt)
	time.Sleep(time.Until(due))
	var report contract.ScheduledJobListReport
	for time.Now().Before(due.Add(10 * time.Second)) {
		request("GET", "", "", 200, &report)
		if len(report.Jobs) == 1 && report.Jobs[0].LastRun != nil && report.Jobs[0].LastRun.Status != "running" {
			break
		}
		time.Sleep(100 * time.Millisecond)
	}
	if len(report.Jobs) != 1 || report.Jobs[0].NextRunAt == nil || *report.Jobs[0].NextRunAt != due.Add(time.Minute).Format(time.RFC3339) {
		t.Fatal("下次触发时间未推进")
	}
	var runs struct{ Runs []contract.ScheduledRun }
	request("GET", "/"+job.ID+"/runs", "", 200, &runs)
	if len(runs.Runs) != 1 || runs.Runs[0].Trigger != "scheduled" || runs.Runs[0].Status != "succeeded" || report.Jobs[0].LastRun == nil || report.Jobs[0].LastRun.ID != runs.Runs[0].ID {
		t.Fatal("自动执行与列表或历史不一致")
	}
	var first, last contract.CronRunLogsPage
	path := "/" + job.ID + "/runs/" + runs.Runs[0].ID + "/logs"
	request("GET", path, "", 200, &first)
	if first.Next != 65535 || first.Next >= first.Total {
		t.Fatalf("首字节窗口未在完整字符处结束 %d", first.Next)
	}
	request("GET", fmt.Sprintf("%s?offset=%d", path, first.Next), "", 200, &last)
	lines := strings.Join(append(first.Lines, last.Lines...), "")
	block := strings.Repeat("cron-test-marker\n", 1927)
	expected := "begin\n" + block + "AA中" + block + "BBBBBB🕒\n" + strings.Repeat("cron-test-marker\n", 1000) + "end=***\n"
	raw, err := os.ReadFile(filepath.Join(paths.Default.CronLogsDir, job.ID, runs.Runs[0].ID+".log"))
	if err != nil || string(raw) != expected || runs.Runs[0].LogBytes != int64(len(raw)) {
		t.Fatal("原始日志与执行记录不符", err)
	}
	if last.Next != first.Total || last.Status != "succeeded" || lines != expected || int64(len(lines)) != first.Total {
		t.Fatal("日志续读或脱敏不符")
	}
	t.Logf("scheduled → succeeded，共 1 次，日志偏移 0 → %d → %d，脱敏通过，下次 %s", first.Next, last.Next, *report.Jobs[0].NextRunAt)
}
