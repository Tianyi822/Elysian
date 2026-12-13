package logs

import (
	"context"
	"fmt"
	"maps"
	"math"
	"net/netip"
	"os"
	"sync"
	"time"
)

// SQLite 中尚未补全的登录记录就是待处理队列。通知只负责唤醒，不随登录次数积压。
type loginLocations struct {
	store  *sqliteStore
	lookup func(context.Context, netip.Addr) (string, time.Duration)
	wake   chan struct{}

	mu     sync.Mutex
	cancel context.CancelFunc
	done   chan struct{}

	// 串行查询协程独占。开关切换也保留缓存和限流窗口。
	cache       map[netip.Addr]locationResult
	nextRequest time.Time
}

type locationResult struct {
	location string
	expires  time.Time
}

func (l *loginLocations) init(store *sqliteStore, lookup func(context.Context, netip.Addr) (string, time.Duration)) {
	l.store = store
	l.lookup = lookup
	l.wake = make(chan struct{}, 1)
	l.cache = make(map[netip.Addr]locationResult)
	var enabled bool
	err := store.db.QueryRow("SELECT EXISTS(SELECT 1 FROM login_location_settings WHERE enabled = 1)").Scan(&enabled)
	if err != nil {
		fmt.Fprintf(os.Stderr, "Elysian 读取在线归属地设置失败：%v\n", err)
		return
	}
	if enabled {
		l.startLocked()
	}
}

func (l *loginLocations) enabled() bool {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.cancel != nil
}

func (s *Service) SetOnlineLocation(enabled bool) error {
	l := &s.locations
	l.mu.Lock()
	defer l.mu.Unlock()
	if l.store == nil {
		return errLogStoreUnavailable
	}
	if err := l.store.setOnlineLocation(enabled); err != nil {
		return err
	}
	if enabled && l.cancel == nil {
		l.startLocked()
	} else if !enabled {
		l.stopLocked()
	}
	return nil
}

func (l *loginLocations) startLocked() {
	ctx, cancel := context.WithCancel(context.Background())
	l.cancel = cancel
	l.done = make(chan struct{})
	go func() {
		defer close(l.done)
		l.run(ctx)
	}()
}

func (l *loginLocations) stopLocked() {
	if l.cancel != nil {
		l.cancel()
		<-l.done
		l.cancel = nil
	}
}

func (l *loginLocations) stop() {
	l.mu.Lock()
	defer l.mu.Unlock()
	l.stopLocked()
}

func (l *loginLocations) notify() {
	select {
	case l.wake <- struct{}{}:
	default:
	}
}

const locationRetryInterval = 15 * time.Minute

// 从新到旧分批处理。等待外部请求配额时收到新登录，优先从最新记录开始。
func (l *loginLocations) run(ctx context.Context) {
	var nextSweep time.Time
	before := int64(math.MaxInt64)
scan:
	for ctx.Err() == nil {
		// 即使一直有待处理的历史记录，也要定期淘汰过期 IP。
		if now := time.Now(); !now.Before(nextSweep) {
			maps.DeleteFunc(l.cache, func(_ netip.Addr, item locationResult) bool {
				return !now.Before(item.expires)
			})
			nextSweep = now.Add(locationRetryInterval)
		}
		ips, cursor, err := l.store.pendingLoginIPs(before)
		if err != nil {
			fmt.Fprintf(os.Stderr, "Elysian 读取待补全登录日志失败：%v\n", err)
		}
		if len(ips) == 0 {
			select {
			case <-ctx.Done():
				return
			case <-l.wake:
			case <-time.After(time.Until(nextSweep)):
			}
			before = math.MaxInt64
			continue
		}
		before = cursor
		for _, raw := range ips {
			ip, public := publicLoginIP(raw)
			if !public {
				continue
			}
			item := l.cache[ip]
			if !time.Now().Before(item.expires) {
				if delay := time.Until(l.nextRequest); delay > 0 {
					select {
					case <-ctx.Done():
						return
					case <-l.wake:
						before = math.MaxInt64
						continue scan
					case <-time.After(delay):
					}
				}
				item = l.query(ctx, ip)
				if ctx.Err() != nil {
					return
				}
				if item.expires.IsZero() {
					// 接口整体限流，暂停到重试窗口，当前 IP 仍留在队列中。
					before = math.MaxInt64
					continue scan
				}
				l.cache[ip] = item
			}
			if item.location != "" {
				if err := l.store.fillLoginLocation(ctx, raw, item.location); err != nil && ctx.Err() == nil {
					fmt.Fprintf(os.Stderr, "Elysian 保存登录归属地失败：%v\n", err)
				}
			}
		}
	}
}

func (l *loginLocations) query(ctx context.Context, ip netip.Addr) locationResult {
	l.nextRequest = time.Now().Add(time.Second)
	location, pause := l.lookup(ctx, ip)
	if pause > 0 {
		l.nextRequest = time.Now().Add(max(time.Second, pause))
		return locationResult{}
	}
	ttl := dayDuration
	if location == "" {
		ttl = locationRetryInterval
	}
	return locationResult{location, time.Now().Add(ttl)}
}

func (s *sqliteStore) setOnlineLocation(enabled bool) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := s.db.Exec("INSERT OR REPLACE INTO login_location_settings (id, enabled) VALUES (1, ?)", enabled)
	return err
}

func (s *sqliteStore) pendingLoginIPs(before int64) ([]string, int64, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.Query("SELECT id, ip FROM login_logs WHERE location = '未知' AND id < ? ORDER BY id DESC LIMIT 128", before)
	if err != nil {
		return nil, 0, err
	}
	defer rows.Close()
	var ips []string
	seen := make(map[string]bool)
	for rows.Next() {
		var raw string
		if err := rows.Scan(&before, &raw); err != nil {
			return nil, 0, err
		}
		if !seen[raw] {
			ips = append(ips, raw)
			seen[raw] = true
		}
	}
	return ips, before, rows.Err()
}

func (s *sqliteStore) fillLoginLocation(ctx context.Context, ip, location string) error {
	// 只替换一个 JSON 字段，按序列化后的差值更新整行记账（含引号、转义等）。
	delta := recordBytes(location) - recordBytes(unknownAddress)
	s.mu.Lock()
	defer s.mu.Unlock()
	_, err := s.db.ExecContext(ctx, "UPDATE login_logs SET location = ?, bytes = bytes + ? WHERE ip = ? AND location = '未知'", location, delta, ip)
	return err
}
