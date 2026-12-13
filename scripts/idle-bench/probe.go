// 仅通过基准脚本的 Go overlay 编入测试版，发布程序不包含探针。
package sqlite

import (
	"fmt"
	"os"
	"runtime/metrics"
	"sync/atomic"
	"time"
)

var idleQueries [3]atomic.Uint64

func countIdleQuery(op string) {
	switch op {
	case "ContinuousWaiters":
		idleQueries[0].Add(1)
	case "MonitoredOperations":
		idleQueries[1].Add(1)
	case "PendingReconciliations":
		idleQueries[2].Add(1)
	}
}

func init() {
	if os.Getenv("ELYSIAN_IDLE_BENCH") != "1" {
		return
	}
	go func() {
		s := []metrics.Sample{
			{Name: "/gc/heap/allocs:bytes"},
			{Name: "/gc/heap/live:bytes"},
			{Name: "/gc/cycles/total:gc-cycles"},
		}
		ticker := time.NewTicker(5 * time.Second)
		defer ticker.Stop()
		for range ticker.C {
			metrics.Read(s)
			fmt.Fprintf(os.Stderr, "IDLE %d %d %d %d %d %d\n",
				s[0].Value.Uint64(), s[1].Value.Uint64(), s[2].Value.Uint64(),
				idleQueries[0].Load(), idleQueries[1].Load(), idleQueries[2].Load())
		}
	}()
}
