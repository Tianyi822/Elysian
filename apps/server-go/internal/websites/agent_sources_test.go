package websites

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"
	"testing"
)

func TestAgentFacadeSourcesListNewestFirstWithoutLocation(t *testing.T) {
	facade, m := projectionFacade(t)
	ready, err := m.newSource("archive", "artifact", "fixture.zip")
	if err != nil {
		t.Fatal(err)
	}
	ready.State, ready.CreatedAt = "ready", "2026-12-23T01:00:00Z"
	failed, err := m.newSource("git", "source", "repo")
	if err != nil {
		t.Fatal(err)
	}
	failed.State, failed.CreatedAt = "failed", "2026-12-23T02:00:00Z"
	failed.GitURL, failed.Ref, failed.FetchContainer, failed.Error = "https://deploy:ghp_secret@github.com/tianyi/demo.git", "main", testContainerID, "git fetch: raw upstream detail"
	m.mu.Lock()
	if err := m.saveSource(ready); err != nil {
		t.Fatal(err)
	}
	if err := m.saveSource(failed); err != nil {
		t.Fatal(err)
	}
	m.mu.Unlock()

	value, err := facade.Call(context.Background(), "sources", json.RawMessage(`{}`))
	if err != nil {
		t.Fatal(err)
	}
	rows, ok := value.([]agentSource)
	if !ok || len(rows) != 2 {
		t.Fatalf("来源列表不符：%v", value)
	}
	newest, oldest := rows[0], rows[1]
	if newest.ID != failed.ID || oldest.ID != ready.ID {
		t.Fatalf("最近的来源应排在前面：%+v", rows)
	}
	if oldest.State != "ready" || oldest.Error != "" || oldest.Type != "archive" || oldest.Mode != "artifact" || oldest.ExpiresAt == "" {
		t.Fatalf("就绪来源的投影不符：%+v", oldest)
	}
	if newest.Error != "来源准备未成功，请在网站页查看详情" {
		t.Fatalf("失败原因按既有口径脱敏：%+v", newest)
	}
	raw, _ := json.Marshal(value)
	for _, withheld := range []string{"ghp_secret", "github.com", `"ref"`, testContainerID, "raw upstream detail"} {
		if strings.Contains(string(raw), withheld) {
			t.Fatalf("来源列表不得带出 %s：%s", withheld, raw)
		}
	}
	for i := 0; i < 120; i++ {
		if _, err := m.newSource("archive", "source", fmt.Sprintf("source-%d.zip", i)); err != nil {
			t.Fatal(err)
		}
	}
	value, err = facade.Call(context.Background(), "sources", json.RawMessage(`{}`))
	if err != nil {
		t.Fatal(err)
	}
	if rows := value.([]agentSource); len(rows) != 100 {
		t.Fatalf("来源列表应截断为 100 条：%d", len(rows))
	}
}

func TestAgentSourcesExcludeExpiredBeforeCleanup(t *testing.T) {
	_, m := projectionFacade(t)
	src, err := m.newSource("archive", "artifact", "expired.zip")
	if err != nil {
		t.Fatal(err)
	}
	m.mu.Lock()
	src.ExpiresAt = "2000-01-01T00:00:00Z"
	m.mu.Unlock()
	if got := m.agentSources(); len(got) != 0 {
		t.Fatalf("清理前仍列出了过期来源：%+v", got)
	}
}
