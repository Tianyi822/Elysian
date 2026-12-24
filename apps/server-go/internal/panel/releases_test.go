package panel

import (
	"context"
	"encoding/json"
	"errors"
	"net/http/httptest"
	"os"
	"strings"
	"testing"
	"time"
)

type releasesTestSource struct {
	releases []ReleaseLog
	err      error
	calls    int
	gotLimit int
}

func (s *releasesTestSource) Check(context.Context, UpdateChannel) (Update, error) {
	return Update{}, errors.New("not used")
}
func (s *releasesTestSource) Releases(_ context.Context, limit int) ([]ReleaseLog, error) {
	s.calls++
	s.gotLimit = limit
	if s.err != nil {
		return nil, s.err
	}
	return append([]ReleaseLog(nil), s.releases...), nil
}
func (s *releasesTestSource) Download(context.Context, string, string) error { return nil }

func releaseFixture(tag, notes string, day int) ReleaseLog {
	value := time.Date(2026, 10, day, 8, 0, 0, 0, time.UTC)
	return ReleaseLog{Tag: tag, Notes: notes, Time: &value}
}

func TestReleasesCacheRefreshesPackageLinksAndKeepsOlderTags(t *testing.T) {
	store := Store{Root: t.TempDir()}
	source := &releasesTestSource{releases: []ReleaseLog{
		releaseFixture("v1.2.0", "原说明", 4),
		releaseFixture("v1.1.0", "旧说明", 3),
	}}
	manager := Manager{Store: store, Source: source}
	first, err := manager.ReleasesFrom(context.Background(), SourceGitHub, 30)
	if err != nil || len(first) != 2 || source.calls != 1 || source.gotLimit != releaseCacheLimit {
		t.Fatalf("首次发行版读取错误：%+v %v calls=%d limit=%d", first, err, source.calls, source.gotLimit)
	}
	if _, err := os.Stat(store.releaseCachePath(SourceGitHub)); err != nil {
		t.Fatalf("未写入发行版缓存：%v", err)
	}

	updated := "原说明\n\n[amd64 安装包](https://github.com/Tianyi822/Elysian/releases/download/v1.2.0/elysian-linux-amd64.tar.gz)"
	source.releases = []ReleaseLog{
		releaseFixture("v1.3.0", "新说明", 5),
		releaseFixture("v1.2.0", updated, 4),
	}
	second, err := manager.ReleasesFrom(context.Background(), SourceGitHub, 30)
	if err != nil || len(second) != 3 {
		t.Fatalf("合并发行版缓存错误：%+v %v", second, err)
	}
	if second[0].Tag != "v1.3.0" || second[0].Notes != "新说明" || second[1].Tag != "v1.2.0" || second[1].Notes != updated || second[2].Tag != "v1.1.0" {
		t.Fatalf("补包说明、历史缓存或新版本不符：%+v", second)
	}
	source.err = errors.New("GitHub 不可达")
	offline, err := manager.ReleasesFrom(context.Background(), SourceGitHub, 30)
	if err != nil || !sameReleases(offline, second) {
		t.Fatalf("离线缓存未保留补包说明：%+v %v", offline, err)
	}
}

func TestReleasesCacheIsBoundedToThirtyNewestEntries(t *testing.T) {
	store := Store{Root: t.TempDir()}
	rows := make([]ReleaseLog, 0, 120)
	base := time.Date(2026, 10, 1, 8, 0, 0, 0, time.UTC)
	for i := 0; i < 120; i++ {
		value := base.Add(time.Duration(i) * time.Hour)
		rows = append(rows, ReleaseLog{Tag: "v0.0." + string(rune('a'+i)), Notes: "说明", Time: &value})
	}
	source := &releasesTestSource{releases: rows}
	manager := Manager{Store: store, Source: source}
	got, err := manager.ReleasesFrom(context.Background(), SourceGitHub, 100)
	if err != nil || len(got) != releaseCacheLimit {
		t.Fatalf("缓存上限未生效：len=%d %v", len(got), err)
	}
	if got[0].Tag != rows[119].Tag || got[99].Tag != rows[20].Tag {
		t.Fatalf("未保留最新 100 条：first=%s last=%s", got[0].Tag, got[34].Tag)
	}
	cached := store.readReleaseCache(SourceGitHub)
	if len(cached) != releaseCacheLimit {
		t.Fatalf("缓存文件超过上限：%d", len(cached))
	}
}

func TestReleasesCacheHandlesCorruptionAndUpstreamFailure(t *testing.T) {
	store := Store{Root: t.TempDir()}
	source := &releasesTestSource{err: errors.New("GitHub 不可达")}
	manager := Manager{Store: store, Source: source}
	if _, err := manager.ReleasesFrom(context.Background(), SourceGitHub, 30); err == nil || !strings.Contains(err.Error(), "GitHub 不可达") {
		t.Fatalf("空缓存应返回上游错误：%v", err)
	}
	if err := os.MkdirAll(strings.TrimSuffix(store.releaseCachePath(SourceGitHub), "/panel-update-releases-github.json"), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(store.releaseCachePath(SourceGitHub), []byte("{坏缓存"), 0600); err != nil {
		t.Fatal(err)
	}
	source.err = nil
	source.releases = []ReleaseLog{releaseFixture("v1.0.0", "说明", 1)}
	if got, err := manager.ReleasesFrom(context.Background(), SourceGitHub, 30); err != nil || len(got) != 1 {
		t.Fatalf("损坏缓存未重新拉取：%+v %v", got, err)
	}
	source.err = errors.New("临时故障")
	if got, err := manager.ReleasesFrom(context.Background(), SourceGitHub, 30); err != nil || len(got) != 1 || got[0].Tag != "v1.0.0" {
		t.Fatalf("上游失败时未回退缓存：%+v %v", got, err)
	}
}

func TestReleasesRouteReturnsFormalReleaseListAndRejectsInvalidSource(t *testing.T) {
	worker, _, host := setupWorker(t, "update")
	source := &releasesTestSource{releases: []ReleaseLog{releaseFixture("v1.2.0", "- 更新说明", 4)}}
	manager := Manager{Store: worker.Store, Host: host, Source: source, Enabled: true}

	bad := httptest.NewRecorder()
	manager.Router().ServeHTTP(bad, httptest.NewRequest("GET", "/releases?source=invalid", nil))
	if bad.Code != 400 {
		t.Fatalf("非法来源应拒绝：%d %s", bad.Code, bad.Body.String())
	}

	response := httptest.NewRecorder()
	manager.Router().ServeHTTP(response, httptest.NewRequest("GET", "/releases?source=github", nil))
	if response.Code != 200 {
		t.Fatalf("读取发行版失败：%d %s", response.Code, response.Body.String())
	}
	var rows []ReleaseLog
	if err := json.NewDecoder(response.Body).Decode(&rows); err != nil || len(rows) != 1 || rows[0].Tag != "v1.2.0" || rows[0].Notes != "- 更新说明" || rows[0].Time == nil || rows[0].Time.Day() != 4 {
		t.Fatalf("发行版响应错误：%+v %v", rows, err)
	}
}
