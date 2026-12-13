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

	mu         sync.Mutex
	ctx        context.Context
	cancel     context.CancelFunc
	done       chan struct{}
	auto       context.Context
	cancelAuto context.CancelFunc
	batch      *locationBatch

	// 串行查询协程独占。开关切换也保留缓存和限流窗口。
	cache       map[netip.Addr]locationResult
	nextRequest time.Time
}

type locationResult struct {
	location string
	queried  time.Time
	expires  time.Time
}

func (l *loginLocations) init(store *sqliteStore, lookup func(context.Context, netip.Addr) (string, time.Duration)) {
	l.store = store
	l.lookup = lookup
	l.wake = make(chan struct{}, 1)
	l.cache = make(map[netip.Addr]locationResult)
	l.ctx, l.cancel = context.WithCancel(context.Background())
	l.done = make(chan struct{})
	var enabled bool
	err := store.db.QueryRow("SELECT EXISTS(SELECT 1 FROM login_location_settings WHERE enabled = 1)").Scan(&enabled)
	if err != nil {
		fmt.Fprintf(os.Stderr, "Elysian 读取在线归属地设置失败：%v\n", err)
	}
	if enabled {
		l.auto, l.cancelAuto = context.WithCancel(l.ctx)
	}
	go l.run()
}

func (l *loginLocations) enabled() bool {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.auto != nil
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
	if enabled && l.auto == nil {
		l.auto, l.cancelAuto = context.WithCancel(l.ctx)
		l.notify()
	} else if !enabled && l.auto != nil {
		l.cancelAuto()
		l.auto = nil
	}
	return nil
}

func (l *loginLocations) stop() {
	if l.cancel != nil {
		l.cancel()
		<-l.done
	}
}

func (l *loginLocations) notify() {
	select {
	case l.wake <- struct{}{}:
	default:
	}
}

const locationRetryInterval = 15 * time.Minute

// 自动补全和手动整批更新共用一个查询协程，串行访问缓存和第三方接口。
func (l *loginLocations) run() {
	defer close(l.done)
	var nextSweep time.Time
	before := int64(math.MaxInt64)
	for l.ctx.Err() == nil {
		l.mu.Lock()
		auto, batch := l.auto, l.batch
		l.mu.Unlock()
		if now := time.Now(); !now.Before(nextSweep) {
			maps.DeleteFunc(l.cache, func(_ netip.Addr, item locationResult) bool {
				return !now.Before(item.expires)
			})
			nextSweep = now.Add(locationRetryInterval)
		}
		switch {
		case batch != nil:
			batch.report, batch.err = l.refresh(batch)
			l.mu.Lock()
			batch.cancel()
			close(batch.done)
			if l.batch == batch {
				l.batch = nil
			}
			l.mu.Unlock()
			before = math.MaxInt64
		case auto != nil:
			before = l.fillPending(auto, before, nextSweep)
		default:
			select {
			case <-l.ctx.Done():
			case <-l.wake:
			}
			before = math.MaxInt64
		}
	}
}

// 每一批之间重新检查手动任务。限速等待期间也可以由手动任务或新登录唤醒。
func (l *loginLocations) fillPending(ctx context.Context, before int64, nextSweep time.Time) int64 {
	ips, cursor, err := l.store.pendingLoginIPs(before)
	if err != nil {
		fmt.Fprintf(os.Stderr, "Elysian 读取待补全登录日志失败：%v\n", err)
	}
	if len(ips) == 0 {
		select {
		case <-ctx.Done():
		case <-l.wake:
		case <-time.After(time.Until(nextSweep)):
		}
		return math.MaxInt64
	}
	for _, raw := range ips {
		select {
		case <-ctx.Done():
			return math.MaxInt64
		case <-l.wake:
			return math.MaxInt64
		default:
		}
		ip, public := publicLoginIP(raw)
		if !public {
			continue
		}
		item := l.cache[ip]
		if !time.Now().Before(item.expires) {
			if !l.waitForQuota(ctx, l.wake) {
				return math.MaxInt64
			}
			item = l.query(ctx, ip)
			if ctx.Err() != nil || item.expires.IsZero() {
				return math.MaxInt64
			}
			l.cache[ip] = item
			// 查询途中有人请求整批更新时，将结果一并提交。
			select {
			case <-l.wake:
				return math.MaxInt64
			default:
			}
		}
		if item.location != "" {
			if err := l.store.fillLoginLocation(ctx, raw, item.location); err != nil && ctx.Err() == nil {
				fmt.Fprintf(os.Stderr, "Elysian 保存登录归属地失败：%v\n", err)
			}
		}
	}
	return cursor
}

func (l *loginLocations) waitForQuota(ctx context.Context, wake <-chan struct{}) bool {
	if delay := time.Until(l.nextRequest); delay > 0 {
		select {
		case <-ctx.Done():
			return false
		case <-wake:
			return false
		case <-time.After(delay):
		}
	}
	return ctx.Err() == nil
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
	now := time.Now()
	return locationResult{location: location, queried: now, expires: now.Add(ttl)}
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
