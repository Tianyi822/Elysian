package websites

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"syscall"

	"elysian/server/internal/shared"
)

var errDockerUnavailable = shared.Conflict("Docker 不可用，暂时无法获取 Git、构建源码或管理动态服务")
var errLegacyStatic = shared.Conflict("检测到旧静态容器登记，请人工核实后处理")

func optionalPort(port int) *int {
	if port == 0 {
		return nil
	}
	return &port
}
func staticSite(r WebsiteRecord) bool { return r.DeploymentTarget == "static" || r.Kind == KindHTML }
func legacyStatic(r WebsiteRecord) bool {
	return staticSite(r) && (r.ContainerID != nil || r.ImageRef != nil || r.CurrentRelease != nil && r.CurrentRelease.ContainerID != "")
}

// Node 静态项目可以在没有构建环境时直接更新为预先构建的 HTML 目录。
func acceptsSource(r WebsiteRecord, c projectCandidate, mode string) bool {
	return r.Kind == c.Kind || (r.Kind == KindNode && staticSite(r) && mode == "artifact" && c.Kind == KindHTML)
}

func checkTarget(r WebsiteRecord, target string) error {
	if legacyStatic(r) {
		return errLegacyStatic
	}
	if staticSite(r) != (target == "static") {
		return shared.InvalidRequest("项目部署目标已固定，请新建项目切换目标")
	}
	return nil
}
func staticProjection(p *websiteProject, r WebsiteRecord, config any) {
	p.DeploymentTarget = "static"
	if r.CurrentRelease != nil {
		p.SPAFallback = r.CurrentRelease.SPAFallback
	}
	if legacyStatic(r) {
		p.RunState = RunStateUnknown
		p.Detail = errLegacyStatic.Error()
		return
	}
	p.RouteApplied = false
	if config == nil {
		p.RunState = RunStateUnknown
		p.Detail = "Caddy 通道不可用，运行状态未确认"
		return
	}
	if !r.Enabled {
		_, active := caddyServers(config)["elysian_"+r.ID]
		_, domainActive := ManagedHosts(config)[stringOrEmpty(r.Domain)]
		if active || domainActive {
			p.RunState = RunStateUnknown
			p.Detail = "已停止的站点仍有路由，请核对"
		}
		return
	}
	sites := caddyManagedSites([]WebsiteRecord{r})
	if len(sites) == 1 && staticApplied(config, sites[0]) {
		p.RouteApplied = true
		if r.Domain == nil {
			p.RunState = RunStateRunning
			return
		}
		if r.Certificate != nil {
			if _, ok := AppliedCertificateFingerprints(config)[r.Certificate.Fingerprint256]; ok {
				p.RunState = RunStateRunning
				return
			}
		}
	}
	p.RunState = RunStateUnknown
	p.Detail = "Caddy 路由或证书未确认，请核对"
}

func (s *websiteService) checkStaticDirectory(r WebsiteRecord) error {
	base, err := wwwrootBase(s.deps.mountRoot)
	if err != nil {
		return err
	}
	rel := r.CurrentRelease
	if legacyStatic(r) || !safeDeploymentID(r.ID) || !isValidWebsiteProjectName(r.Name) || r.RootDir != filepath.Join(base, r.Name) || rel == nil || rel.Target != "static" || !safeDeploymentID(rel.ID) || rel.Directory != filepath.Join(r.RootDir, ".releases", rel.ID, "app") {
		return errors.New("无法确认静态版本目录归属")
	}
	if real, err := filepath.EvalSymlinks(rel.Directory); err != nil || real != rel.Directory {
		return errors.New("静态目录包含链接或已丢失")
	}
	return nil
}
func (s *websiteService) checkStaticPath(r WebsiteRecord) error {
	if err := s.checkStaticDirectory(r); err != nil {
		return err
	}
	info, err := os.Lstat(filepath.Join(r.CurrentRelease.Directory, "index.html"))
	if err != nil || !info.Mode().IsRegular() || info.Sys().(*syscall.Stat_t).Nlink != 1 {
		return errors.New("静态版本缺少 index.html")
	}
	return nil
}

// 面板可能以 umask 0077 启动。只为已核实的面板目录补足 Caddy 组的
// 遍历权限，不开放目录列表，也不改挂载根或其他用户管理的权限。
func allowStaticTraversal(path string, gid uint32) error {
	info, err := os.Lstat(path)
	if err != nil {
		return err
	}
	if !info.IsDir() {
		return errors.New("静态站访问路径不是目录")
	}
	stat := info.Sys().(*syscall.Stat_t)
	mode := info.Mode().Perm()
	if mode&0001 != 0 || stat.Gid == gid && mode&0010 != 0 {
		return nil
	}
	if stat.Uid != uint32(os.Geteuid()) || mode != 0700 || (stat.Gid != gid && stat.Gid != uint32(os.Getegid())) || info.Mode()&(os.ModeSticky|os.ModeSetuid|os.ModeSetgid) != 0 {
		return errors.New("请核实 Caddy 对站点目录的遍历权限")
	}
	if stat.Gid != gid {
		if err = os.Chown(path, -1, int(gid)); err != nil {
			return err
		}
	}
	return os.Chmod(path, 0710)
}

func prepareStaticTraversal(r WebsiteRecord) error {
	root, err := os.Stat(accessRoot)
	if err != nil {
		return err
	}
	gid := root.Sys().(*syscall.Stat_t).Gid
	for _, path := range []string{filepath.Dir(r.RootDir), r.RootDir, filepath.Join(r.RootDir, ".releases"), filepath.Dir(r.CurrentRelease.Directory)} {
		if err = allowStaticTraversal(path, gid); err != nil {
			return err
		}
	}
	return nil
}

func copyStatic(ctx context.Context, src, dest string, manual bool) error {
	real, err := filepath.EvalSymlinks(src)
	if err != nil || src != real {
		return errors.New("静态目录不可信")
	}
	if err = os.MkdirAll(dest, 0755); err != nil {
		return err
	}
	// dest 是本次新建的公开产物目录，权限不能受面板的私有 umask 影响。
	if err = os.Chmod(dest, 0755); err != nil {
		return err
	}
	return walkStatic(ctx, src, manual, func(path, rel string, info os.FileInfo) error {
		target := filepath.Join(dest, rel)
		if info.IsDir() {
			if err := os.MkdirAll(target, 0755); err != nil {
				return err
			}
			return os.Chmod(target, 0755)
		}
		if err := copySingleFile(ctx, path, target); err != nil {
			return err
		}
		return os.Chmod(target, 0644)
	})
}

func walkStatic(ctx context.Context, root string, manual bool, visit func(string, string, os.FileInfo) error) error {
	return filepath.WalkDir(root, func(path string, d os.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if err = ctx.Err(); err != nil {
			return err
		}
		rel, err := filepath.Rel(root, path)
		if err != nil || rel == "." {
			return err
		}
		if manual && rel == ".releases" && d.IsDir() {
			return filepath.SkipDir
		}
		name := strings.ToLower(d.Name())
		if name == ".git" || name == ".releases" || name == ".elysian" || strings.HasPrefix(name, ".elysian-") || strings.HasPrefix(name, ".env") || name == "node_modules" || name == ".ssh" || name == "id_rsa" || name == "id_ed25519" || name == ".npmrc" || name == ".git-credentials" || strings.HasSuffix(name, ".pem") || strings.HasSuffix(name, ".key") || strings.HasSuffix(name, ".p12") || strings.HasSuffix(name, ".pfx") {
			return fmt.Errorf("静态目录含敏感文件或构建工作区 %s，请选择独立的发布目录", rel)
		}
		info, err := d.Info()
		if err != nil {
			return err
		}
		if !info.IsDir() && (!info.Mode().IsRegular() || info.Sys().(*syscall.Stat_t).Nlink != 1) {
			return errors.New("静态目录包含链接或特殊文件")
		}
		if visit != nil {
			return visit(path, rel, info)
		}
		return nil
	})
}

func (s *websiteService) staticResult(ctx context.Context, row WebsiteRecord, open bool) (mutateResult, error) {
	p, err := s.projectRow(ctx, row, s.currentConfigOrNull(ctx))
	result := mutateResult{Project: p}
	if err == nil && open && row.AccessMode == AccessModeDirect {
		sync := s.deps.openFirewallPort(ctx, row.Port, "Elysian 网站 "+row.Name)
		result.FirewallPort = &sync
	}
	return result, err
}
func (s *websiteService) changeStaticAccess(ctx context.Context, prev, next WebsiteRecord) (mutateResult, error) {
	if next.Domain == nil && next.Port == 0 {
		return mutateResult{}, shared.InvalidRequest("请填写直连端口")
	}
	if err := s.applyStatic(ctx, &prev, next, nil); err != nil {
		return mutateResult{}, err
	}
	if prev.Certificate != nil && (next.Certificate == nil || next.Certificate.Ref != prev.Certificate.Ref) {
		if err := s.deps.certificates.Remove(ctx, prev.Certificate.Ref); err != nil {
			s.event(next.ID, "原证书清理失败，请核实")
		}
	}
	s.event(next.ID, "已更新访问配置")
	return s.staticResult(ctx, next, next.Enabled && next.Port != prev.Port)
}
func (s *websiteService) staticPower(ctx context.Context, row WebsiteRecord, enabled bool) (websiteProject, error) {
	if legacyStatic(row) {
		return websiteProject{}, errLegacyStatic
	}
	next := copyRecord(row)
	next.Enabled = enabled
	if enabled && next.ProbeToken == "" {
		next.ProbeToken = newDeploymentID()
	}
	if enabled && row.CurrentRelease == nil {
		id := newDeploymentID()
		root := filepath.Join(row.RootDir, ".releases")
		if err := os.Mkdir(root, 0755); err != nil && !os.IsExist(err) {
			return websiteProject{}, err
		}
		if real, err := filepath.EvalSymlinks(root); err != nil || real != root {
			return websiteProject{}, errors.New("发布目录不可信")
		}
		dir := filepath.Join(root, id, "app")
		if err := copyStatic(ctx, row.RootDir, dir, true); err != nil {
			_ = os.RemoveAll(filepath.Dir(dir))
			return websiteProject{}, err
		}
		next.CurrentRelease = &releaseRecord{ID: id, Target: "static", Directory: dir, CreatedAt: isoNowUTC()}
	}
	if err := s.applyStatic(ctx, &row, next, nil); err != nil {
		if row.CurrentRelease == nil && next.CurrentRelease != nil && !errors.Is(err, errStaticUncertain) {
			_ = os.RemoveAll(filepath.Dir(next.CurrentRelease.Directory))
		}
		return websiteProject{}, err
	}
	if enabled {
		s.event(row.ID, "站点已启动，首页检查通过")
	} else {
		s.event(row.ID, "站点已停止")
	}
	result, err := s.staticResult(ctx, next, enabled && !row.Enabled)
	return result.Project, err
}

func (s *websiteService) removeStatic(ctx context.Context, r WebsiteRecord) error {
	if legacyStatic(r) {
		return errLegacyStatic
	}
	base, err := wwwrootBase(s.deps.mountRoot)
	if err != nil || !safeDeploymentID(r.ID) || !isValidWebsiteProjectName(r.Name) || r.RootDir != filepath.Join(base, r.Name) {
		return errors.New("无法确认站点目录归属")
	}
	stopped := copyRecord(r)
	stopped.Enabled = false
	if err = s.applyStatic(ctx, &r, stopped, nil); err != nil {
		return err
	}
	if err = s.deps.docker.RemoveSiteDir(r.RootDir, s.deps.mountRoot); err != nil {
		return err
	}
	if r.Certificate != nil {
		if err = s.deps.certificates.Remove(ctx, r.Certificate.Ref); err != nil {
			return err
		}
	}
	if err = removeSiteLogs(r.ID); err != nil {
		return err
	}
	if s.deployments != nil {
		for _, suffix := range []string{".log", ".log.1"} {
			if e := os.Remove(filepath.Join(s.deployments.logRoot, "site-"+r.ID+suffix)); e != nil && !os.IsNotExist(e) {
				return e
			}
		}
	}
	return s.deps.registry.Remove(ctx, r.ID)
}
