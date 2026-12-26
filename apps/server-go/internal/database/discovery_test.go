package database

import (
	"context"
	"fmt"
	"sync/atomic"
	"testing"
	"time"

	"elysian/server/internal/contract"
)

func discoveryFixture(n int) (*serviceFixture, []contract.Container) {
	rows := make([]contract.Container, 0, n+1)
	for i := range n {
		rows = append(rows, contract.Container{ID: fmt.Sprintf("%064x", i+1), ImageRef: "mysql:8.4"})
	}
	rows = append(rows, contract.Container{ID: hexID("e"), ImageRef: "nginx:1.27"})
	return newServiceFixture("", rows, nil), rows
}

func BenchmarkDatabaseDiscovery(b *testing.B) {
	for _, n := range []int{1, 5, 20} {
		for _, web := range []bool{true, false} {
			b.Run(fmt.Sprintf("web=%t/%d", web, n), func(b *testing.B) {
				f, _ := discoveryFixture(n)
				var reads, stats atomic.Int64
				f.docker.inspectFn = func(ctx context.Context, id string) (map[string]any, error) {
					reads.Add(1)
					time.Sleep(2 * time.Millisecond)
					return containerBody(id, "mysql:8.4", true, nil, nil, nil, nil), nil
				}
				f.docker.memoryFn = func(ctx context.Context, id string) (*memoryView, error) {
					stats.Add(1)
					time.Sleep(2 * time.Millisecond)
					return nil, nil
				}
				for b.Loop() {
					if web {
						if _, err := f.service.List(b.Context()); err != nil {
							b.Fatal(err)
						}
					} else if _, err := f.service.instancesReport(b.Context(), engineMySQL, "8.4"); err != nil {
						b.Fatal(err)
					}
				}
				b.ReportMetric(float64(reads.Load())/float64(b.N), "inspect/op")
				b.ReportMetric(float64(stats.Load())/float64(b.N), "stats/op")
			})
		}
	}
}

func TestDiscoveryUsesOneSnapshotAndBoundsWork(t *testing.T) {
	f, rows := discoveryFixture(20)
	var lists, reads, stats, active, peak atomic.Int32
	f.service.deps.listContainers = func(context.Context) ([]contract.Container, error) {
		t.Fatal("不应读取完整 Docker 清单")
		return nil, nil
	}
	f.service.deps.listSummaries = func(context.Context) ([]contract.Container, error) { lists.Add(1); return rows, nil }
	start := make(chan struct{})
	f.docker.inspectFn = func(ctx context.Context, id string) (map[string]any, error) {
		reads.Add(1)
		a := active.Add(1)
		defer active.Add(-1)
		for p := peak.Load(); p < a; p = peak.Load() {
			if peak.CompareAndSwap(p, a) {
				break
			}
		}
		if a == 4 && reads.Load() == 4 {
			close(start)
		}
		select {
		case <-start:
		case <-time.After(2 * time.Second):
			return nil, fmt.Errorf("未达到预期并发数")
		}
		return containerBody(id, "mysql:8.4", id != rows[0].ID, nil, nil, nil, nil), nil
	}
	f.docker.memoryFn = func(ctx context.Context, id string) (*memoryView, error) { stats.Add(1); return nil, nil }
	web, err := f.service.List(t.Context())
	if err != nil || len(web) != 20 || peak.Load() != 4 || stats.Load() != 19 || reads.Load() != 20 {
		t.Fatal(err, len(web), peak.Load(), stats.Load(), reads.Load())
	}
	for i, row := range web {
		if row.ID != rows[i].ID {
			t.Fatal("实例乱序")
		}
	}
	report, err := f.service.instancesReport(t.Context(), engineMySQL, "8.4")
	if err != nil || len(report.Instances) != 20 || report.Plan == nil || lists.Load() != 2 || reads.Load() != 40 || stats.Load() != 19 {
		t.Fatal(err, lists.Load(), reads.Load(), stats.Load())
	}
}
