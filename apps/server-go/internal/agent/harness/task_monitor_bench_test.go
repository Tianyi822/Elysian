package harness

import (
	"context"
	"fmt"
	"path/filepath"
	"testing"
	"time"

	"elysian/server/internal/agent/harness/sessionstore"
	"elysian/server/internal/agent/harness/sessionstore/sqlite"
)

func BenchmarkTaskMonitorIdle(b *testing.B) {
	s, err := sqlite.Open(sqlite.Options{Path: filepath.Join(b.TempDir(), "session.db")})
	if err != nil {
		b.Fatal(err)
	}
	defer s.Close(context.Background())
	m := Manager{store: s, ctx: context.Background(), deps: Deps{Now: time.Now}}
	b.ReportAllocs()
	for b.Loop() {
		m.promoteContinuousWaiters()
		m.monitorTasks()
	}
}

type benchmarkOperations struct {
	sessionstore.SessionStore
	operations []Operation
}

func (s benchmarkOperations) MonitoredOperations(context.Context) ([]Operation, error) {
	return s.operations, nil
}

func BenchmarkTaskProgress(b *testing.B) {
	for _, n := range []int{0, 4, 128} {
		b.Run(fmt.Sprint(n), func(b *testing.B) {
			ops := make([]Operation, n)
			progress := make(map[string]taskProgressObservation, n)
			for i := range ops {
				ops[i].ID = fmt.Sprint(i)
				progress[ops[i].ID] = taskProgressObservation{}
			}
			m := Manager{store: benchmarkOperations{operations: ops}, ctx: context.Background(), taskProgress: progress}
			b.ReportAllocs()
			for b.Loop() {
				m.monitorTasks()
			}
		})
	}
}
