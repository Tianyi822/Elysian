package websites

import (
	"context"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"reflect"
	"strconv"
	"time"

	"elysian/server/internal/shared"
)

var errStaticUncertain = errors.New("静态路由或版本恢复未确认，请核实")

// 连接受控的本机监听，使用真实域名作为 Host 和 TLS ServerName。
func (s *websiteService) verifyStatic(ctx context.Context, r WebsiteRecord) error {
	if err := s.checkStaticPath(r); err != nil {
		return err
	}
	check := r.CurrentRelease.HealthCheck
	if err := validateHealthCheck(check); err != nil {
		return err
	}
	file, err := os.Open(filepath.Join(r.CurrentRelease.Directory, "index.html"))
	if err != nil {
		return err
	}
	defer file.Close()
	hash := sha256.New()
	size, err := io.Copy(hash, contextReader{ctx, file})
	if err != nil {
		return err
	}
	host := s.deps.probeHost
	if host == "" {
		host = "127.0.0.1"
	}
	port := r.Port
	origin := "http://" + net.JoinHostPort(host, strconv.Itoa(port))
	var roots *x509.CertPool
	if r.Domain != nil {
		port = 443
		origin = "https://" + *r.Domain
		if len(s.deps.trustedRoots) > 0 {
			roots = x509.NewCertPool()
			for _, root := range s.deps.trustedRoots {
				roots.AddCert(root)
			}
		}
	}
	transport := &http.Transport{DisableCompression: true, DisableKeepAlives: true, TLSClientConfig: &tls.Config{RootCAs: roots, MinVersion: tls.VersionTLS12}, DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, "tcp", net.JoinHostPort(host, strconv.Itoa(port)))
	}}
	defer transport.CloseIdleConnections()
	client := http.Client{Transport: transport, Timeout: 3 * time.Second, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}
	verify := func(ctx context.Context, path string, status int, home bool) error {
		req, e := http.NewRequestWithContext(ctx, http.MethodGet, origin+path, nil)
		if e != nil {
			return e
		}
		if r.ProbeToken != "" {
			req.Header.Set("X-Elysian-Probe", r.ProbeToken)
		}
		resp, e := client.Do(req)
		if e != nil {
			return e
		}
		defer resp.Body.Close()
		if resp.StatusCode != status || status >= 500 {
			return fmt.Errorf("HTTP 期望 %d，实际 %d", status, resp.StatusCode)
		}
		if home {
			actual := sha256.New()
			n, e := io.Copy(actual, io.LimitReader(resp.Body, size+1))
			if e != nil {
				return e
			}
			if n != size || string(actual.Sum(nil)) != string(hash.Sum(nil)) {
				return errors.New("首页内容与候选 index.html 不一致")
			}
		}
		return nil
	}
	run := func(path string, status, seconds int, home bool) error {
		start := time.Now()
		probe, cancel := context.WithTimeout(ctx, time.Duration(seconds)*time.Second)
		defer cancel()
		for {
			e := verify(probe, path, status, home)
			if e == nil {
				return nil
			}
			select {
			case <-probe.Done():
				return fmt.Errorf("Caddy 就绪检查失败（%d ms）：%w", time.Since(start).Milliseconds(), e)
			case <-time.After(time.Second):
			}
		}
	}
	if err = run("/", 200, 30, true); err != nil {
		return err
	}
	if check != nil && check.Mode == "http" {
		return run(check.Path, check.ExpectedStatus, check.TimeoutSeconds, false)
	}
	return nil
}

func (s *websiteService) restoreSite(ctx context.Context, prev *WebsiteRecord, next WebsiteRecord) error {
	rows, err := s.deps.registry.List(ctx)
	if err != nil {
		return err
	}
	var registered *WebsiteRecord
	for i := range rows {
		if rows[i].ID == next.ID {
			if registered != nil {
				return errors.New("站点登记重复，无法自动恢复")
			}
			registered = &rows[i]
		}
	}
	// 首次发布允许尚无登记。已有站点的登记若被删除，不得用检查点重新创建。
	if !reflect.DeepEqual(registered, prev) && !reflect.DeepEqual(registered, &next) {
		return errors.New("站点登记已发生其他变化，无法自动恢复")
	}
	candidate := projectRows(rows, next.ID, &next)
	original := projectRows(rows, next.ID, prev)
	if _, _, err = s.reconcileRoutes(ctx, candidate, original, restoreRoutes); err != nil {
		return err
	}
	if prev == nil {
		err = s.deps.registry.Remove(ctx, next.ID)
	} else {
		err = s.deps.registry.Put(ctx, *prev)
	}
	if err != nil {
		return err
	}
	rows, err = s.deps.registry.List(ctx)
	if err != nil {
		return err
	}
	var restored *WebsiteRecord
	for i := range rows {
		if rows[i].ID == next.ID {
			restored = &rows[i]
		}
	}
	if !reflect.DeepEqual(restored, prev) {
		return errors.New("旧站登记回读不一致")
	}
	if prev != nil && prev.Enabled {
		return s.verifyStatic(ctx, *prev)
	}
	return nil
}

// 调用方持有全局下发队列，失败恢复也在同一次排队内完成。
func (s *websiteService) applyStatic(ctx context.Context, prev *WebsiteRecord, next WebsiteRecord, commit func() error) error {
	rows, err := s.deps.registry.List(ctx)
	if err != nil {
		return err
	}
	others := projectRows(rows, next.ID, nil)
	for _, r := range others {
		if r.Name == next.Name || next.Domain != nil && stringOrEmpty(r.Domain) == *next.Domain {
			return shared.Conflict("项目名或域名已被占用")
		}
	}
	if next.Port != 0 && (prev == nil || prev.Port != next.Port || !prev.Enabled && next.Enabled) {
		if err = s.validatePort(ctx, next.Port, others, true); err != nil {
			return err
		}
	}
	if next.Enabled {
		if err = s.checkStaticPath(next); err != nil {
			return err
		}
		if err = walkStatic(ctx, next.CurrentRelease.Directory, false, nil); err != nil {
			return err
		}
	}
	old, _, err := s.changeRoutes(ctx, rows, append(others, next))
	if err != nil && old == nil {
		return err
	}
	if err == nil && next.Enabled {
		err = s.verifyStatic(ctx, next)
	}
	if err == nil {
		err = ctx.Err()
	}
	if err == nil {
		err = s.deps.registry.Put(ctx, next)
	}
	if err == nil && commit != nil {
		err = commit()
	}
	if err == nil {
		return nil
	}
	restoreCtx, cancel := context.WithTimeout(context.Background(), 180*time.Second)
	defer cancel()
	if e := s.restoreSite(restoreCtx, prev, next); e != nil {
		return errors.Join(err, errStaticUncertain, e)
	}
	return err
}

func (m *deploymentManager) publishStatic(ctx context.Context, id string, prev *WebsiteRecord, next WebsiteRecord, task deploymentTask, persisted *bool) error {
	err := m.mutate(id, func(t *deploymentTask) {
		t.CreatedSiteRoot, t.CreatedReleases = task.CreatedSiteRoot, task.CreatedReleases
		t.State = "publishing"
		t.Stage = "切换 Caddy 路由并校验首页"
		t.Previous, t.Pending, t.ProjectID = prev, &next, next.ID
		t.PreviousRunning = prev != nil && prev.Enabled
	})
	if err != nil {
		return err
	}
	*persisted = true
	s := m.service
	s.queue.run(func() {
		start := time.Now()
		err = s.applyStatic(ctx, prev, next, func() error {
			return m.mutate(id, func(t *deploymentTask) {
				t.Phases = append(t.Phases, deploymentPhase{Name: "Caddy 路由与就绪检查", Result: "passed", DurationMS: time.Since(start).Milliseconds()})
				t.Release = next.CurrentRelease
				t.Pending = nil
				t.Previous = nil
				t.Stage = "静态版本已切换"
			})
		})
		if err != nil {
			if !errors.Is(err, errStaticUncertain) {
				if next.CurrentRelease.ID == id {
					if e := s.cleanStaticRelease(next, next.CurrentRelease); e != nil {
						err = errors.Join(err, e)
						return
					}
					removeEmptyDeploymentDirs(next.RootDir, task)
					if prev == nil {
						if e := removeSiteLogs(next.ID); e != nil {
							err = errors.Join(err, e)
							return
						}
					}
				}
				err = errors.Join(err, m.mutate(id, func(t *deploymentTask) {
					t.Phases = append(t.Phases, deploymentPhase{Name: "Caddy 路由与就绪检查", Result: "failed", DurationMS: time.Since(start).Milliseconds()})
					t.Pending = nil
					t.Previous = nil
				}))
			}
			if prev != nil {
				s.event(next.ID, "发布未完成，请核对部署记录")
			}
			return
		}
		s.event(next.ID, "已切换到版本 "+next.CurrentRelease.ID+"，Caddy 路由及首页检查通过")
		if prev != nil && prev.PreviousRelease != nil && prev.PreviousRelease.ID != next.CurrentRelease.ID {
			if e := s.cleanStaticRelease(*prev, prev.PreviousRelease); e != nil {
				m.log(id, "旧版本清理失败："+e.Error())
			}
		}
	})
	if err == nil && next.AccessMode == AccessModeDirect {
		result := s.deps.openFirewallPort(context.WithoutCancel(ctx), next.Port, "Elysian 网站 "+next.Name)
		m.log(id, "直连端口同步状态："+result.State)
	}
	return err
}
func (s *websiteService) cleanStaticRelease(r WebsiteRecord, release *releaseRecord) error {
	r.CurrentRelease = release
	if err := s.checkStaticDirectory(r); err != nil {
		return err
	}
	return os.RemoveAll(filepath.Dir(release.Directory))
}
func (m *deploymentManager) restoreStatic(ctx context.Context, t *deploymentTask) error {
	r := *t.Pending
	if legacyStatic(r) {
		return errLegacyStatic
	}
	if err := m.service.restoreSite(ctx, t.Previous, r); err != nil {
		return err
	}
	if r.CurrentRelease != nil && r.CurrentRelease.ID == t.ID {
		if _, err := os.Lstat(filepath.Dir(r.CurrentRelease.Directory)); os.IsNotExist(err) {
			return nil
		}
		if err := m.service.cleanStaticRelease(r, r.CurrentRelease); err != nil {
			return err
		}
		removeEmptyDeploymentDirs(r.RootDir, *t)
		if t.Previous == nil {
			return removeSiteLogs(r.ID)
		}
	}
	return nil
}
