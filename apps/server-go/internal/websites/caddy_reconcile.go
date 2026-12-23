package websites

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"syscall"
	"time"

	"elysian/server/internal/shared"
)

func projectRows(rows []WebsiteRecord, id string, replacement *WebsiteRecord) []WebsiteRecord {
	out := make([]WebsiteRecord, 0, len(rows)+1)
	for _, r := range rows {
		if r.ID != id {
			out = append(out, r)
		}
	}
	if replacement != nil {
		out = append(out, *replacement)
	}
	return out
}

func (s *websiteService) renderSites(ctx context.Context, rows []WebsiteRecord) (json.RawMessage, error) {
	sites, err := s.sitesWithCertificates(ctx, rows)
	if err != nil {
		return nil, err
	}
	return BuildCaddyConfig(sites, s.deps.caddy.AdminListen())
}

// 宿主安装器只有在运行配置和原厂欢迎站点完全一致时才签收基线。
func trustedBaseline(current any, admin string) bool {
	if reflect.DeepEqual(current, map[string]any{"admin": map[string]any{"listen": admin}}) {
		return true
	}
	const dir = "/var/lib/elysian-installer/caddy"
	var config any
	for _, name := range []string{"baseline.complete", "default-config", "socket", "runtime.json"} {
		path := filepath.Join(dir, name)
		real, err := filepath.EvalSymlinks(path)
		if err != nil || real != path {
			return false
		}
		info, err := os.Stat(path)
		if err != nil || !info.Mode().IsRegular() || info.Mode().Perm()&0077 != 0 || info.Sys().(*syscall.Stat_t).Uid != 0 || info.Size() > caddyMaxBytes {
			return false
		}
		b, err := os.ReadFile(path)
		if err != nil {
			return false
		}
		if name == "socket" && "unix/"+string(b) != admin+"\n" {
			return false
		}
		if name == "runtime.json" {
			config = parseJSONValue(b)
		}
	}
	return config != nil && reflect.DeepEqual(current, config)
}

func (s *websiteService) replaceConfig(ctx context.Context, before any, next json.RawMessage) error {
	if ch, ok := s.deps.caddy.(caddyChannelAdapter); ok {
		client, ok := ch.admin.(*caddyClient)
		if !ok {
			return errors.New("Caddy 不支持条件写入")
		}
		raw, err := marshalJSONCompact(before)
		if err != nil {
			return err
		}
		if err = client.Replace(ctx, raw, next); err != nil {
			return err
		}
	} else if err := s.deps.caddy.Load(ctx, next); err != nil {
		return err
	}
	raw, err := s.deps.caddy.CurrentConfig(ctx)
	if err != nil {
		return err
	}
	if !reflect.DeepEqual(parseJSONValue(raw), parseJSONValue(next)) {
		return errors.New("Caddy 配置回读不一致")
	}
	return nil
}

// 仅允许从完整投影中删除已知站点或路由。额外字段、重排、改写处理器都不能自动接管。
func (s *websiteService) ownedSubset(ctx context.Context, current any, expected any, rows []WebsiteRecord) bool {
	servers := caddyServers(current)
	if servers == nil {
		return false
	}
	present := ManagedHosts(current)
	var subset []WebsiteRecord
	for _, row := range rows {
		_, ok := present[stringOrEmpty(row.Domain)]
		if row.Domain == nil {
			_, ok = servers["elysian_"+row.ID]
		}
		if ok {
			subset = append(subset, row)
		}
	}
	if len(subset) < len(rows) {
		if raw, e := s.renderSites(ctx, subset); e == nil && reflect.DeepEqual(current, parseJSONValue(raw)) {
			return true
		}
	}
	// 允许仅路由被清空，原站点日志和证书仍在。expected 是刚解码的独立副本。
	for key, value := range caddyServers(expected) {
		actual, exists := servers[key]
		if !exists && key != caddyServerName && key != caddyRedirectServer {
			delete(caddyServers(expected), key)
			continue
		}
		existing, ok := object(actual)["routes"].([]any)
		if !ok {
			return false
		}
		routes, _ := object(value)["routes"].([]any)
		i := 0
		for _, route := range routes {
			if i < len(existing) && reflect.DeepEqual(route, existing[i]) {
				i++
			}
		}
		if i != len(existing) {
			return false
		}
		object(value)["routes"] = existing
	}
	return reflect.DeepEqual(current, expected)
}

// ownedSubset 会裁剪投影中的路由。每次从原文独立解码，不能改动待下发的完整配置。
func (s *websiteService) matchesManagedRoutes(ctx context.Context, current any, raw json.RawMessage, rows []WebsiteRecord) bool {
	expected := parseJSONValue(raw)
	return reflect.DeepEqual(current, expected) || s.ownedSubset(ctx, current, expected, rows)
}

type routeChange uint8

const (
	updateRoutes routeChange = iota
	restoreRoutes
)

func (s *websiteService) changeRoutes(ctx context.Context, before, after []WebsiteRecord) (json.RawMessage, any, error) {
	return s.reconcileRoutes(ctx, before, after, updateRoutes)
}

func (s *websiteService) reconcileRoutes(ctx context.Context, before, after []WebsiteRecord, mode routeChange) (json.RawMessage, any, error) {
	raw, ce := s.deps.caddy.CurrentConfig(ctx)
	if ce != nil {
		return nil, nil, ce
	}
	current := parseJSONValue(raw)
	next, err := s.renderSites(ctx, after)
	if err != nil {
		return nil, nil, err
	}
	if len(next) > caddyMaxBytes {
		return nil, nil, errors.New("站点配置超出 Caddy 回读大小限制")
	}
	desired := parseJSONValue(next)
	if reflect.DeepEqual(current, desired) {
		s.foreignConfig.Store(false)
		return raw, desired, nil
	}
	old, err := s.renderSites(ctx, before)
	if err != nil {
		return nil, nil, err
	}
	empty, _ := BuildCaddyConfig(nil, s.deps.caddy.AdminListen())
	owned := s.matchesManagedRoutes(ctx, current, old, before) ||
		reflect.DeepEqual(current, parseJSONValue(empty)) || trustedBaseline(current, s.deps.caddy.AdminListen())
	// 候选写入失败或重启时，Caddy 可能仍是缺少部分路由的原配置。
	// 仅恢复时允许按恢复目标再次核对整份配置，不能逐条混用两个版本。
	if !owned && mode == restoreRoutes {
		owned = s.matchesManagedRoutes(ctx, current, next, after)
	}
	if !owned {
		s.foreignConfig.Store(true)
		return nil, nil, shared.Conflict("宿主 Caddy 存在面板外的配置，拒绝覆盖")
	}
	s.foreignConfig.Store(false)
	for _, row := range after {
		if legacyStatic(row) {
			return nil, nil, errLegacyStatic
		}
		if staticSite(row) && row.Enabled {
			if err = s.checkStaticPath(row); err != nil {
				return nil, nil, err
			}
			if err = ensureLogDir(row.ID); err != nil {
				return nil, nil, err
			}
			if err = prepareStaticTraversal(row); err != nil {
				return nil, nil, err
			}
		}
	}
	if err = s.replaceConfig(ctx, current, next); err != nil {
		return raw, desired, err
	}
	return raw, desired, nil
}

func (m *deploymentManager) hasPendingSwitch() bool {
	if m == nil {
		return false
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	for _, t := range m.tasks {
		if t.Pending != nil {
			return true
		}
	}
	return false
}

func (s *websiteService) startCaddyMonitor() {
	ctx, cancel := context.WithCancel(context.Background())
	s.monitorCancel = cancel
	s.monitorDone = make(chan struct{})
	go func() {
		defer close(s.monitorDone)
		timer := time.NewTimer(0)
		defer timer.Stop()
		delay := 30 * time.Second
		for {
			select {
			case <-ctx.Done():
				return
			case <-timer.C:
			}
			var err error
			s.queue.run(func() {
				if ctx.Err() != nil {
					return
				}
				rows, e := s.deps.registry.List(ctx)
				if e != nil || len(caddyManagedSites(rows)) == 0 {
					return
				}
				if s.deployments.hasPendingSwitch() {
					return
				}
				old, applied, e := s.changeRoutes(ctx, rows, rows)
				err = e
				if e == nil && !reflect.DeepEqual(parseJSONValue(old), applied) {
					for _, r := range rows {
						if staticSite(r) && r.Enabled {
							s.event(r.ID, "已自动恢复 Caddy 路由")
						}
					}
				}
			})
			if err != nil {
				delay = min(5*time.Minute, delay*2)
			} else {
				delay = 30 * time.Second
			}
			timer.Reset(delay)
		}
	}()
}
