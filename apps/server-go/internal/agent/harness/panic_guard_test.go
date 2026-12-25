package harness

import (
	"net/http"
	"net/http/httptest"
	"testing"
)

func TestPanicGuardRePanicsErrAbortHandler(t *testing.T) {
	defer func() {
		rec := recover()
		if rec != http.ErrAbortHandler {
			t.Fatalf("panicGuard 应原样 re-panic http.ErrAbortHandler，实际 %v", rec)
		}
	}()
	h := panicGuard(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		panic(http.ErrAbortHandler)
	}))
	h.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest(http.MethodGet, "/runs", nil))
}
