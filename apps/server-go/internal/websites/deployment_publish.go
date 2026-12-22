package websites

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"time"

	"elysian/server/internal/seam"
)

func recordValue(v any) WebsiteRecord {
	switch r := v.(type) {
	case WebsiteRecord:
		return r
	case *WebsiteRecord:
		if r != nil {
			return *r
		}
	}
	return WebsiteRecord{}
}
func runtimeRecordKind(v any) string {
	r := recordValue(v)
	if r.DeploymentTarget == "static" {
		return KindHTML
	}
	return r.Kind
}
func runtimeRecordDir(v any) string {
	r := recordValue(v)
	if r.CurrentRelease != nil {
		return r.CurrentRelease.Directory
	}
	return r.RootDir
}
func runtimeRecordVersion(v any) string {
	r := recordValue(v)
	if runtimeRecordKind(r) == KindHTML {
		return versionOrDefault(nil)
	}
	return versionOrDefault(r.RuntimeVersion)
}
func syncReleaseRecord(r WebsiteRecord) WebsiteRecord {
	r = copyRecord(r)
	if r.CurrentRelease != nil {
		r.CurrentRelease.ContainerID = stringOrEmpty(r.ContainerID)
		r.CurrentRelease.ContainerName = stringOrEmpty(r.ContainerName)
		r.CurrentRelease.Command = stringOrEmpty(r.DeployCommand)
	}
	return r
}
func recordIdentity(r WebsiteRecord, self string) containerIdentity {
	return containerIdentity{ContainerID: stringOrEmpty(r.ContainerID), ContainerName: stringOrEmpty(r.ContainerName), ProjectID: r.ID, Kind: runtimeRecordKind(r), Version: runtimeRecordVersion(r), ImageRef: stringOrEmpty(r.ImageRef), RootDir: runtimeRecordDir(r), SelfContainerID: self}
}
func releaseAsRecord(r WebsiteRecord, release releaseRecord) WebsiteRecord {
	r = copyRecord(r)
	r.CurrentRelease = &release
	r.DeploymentTarget = release.Target
	r.BuildRuntimeVersion = release.BuildVersion
	r.ContainerID = stringPtr(release.ContainerID)
	r.ContainerName = stringPtr(release.ContainerName)
	r.ImageRef = stringPtr(release.RuntimeImage)
	r.RuntimeVersion = stringPtr(release.RuntimeVersion)
	if release.Target == "static" {
		r.RuntimeVersion = nil
	}
	r.DeployCommand = stringPtr(release.Command)
	return r
}
func (s *websiteService) assertRecordContainer(ctx context.Context, r WebsiteRecord) error {
	if legacyStatic(r) {
		return errLegacyStatic
	}
	if staticSite(r) {
		return nil
	}
	if s.deps.dockerDisabled {
		return errDockerUnavailable
	}
	if r.ContainerID == nil {
		return nil
	}
	if _, real := s.deps.docker.(*websiteDocker); !real {
		return nil
	}
	info, err := s.deps.docker.Inspect(ctx, *r.ContainerID)
	if err != nil {
		return err
	}
	if seam.IsSelfContainer(s.deps.selfContainerID, *r.ContainerID) {
		return errors.New("站点容器身份核对失败")
	}
	cfg := object(info["Config"])
	labels := object(cfg["Labels"])
	identity := recordIdentity(r, s.deps.selfContainerID)
	if info["Name"] != "/"+identity.ContainerName || cfg["Image"] != identity.ImageRef || labels["elysian.managed"] != "true" || labels["elysian.website"] != "true" || labels["elysian.website.project"] != r.ID || labels["elysian.website.kind"] != identity.Kind || labels["elysian.website.version"] != identity.Version {
		return errors.New("站点容器身份核对失败")
	}
	target := siteAppTarget

	mounts, _ := info["Mounts"].([]any)
	for _, v := range mounts {
		m := object(v)
		if m["Type"] == "bind" && m["Source"] == identity.RootDir && m["Destination"] == target {
			return nil
		}
	}
	return errors.New("站点容器挂载身份核对失败")
}
func (m *deploymentManager) publish(ctx context.Context, id, app, artifact string, c projectCandidate) error {
	t, err := m.getTask(id)
	if err != nil {
		return err
	}
	src, err := m.getSource(t.SourceID)
	if err != nil {
		return err
	}
	if t.ProjectID == "" {
		if !m.service.inProgress.acquire(createMutexKey) {
			return errors.New("网站项目正在创建，请重试部署")
		}
		defer m.service.inProgress.remove(createMutexKey)
	}
	var row WebsiteRecord
	var previous *WebsiteRecord
	previousRunning := false
	if t.ProjectID != "" {
		r, e := m.service.record(ctx, t.ProjectID)
		if e != nil {
			return e
		}
		if err = checkTarget(r, t.Config.Target); err != nil {
			return err
		}
		if !acceptsSource(r, c, src.Mode) {
			return errors.New("重新部署的项目类型必须与原项目一致")
		}
		if err = m.service.assertRecordContainer(ctx, r); err != nil {
			return err
		}
		if r.ContainerID != nil {
			info, e := m.service.deps.docker.Inspect(ctx, *r.ContainerID)
			if e != nil {
				return e
			}
			previousRunning, _ = object(info["State"])["Running"].(bool)
		}
		previous = &r
		row = copyRecord(r)
	} else {
		rows, e := m.service.deps.registry.List(ctx)
		if e != nil {
			return e
		}
		for _, r := range rows {
			if r.Name == t.Name {
				return errors.New("项目名称已存在")
			}
			if r.Domain != nil && *r.Domain == t.Input.Access.Domain {
				return errors.New("域名已被使用")
			}
		}
		if e = m.service.validatePort(ctx, t.Input.Port, rows, t.Config.Target == "static"); e != nil {
			return e
		}
		base, e := wwwrootBase(m.service.deps.mountRoot)
		if e != nil {
			return e
		}
		_, statErr := os.Lstat(filepath.Join(base, t.Name))
		t.CreatedSiteRoot = os.IsNotExist(statErr)
		root, e := m.service.deps.docker.EnsureSiteDir(t.Name, m.service.deps.mountRoot)
		if e != nil {
			return e
		}
		row = WebsiteRecord{ID: newDeploymentID(), Kind: c.Kind, Name: t.Name, Port: t.Input.Port, RootDir: root, AccessMode: t.Input.Access.Mode, Certificate: t.StagedCertificate, Category: CategoryDevelopment, CreatedAt: time.Now().UTC().Format(time.RFC3339)}
		if t.Input.Access.Mode == "domain" {
			row.Domain = stringPtr(t.Input.Access.Domain)
		}
	}
	resolvedRoot, rootErr := filepath.EvalSymlinks(row.RootDir)
	if rootErr != nil || resolvedRoot != row.RootDir {
		return errors.New("项目根目录身份已改变，无法发布")
	}
	// 版本目录不能包含宿主链接；目录创建与复制均在项目专属根之下。
	releases := filepath.Join(row.RootDir, ".releases")
	if _, err = os.Lstat(releases); err == nil {
		info, e := os.Lstat(releases)
		if e != nil || !info.IsDir() {
			return errors.New("发布目录不可信")
		}
	} else if !os.IsNotExist(err) {
		return err
	} else {
		t.CreatedReleases = true
	}
	releaseDir := filepath.Join(releases, id, "app")
	if _, err = os.Lstat(filepath.Dir(releaseDir)); err == nil {
		return errors.New("发布版本目录已存在")
	}
	published := false
	defer func() {
		if !published {
			_ = os.RemoveAll(filepath.Dir(releaseDir))
			removeEmptyDeploymentDirs(row.RootDir, t)
		}
	}()
	if err = m.prepareRelease(ctx, app, artifact, releaseDir, c, t.Config); err != nil {
		return err
	}
	row.GitURL = nil
	if src.GitURL != "" {
		row.GitURL = stringPtr(src.GitURL)
	}
	release := releaseRecord{SPAFallback: t.Config.SPAFallback, HealthCheck: t.Config.HealthCheck, ID: id, CreatedAt: time.Now().UTC().Format(time.RFC3339), SourceID: t.SourceID, Commit: src.Commit, Directory: releaseDir, Target: t.Config.Target, BuildImage: t.BuildImage, RuntimeImage: t.RuntimeImage, BuildVersion: t.Config.BuildVersion, RuntimeVersion: t.Config.RuntimeVersion, Command: t.Config.Command}
	row.CurrentRelease = &release
	row.DeploymentTarget = t.Config.Target
	row.BuildRuntimeVersion = t.Config.BuildVersion
	row.RuntimeVersion = stringPtr(t.Config.RuntimeVersion)
	if row.DeploymentTarget == "static" {
		row.RuntimeVersion = nil
		row.CurrentRelease.RuntimeVersion = ""
	}
	row.ImageRef = stringPtr(t.RuntimeImage)
	row.DeployCommand = stringPtr(t.Config.Command)
	row.Note = t.Input.Note
	row.Enabled = true
	if previous != nil {
		if previous.CurrentRelease != nil {
			old := *previous.CurrentRelease
			row.PreviousRelease = &old
		} else if !staticSite(row) {
			row.PreviousRelease = &releaseRecord{ID: newDeploymentID(), CreatedAt: previous.CreatedAt, Directory: previous.RootDir, Target: map[bool]string{true: "static", false: "service"}[previous.Kind == KindHTML], RuntimeImage: stringOrEmpty(previous.ImageRef), RuntimeVersion: stringOrEmpty(previous.RuntimeVersion), Command: stringOrEmpty(previous.DeployCommand), ContainerID: stringOrEmpty(previous.ContainerID), ContainerName: stringOrEmpty(previous.ContainerName)}
		}
	}
	if staticSite(row) {
		if row.ProbeToken == "" {
			row.ProbeToken = newDeploymentID()
		}
		row.ImageRef = nil
		row.DeployCommand = nil
		row.ContainerID = nil
		row.ContainerName = nil
		return m.publishStatic(ctx, id, previous, row, t, &published)
	}
	name := m.service.deps.docker.NewContainerName()
	creation := time.Now()
	container, err := m.service.deps.docker.Create(ctx, containerCreateInput{ImageRef: t.RuntimeImage, Kind: runtimeRecordKind(row), Version: runtimeRecordVersion(row), ProjectID: row.ID, Port: row.Port, BindSource: releaseDir, AccessMode: row.AccessMode, Command: row.DeployCommand, ContainerName: name})
	if err != nil {
		return err
	}
	row.ContainerID = stringPtr(container)
	row.ContainerName = stringPtr(name)
	row = syncReleaseRecord(row)
	createdSiteRoot, createdReleases := t.CreatedSiteRoot, t.CreatedReleases
	if err = m.mutate(id, func(t *deploymentTask) {
		t.CreatedSiteRoot, t.CreatedReleases = createdSiteRoot, createdReleases
		t.Phases = append(t.Phases, deploymentPhase{Name: "创建候选容器", Result: "passed", DurationMS: time.Since(creation).Milliseconds()})
		t.State = "publishing"
		t.Stage = "切换容器并检查就绪状态"
		t.Previous = previous
		t.PreviousRunning = previousRunning
		t.Pending = &row
		t.ProjectID = row.ID
	}); err != nil {
		_ = m.service.deps.docker.RemoveCreated(context.WithoutCancel(ctx), container)
		return err
	}
	// 从持久化检查点开始，失败版本目录只由恢复流程清理。
	published = true
	if err = m.switchRelease(ctx, id, previous, row); err != nil {
		return err
	}
	if row.AccessMode == AccessModeDirect {
		sync := m.service.deps.openFirewallPort(context.WithoutCancel(ctx), row.Port, "Elysian 网站 "+row.Name)
		m.log(id, fmt.Sprintf("直连端口同步状态：%s", sync.State))
	}
	if previous != nil && previous.PreviousRelease != nil {
		retired := releaseAsRecord(*previous, *previous.PreviousRelease)
		if _, e := m.service.deps.docker.RemoveManaged(ctx, recordIdentity(retired, m.service.deps.selfContainerID)); e != nil {
			m.log(id, "旧版本容器清理需要处理："+e.Error())
		} else if strings.HasPrefix(retired.CurrentRelease.Directory, releases+string(filepath.Separator)) {
			_ = os.RemoveAll(filepath.Dir(retired.CurrentRelease.Directory))
		}
	}
	return nil
}
func (m *deploymentManager) prepareRelease(ctx context.Context, app, artifact, dest string, c projectCandidate, cfg buildConfig) error {
	src, err := archivePath(app, artifact)
	if err != nil {
		return err
	}
	info, err := os.Stat(src)
	if err != nil {
		return err
	}
	if cfg.Target == "static" {
		return copyStatic(ctx, src, dest, false)
	}
	if info.IsDir() {
		return copyDeploymentTree(ctx, src, dest)
	}
	if err = os.MkdirAll(dest, 0755); err != nil {
		return err
	}
	target := filepath.Base(src)
	if c.Kind == KindJava && strings.HasSuffix(src, ".jar") {
		target = "app.jar"
	}
	if c.Kind == KindGo {
		target = "server"
	}
	if err = copySingleFile(ctx, src, filepath.Join(dest, target)); err != nil {
		return err
	}
	if c.Kind == KindGo {
		err = os.Chmod(filepath.Join(dest, target), 0755)
	}
	if c.Kind == KindJava {
		for _, dir := range []string{filepath.Join(filepath.Dir(src), "dependencies"), filepath.Join(app, "lib")} {
			if stat, e := os.Stat(dir); e == nil && stat.IsDir() {
				if err = copyDeploymentTree(ctx, dir, filepath.Join(dest, "lib")); err != nil {
					return err
				}
			}
		}
	}
	return err
}
func copySingleFile(ctx context.Context, src, dest string) error {
	tmp, err := os.MkdirTemp(filepath.Dir(dest), ".copy-*")
	if err != nil {
		return err
	}
	defer os.RemoveAll(tmp)
	in, err := os.Open(src)
	if err != nil {
		return err
	}
	defer in.Close()
	info, err := in.Stat()
	if err != nil {
		return err
	}
	out, err := os.OpenFile(dest, os.O_CREATE|os.O_EXCL|os.O_WRONLY, info.Mode().Perm())
	if err != nil {
		return err
	}
	_, err = io.Copy(out, contextReader{ctx, in})
	ce := out.Close()
	if err != nil {
		return err
	}
	return ce
}

// 仅回收本次创建且仍为空的目录，保留站点已有的文件和空目录。
func removeEmptyDeploymentDirs(root string, t deploymentTask) {
	if t.CreatedReleases {
		_ = os.Remove(filepath.Join(root, ".releases"))
	}
	if t.CreatedSiteRoot {
		_ = os.Remove(root)
	}
}

func (m *deploymentManager) restoreInterrupted(ctx context.Context, t *deploymentTask) error {
	if t.Pending == nil {
		return nil
	}
	if staticSite(*t.Pending) {
		return m.restoreStatic(ctx, t)
	}
	if t.Pending.ContainerID != nil {
		// RemoveManaged 自行核实完整身份，重启重试时允许候选容器已经删除。
		if _, err := m.service.deps.docker.RemoveManaged(ctx, recordIdentity(*t.Pending, m.service.deps.selfContainerID)); err != nil {
			return err
		}
	}
	if t.Previous != nil {
		if err := m.service.assertRecordContainer(ctx, *t.Previous); err != nil {
			return err
		}
		if t.Previous.ContainerID != nil && t.PreviousRunning {
			if err := m.service.deps.docker.Start(ctx, *t.Previous.ContainerID); err != nil {
				return err
			}
		}
		if err := m.service.deps.registry.Put(ctx, *t.Previous); err != nil {
			return err
		}
	} else {
		if err := m.service.deps.registry.Remove(ctx, t.Pending.ID); err != nil {
			return err
		}
	}
	if t.Pending.CurrentRelease != nil && t.Pending.CurrentRelease.ID == t.ID && strings.HasPrefix(t.Pending.CurrentRelease.Directory, filepath.Join(t.Pending.RootDir, ".releases")+string(filepath.Separator)) {
		if err := os.RemoveAll(filepath.Dir(t.Pending.CurrentRelease.Directory)); err != nil {
			return fmt.Errorf("候选版本目录清理未确认：%w", err)
		}
		removeEmptyDeploymentDirs(t.Pending.RootDir, *t)
	}
	rows, err := m.service.deps.registry.List(ctx)
	if err != nil {
		return err
	}
	var restored *WebsiteRecord
	for i := range rows {
		if rows[i].ID == t.Pending.ID {
			restored = &rows[i]
			break
		}
	}
	if (t.Previous == nil) != (restored == nil) || (restored != nil && stringOrEmpty(restored.ContainerID) != stringOrEmpty(t.Previous.ContainerID)) {
		return errors.New("原项目登记恢复尚未确认")
	}
	if t.Pending.Domain != nil {
		var pushed caddyPushResult
		pushed, err = m.service.pushCaddyConfig(ctx, rows, projectRows(rows, t.Pending.ID, t.Pending))
		if err == nil && !pushed.applied {
			return errors.New("原项目域名路由恢复未确认")
		}
	}
	if err != nil {
		return err
	}
	if restored != nil && restored.ContainerID != nil {
		info, e := m.service.deps.docker.Inspect(ctx, *restored.ContainerID)
		if e != nil {
			return e
		}
		running, ok := object(info["State"])["Running"].(bool)
		if !ok || running != t.PreviousRunning {
			return errors.New("原容器运行状态未恢复")
		}
		if running && m.engine.transport != nil {
			if e = m.ready(ctx, *restored, t.ID); e != nil {
				return fmt.Errorf("原容器就绪检查失败：%w", e)
			}
		}
	}
	return nil
}

// 发布和回滚共用切换队列。旧容器停止后不再下载镜像或准备工作区。
func (m *deploymentManager) switchRelease(ctx context.Context, id string, previous *WebsiteRecord, next WebsiteRecord) (err error) {
	m.service.queue.run(func() {
		if previous != nil && previous.ContainerID != nil {
			err = m.timed(id, "停止原容器", func() error { return m.service.deps.docker.Stop(ctx, *previous.ContainerID) })
		}
		if err == nil {
			err = m.timed(id, "启动候选容器", func() error { return m.service.deps.docker.Start(ctx, *next.ContainerID) })
		}
		if err == nil {
			err = m.timed(id, "就绪检查", func() error { return m.ready(ctx, next, id) })
		}
		if err == nil {
			err = ctx.Err()
		}
		if err == nil {
			err = m.service.deps.registry.Put(ctx, next)
		}
		if err == nil && next.Domain != nil {
			rows, e := m.service.deps.registry.List(ctx)
			if e != nil {
				err = e
			} else {
				var pushed caddyPushResult
				pushed, err = m.service.pushCaddyConfig(ctx, rows, projectRows(rows, next.ID, previous))
				if err == nil && !pushed.applied {
					err = errors.New("域名路由下发未确认")
				}
			}
		}
		if err == nil {
			err = m.mutate(id, func(t *deploymentTask) {
				t.Release = next.CurrentRelease
				t.Pending, t.Previous = nil, nil
				t.Stage = "版本已切换，正在完成清理"
			})
		}
		if err == nil {
			return
		}
		restoreCtx, cancel := context.WithTimeout(context.Background(), 180*time.Second)
		defer cancel()
		latest, e := m.getTask(id)
		if e == nil {
			e = m.timed(id, "恢复原版本", func() error { return m.restoreInterrupted(restoreCtx, &latest) })
		}
		if e != nil {
			err = fmt.Errorf("%w；恢复结果未确认：%s", err, e)
			return
		}
		err = errors.Join(err, m.mutate(id, func(t *deploymentTask) { t.Pending, t.Previous = nil, nil }))
	})
	return err
}

// 先归还项目互斥和工作槽，再发布可继续或已完成状态，避免随后操作撞上上一轮清理。
func (m *deploymentManager) finishExecution(id string, finish func(*deploymentTask), cancelled bool) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if cancel := m.cancel[id]; cancel != nil {
		cancel()
		delete(m.cancel, id)
	}
	if m.tasks[id] == nil {
		return
	}
	updated := *m.tasks[id]
	if finish == nil {
		m.releaseStagedCertificate(&updated)
		return
	}
	finish(&updated)
	if updated.State == "awaiting-config" && cancelled {
		updated.State, updated.Stage = "cancelled", "已取消"
	}
	updated.UpdatedAt = time.Now().UTC().Format(time.RFC3339)
	if err := m.publishTaskLocked(id, &updated); err != nil {
		m.log(id, "任务结果写入失败："+err.Error())
		return
	}
	if updated.State == "cancelled" {
		_ = os.RemoveAll(filepath.Join(m.sourceRoot, id+"-output"))
		m.releaseStagedCertificate(&updated)
	}
	if updated.State == "succeeded" {
		m.log(id, updated.Stage)
	}
}

func finishSuccessfulRelease(t *deploymentTask) {
	t.State = "succeeded"
	t.Stage = readinessLabel(t.Config.HealthCheck)
	if t.Config.Target == "static" {
		t.Stage = "Caddy 路由和首页内容校验通过"
		if t.Config.HealthCheck != nil {
			t.Stage += "，" + readinessLabel(t.Config.HealthCheck)
		}
	}
	if t.Config.CandidateID == "rollback" {
		t.Stage = "已回滚，" + t.Stage
	}
}
