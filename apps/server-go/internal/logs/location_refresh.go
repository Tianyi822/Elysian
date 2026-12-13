package logs

import (
	"context"
	"encoding/json"
	"net/netip"
	"time"
)

type locationBatch struct {
	ctx     context.Context
	cancel  context.CancelFunc
	started time.Time
	waiters int
	done    chan struct{}
	report  LoginLocationReport
	err     error
}

// RefreshLoginLocations 同时点击只发起一批查询。最后一个请求离开时取消剩余工作。
func (s *Service) RefreshLoginLocations(ctx context.Context) (LoginLocationReport, error) {
	l := &s.locations
	if l.store == nil {
		return LoginLocationReport{}, errLogStoreUnavailable
	}
	l.mu.Lock()
	if l.batch == nil || l.batch.ctx.Err() != nil {
		batchCtx, cancel := context.WithCancel(l.ctx)
		l.batch = &locationBatch{ctx: batchCtx, cancel: cancel, started: time.Now(), done: make(chan struct{})}
		l.notify()
	}
	batch := l.batch
	batch.waiters++
	l.mu.Unlock()

	select {
	case <-batch.done:
		return batch.report, batch.err
	case <-l.ctx.Done():
		return LoginLocationReport{}, l.ctx.Err()
	case <-ctx.Done():
		l.mu.Lock()
		batch.waiters--
		if batch.waiters == 0 {
			batch.cancel()
		}
		l.mu.Unlock()
		return LoginLocationReport{}, ctx.Err()
	}
}

// 只从本机日志取地址，包含已定位的记录。映射 IPv4、不同写法的 IPv6 共用查询结果。
func (l *loginLocations) refresh(batch *locationBatch) (LoginLocationReport, error) {
	ctx := batch.ctx
	var report LoginLocationReport
	rawIPs, err := l.store.loginIPs(ctx)
	if err != nil {
		return report, err
	}
	aliases := make(map[netip.Addr][]string)
	var ips []netip.Addr
	for _, raw := range rawIPs {
		ip, ok := publicLoginIP(raw)
		if !ok {
			continue
		}
		if _, seen := aliases[ip]; !seen {
			ips = append(ips, ip)
		}
		aliases[ip] = append(aliases[ip], raw)
	}
	report.TotalIPs = len(ips)
	updates := make(map[string]string)
	for _, ip := range ips {
		// 主动刷新也更新已知归属地，只复用点击时尚在进行的自动查询。
		item := l.cache[ip]
		if item.queried.Before(batch.started) {
			if time.Until(l.nextRequest) > time.Second {
				report.RateLimited = true
				break
			}
			if !l.waitForQuota(ctx, nil) {
				return report, ctx.Err()
			}
			item = l.query(ctx, ip)
			if ctx.Err() != nil {
				return report, ctx.Err()
			}
			if item.expires.IsZero() {
				report.RateLimited = true
				break
			}
			l.cache[ip] = item
		}
		if item.location != "" {
			report.ResolvedIPs++
			for _, raw := range aliases[ip] {
				updates[raw] = item.location
			}
		}
	}
	if len(updates) > 0 {
		report.UpdatedRows, err = l.store.applyLoginLocations(ctx, updates)
	}
	return report, err
}

func (s *sqliteStore) loginIPs(ctx context.Context) ([]string, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	rows, err := s.db.QueryContext(ctx, "SELECT ip FROM login_logs GROUP BY ip ORDER BY MAX(id) DESC")
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var ips []string
	for rows.Next() {
		var raw string
		if err := rows.Scan(&raw); err != nil {
			return nil, err
		}
		ips = append(ips, raw)
	}
	return ips, rows.Err()
}

// 一条 UPDATE 原子提交全部成功结果。按 JSON 字符串的 UTF-8 字节差更新日志大小。
func (s *sqliteStore) applyLoginLocations(ctx context.Context, updates map[string]string) (int64, error) {
	payload, err := json.Marshal(updates)
	if err != nil {
		return 0, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	result, err := s.db.ExecContext(ctx, `
		WITH locations(ip, place) AS MATERIALIZED (SELECT key, value FROM json_each(?))
		UPDATE login_logs
		SET location = place, bytes = bytes + length(CAST(json_quote(place) AS BLOB))
			- length(CAST(json_quote(location) AS BLOB))
		FROM locations
		WHERE login_logs.ip = locations.ip AND login_logs.location <> place`, string(payload))
	if err != nil {
		return 0, err
	}
	return result.RowsAffected()
}
