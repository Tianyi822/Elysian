// 只由诊断构建 overlay 到 modernc.org/sqlite。命令通过测试进程的标准输入发出。
package sqlite

import (
	"bufio"
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"os"
	"runtime"
	"sync"
	"unsafe"

	"modernc.org/libc"
	lib "modernc.org/sqlite/lib"
)

var trackedDBs sync.Map

func TrackPanelDB(name string, db *sql.DB) {
	trackedDBs.Store(name, db)
}

type connectionUsage struct {
	Cache, Schema, Statement, PeakCache int32
}

type panelUsage struct {
	Stage                                                        string
	DBs                                                          map[string]connectionUsage
	Used, Highwater                                              int64
	HeapAlloc, HeapInuse, HeapSys, HeapReleased, Sys, TotalAlloc uint64
	NumGC                                                        uint32
}

func (report *panelUsage) read(name string, connection *sql.Conn) error {
	return connection.Raw(func(raw any) error {
		c := raw.(*conn)
		buf := c.tls.Alloc(8)
		defer c.tls.Free(8)
		var usage connectionUsage
		for op, value := range map[int32]*int32{
			lib.SQLITE_DBSTATUS_CACHE_USED:  &usage.Cache,
			lib.SQLITE_DBSTATUS_SCHEMA_USED: &usage.Schema,
			lib.SQLITE_DBSTATUS_STMT_USED:   &usage.Statement,
		} {
			if rc := lib.Xsqlite3_db_status(c.tls, c.db, op, buf, buf+4, 0); rc != lib.SQLITE_OK {
				return fmt.Errorf("%s db_status(%d): %d", name, op, rc)
			}
			*value = *(*int32)(unsafe.Pointer(buf))
		}
		previous := report.DBs[name]
		usage.PeakCache = max(previous.PeakCache, usage.Cache)
		usage.Statement = max(previous.Statement, usage.Statement)
		report.DBs[name] = usage
		report.Used = lib.Xsqlite3_memory_used(c.tls)
		report.Highwater = lib.Xsqlite3_memory_highwater(c.tls, 0)
		return nil
	})
}

// 只读固定查询。借用数据库本来的单连接，不创建额外的 SQLite 数据库连接。
var panelQueries = map[string][2]string{
	"harness":  {"SELECT document FROM tasks ORDER BY rowid DESC LIMIT 50", "SELECT document FROM tasks ORDER BY rowid"},
	"metrics":  {"SELECT * FROM samples_1m ORDER BY ts DESC LIMIT 30", "SELECT * FROM samples_1m ORDER BY ts DESC LIMIT 10080"},
	"logs":     {"SELECT * FROM runtime_logs WHERE level='info' ORDER BY id DESC LIMIT 100", "SELECT * FROM runtime_logs WHERE message LIKE '%bench%'"},
	"firewall": {"SELECT updated_at FROM rule_touches WHERE canonical_id='bench-1'", "SELECT * FROM rule_touches"},
}

func (report *panelUsage) inspect(name string, db *sql.DB) error {
	ctx := context.Background()
	conn, err := db.Conn(ctx)
	if err != nil {
		return err
	}
	defer conn.Close()
	queries := panelQueries[name]
	n, query := 1, queries[0]
	switch report.Stage {
	case "history":
		query = queries[1]
	case "repeat":
		n = 50
	case "typical":
	default:
		return report.read(name, conn)
	}
	for i := 0; i < n; i++ {
		rows, err := conn.QueryContext(ctx, query)
		if err != nil {
			return err
		}
		if i == n-1 {
			// 语句仍存活，读到它占用的内存。遍历后再单独记录连接保留量。
			if err := report.read(name, conn); err != nil {
				rows.Close()
				return err
			}
		}
		count := 0
		for rows.Next() {
			count++
			if count%256 == 0 {
				if err := report.read(name, conn); err != nil {
					rows.Close()
					return err
				}
			}
		}
		if err := rows.Err(); err != nil {
			return err
		}
		// 下一库的扫描可以回收本库缓存，在交还连接前取样。
		if err := report.read(name, conn); err != nil {
			return err
		}
	}
	return nil
}

func init() {
	if os.Getenv("ELYSIAN_SQLITE_PROBE") != "1" {
		return
	}
	// 固定驱动以 SQLITE_DEFAULT_MEMSTATUS=0 编译。仅在诊断进程首次打开数据库前打开计数。
	tls := libc.NewTLS()
	defer tls.Close()
	arg := tls.Alloc(8)
	defer tls.Free(8)
	if rc := lib.Xsqlite3_config(tls, lib.SQLITE_CONFIG_MEMSTATUS, libc.VaList(arg, int32(1))); rc != lib.SQLITE_OK {
		panic(fmt.Errorf("SQLITE_CONFIG_MEMSTATUS: %d", rc))
	}
	go func() {
		scanner := bufio.NewScanner(os.Stdin)
		for scanner.Scan() {
			report := panelUsage{Stage: scanner.Text(), DBs: make(map[string]connectionUsage)}
			for _, name := range []string{"harness", "metrics", "logs", "firewall"} {
				db, ok := trackedDBs.Load(name)
				if !ok {
					panic("missing database: " + name)
				}
				if err := report.inspect(name, db.(*sql.DB)); err != nil {
					panic(err)
				}
			}
			var m runtime.MemStats
			runtime.ReadMemStats(&m)
			report.HeapAlloc, report.HeapInuse, report.HeapSys, report.HeapReleased = m.HeapAlloc, m.HeapInuse, m.HeapSys, m.HeapReleased
			report.Sys, report.TotalAlloc, report.NumGC = m.Sys, m.TotalAlloc, m.NumGC
			line, err := json.Marshal(report)
			if err != nil {
				panic(err)
			}
			fmt.Printf("SQLITE_PROBE %s\n", line)
		}
	}()
}
