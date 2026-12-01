// Copied into a temporary checkout of the frozen Go baseline by verify-go.sh.
package logs

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"testing"

	"elysian/server/internal/seam"

	"github.com/go-chi/chi/v5"
)

func TestRustLogCases(t *testing.T) {
	store := openTestStore(t, nil)
	seed, err := os.ReadFile("/fixtures/log-seed.sql")
	if err != nil {
		t.Fatal(err)
	}
	if _, err = store.db.Exec(string(seed)); err != nil {
		t.Fatal(err)
	}
	service := NewService(store, nil, nil)
	router := chi.NewRouter()
	router.Mount("/api/logs", NewRouter(Deps{Service: service}))
	data, err := os.ReadFile("/fixtures/logs.json")
	if err != nil {
		t.Fatal(err)
	}
	var cases []struct{ Name, Path string }
	if err := json.Unmarshal(data, &cases); err != nil {
		t.Fatal(err)
	}
	for _, tc := range cases {
		recorder := httptest.NewRecorder()
		router.ServeHTTP(recorder, httptest.NewRequest(http.MethodGet, tc.Path, nil))
		value, err := json.Marshal(struct {
			Status int             `json:"status"`
			Body   json.RawMessage `json:"body"`
		}{recorder.Code, recorder.Body.Bytes()})
		if err != nil {
			t.Fatal(err)
		}
		t.Logf("logs-receipt %s %s", tc.Name, value)
	}
}

func TestRustLogStorageInterop(t *testing.T) {
	phase := os.Getenv("ELYSIAN_LOG_INTEROP_PHASE")
	if phase == "" {
		t.Skip("requires the isolated compatibility runner")
	}
	store, err := openLogStore("/tmp/elysian-log-interop/data/logs.sqlite", nil)
	if err != nil {
		t.Fatal(err)
	}
	service := NewService(store, nil, nil)
	t.Cleanup(func() {
		if err := service.Close(); err != nil {
			t.Error(err)
		}
	})
	switch phase {
	case "write-go":
		service.Runtime("info", "interop", "written by Go")
		service.RecordOperation(seam.OperationRecord{Category: "auth", Action: "Go compatibility fixture", Result: "success"})
		service.RecordLogin(LoginRecord{IP: "192.0.2.20:4000", UserAgent: "go-fixture", Status: "success"})
	case "read-rust":
		runtime, err := service.RuntimeLog(logListQuery{Q: "written by Rust", HasQ: true})
		if err != nil || len(runtime.Entries) != 1 || runtime.Entries[0].Message != "written by Rust" || runtime.Entries[0].ID != "3" {
			t.Fatalf("Rust runtime record: %+v, %v", runtime, err)
		}
		operations, err := service.OperationLog(operationLogListQuery{Result: "failure", HasResult: true})
		if err != nil || len(operations.Entries) != 1 || operations.Entries[0].ID != "2" || operations.Entries[0].HTTPStatus == nil || *operations.Entries[0].HTTPStatus != 401 {
			t.Fatalf("Rust operation record: %+v, %v", operations, err)
		}
		login, err := service.LoginLog(loginLogListQuery{Status: "failure", HasStatus: true})
		if err != nil || len(login.Entries) != 1 || login.Entries[0].ID != "2" || login.Entries[0].IP != "192.0.2.21" || login.Entries[0].UserAgent != "rust-fixture" {
			t.Fatalf("Rust login record: %+v, %v", login, err)
		}
		if runtime.Storage.RuntimeRowCount != 4 || runtime.Storage.OperationRowCount != 2 {
			t.Fatalf("persisted Go and Rust row counts: %+v", runtime.Storage)
		}
	default:
		t.Fatalf("unknown log interop phase %q", phase)
	}
}
