package websites

import (
	"context"
	"encoding/json"
	"errors"

	"io"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"

	"elysian/server/internal/atomicfile"
	"elysian/server/internal/paths"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
	"elysian/server/internal/tasklog"
	"elysian/server/internal/taskstore"
)

type deploymentManager struct {
	mu                        sync.Mutex
	service                   *websiteService
	engine                    deploymentEngine
	root, sourceRoot, logRoot string
	sources                   map[string]*sourceRecord
	tasks                     map[string]*deploymentTask
	cancel                    map[string]context.CancelFunc
	workers                   chan struct{}

	cleanupStop chan struct{}
	cleanupDone chan struct{}
	cleanupOnce sync.Once
}

func newDeploymentManager(s *websiteService, e deploymentEngine, root, sourceRoot, logRoot string) *deploymentManager {
	m := &deploymentManager{service: s, engine: e, root: root, sourceRoot: sourceRoot, logRoot: logRoot, sources: map[string]*sourceRecord{}, tasks: map[string]*deploymentTask{}, cancel: map[string]context.CancelFunc{}, workers: make(chan struct{}, e.limits.Concurrency)}
	for _, dir := range []string{root, sourceRoot, logRoot} {
		_ = os.MkdirAll(dir, 0700)
	}
	ownerPath := filepath.Join(root, "owner-id")
	m.engine.owner = strings.TrimSpace(smallText(ownerPath))
	if !safeDeploymentID(m.engine.owner) {
		m.engine.owner = newDeploymentID()
		_ = os.WriteFile(ownerPath, []byte(m.engine.owner), 0600)
	}
	if e.transport != nil {
		m.cleanupContainers()
	}
	files, _ := filepath.Glob(filepath.Join(sourceRoot, "*", "source.json"))
	for _, f := range files {
		var src sourceRecord
		if json.Unmarshal([]byte(smallText(f)), &src) == nil && safeDeploymentID(src.ID) {
			if src.State == "preparing" {
				if src.FetchContainer != "" {
					if e.remove(src.FetchContainer) == nil {
						src.FetchContainer = ""
					}
				}
				src.State = "interrupted"
				src.Error = "面板重启中断了来源准备，请重新提交"
				_ = writeDeploymentJSON(f, &src)
			}
			m.sources[src.ID] = &src
		}
	}
	files, _ = m.ledger().Glob()
	for _, f := range files {
		var t deploymentTask
		if json.Unmarshal([]byte(smallText(f)), &t) == nil && safeDeploymentID(t.ID) {
			if activeDeployment(t.State) || unsettledDeployment(t) {
				t.State = "interrupted"
				t.Stage = "面板重启中断"
				t.Error = "任务因面板重启中断，未自动重新发布"
				if t.Pending != nil {
					m.tasks[t.ID] = &t
					ctx, cancel := context.WithTimeout(context.Background(), 180*time.Second)
					if err := m.restoreInterrupted(ctx, &t); err != nil {
						t.Error += "；恢复失败，需要处理：" + err.Error()
					} else {
						t.Pending, t.Previous = nil, nil
					}
					cancel()
					t.AuxContainers = m.tasks[t.ID].AuxContainers
				}
				if t.TestResult == "pending" {
					t.TestResult = "unknown"
				}
				if t.BuildContainer != "" {
					if err := e.remove(t.BuildContainer); err != nil {
						t.Error += "；构建容器清理未确认"
					} else {
						t.BuildContainer = ""
					}
				}
				remaining := t.AuxContainers[:0]
				for _, container := range t.AuxContainers {
					if err := e.remove(container); err != nil {
						remaining = append(remaining, container)
					}
				}
				t.AuxContainers = remaining
				if unsettledDeployment(t) {
					t.State = "unknown"
					t.Stage = "清理或恢复结果未确认"
				}
				_ = writeDeploymentJSON(f, &t)
			}
			if t.State == "interrupted" {
				_ = os.RemoveAll(filepath.Join(sourceRoot, t.ID+"-output"))
			}
			m.tasks[t.ID] = &t
		}
	}
	m.cleanup()
	m.cleanupStop = make(chan struct{})
	m.cleanupDone = make(chan struct{})
	ticker := time.NewTicker(time.Hour)
	go func() {
		defer close(m.cleanupDone)
		defer ticker.Stop()
		for {
			select {
			case <-m.cleanupStop:
				return
			case <-ticker.C:
				m.cleanup()
			}
		}
	}()
	return m
}

// Close 停止并等待定期清理，不更改在途部署。
func (m *deploymentManager) Close(ctx context.Context) error {
	m.cleanupOnce.Do(func() { close(m.cleanupStop) })
	if m.service.monitorCancel != nil {
		m.service.monitorCancel()
		select {
		case <-m.service.monitorDone:
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	select {
	case <-m.cleanupDone:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func productionDeploymentManager(s *websiteService, engine deploymentEngine) *deploymentManager {
	limits := defaultDeploymentLimits()
	read := func(key string, current int64) int64 {
		n, e := strconv.ParseInt(os.Getenv(key), 10, 64)
		if e == nil && n > 0 {
			return n
		}
		return current
	}
	limits.ArchiveBytes = read("ELYSIAN_DEPLOY_ARCHIVE_BYTES", limits.ArchiveBytes)
	limits.ExpandedBytes = read("ELYSIAN_DEPLOY_EXPANDED_BYTES", limits.ExpandedBytes)
	limits.Entries = int(read("ELYSIAN_DEPLOY_ENTRIES", int64(limits.Entries)))
	limits.CPUs = read("ELYSIAN_DEPLOY_CPUS", limits.CPUs)
	limits.Memory = read("ELYSIAN_DEPLOY_MEMORY_BYTES", limits.Memory)
	limits.Timeout = time.Duration(read("ELYSIAN_DEPLOY_TIMEOUT_SECONDS", int64(limits.Timeout/time.Second))) * time.Second
	limits.Concurrency = int(read("ELYSIAN_DEPLOY_CONCURRENCY", 1))
	engine.limits = limits
	return newDeploymentManager(s, engine, filepath.Join(paths.StateDir, "website-deployments"), filepath.Join(paths.TmpDir, "website-sources"), filepath.Join(paths.LogsDir, "website-deployments"))
}
func safeDeploymentID(id string) bool { return taskstore.ValidUUIDShape(id) }

func (m *deploymentManager) ledger() taskstore.Dir { return taskstore.Dir(m.root) }

func (m *deploymentManager) publishTaskLocked(id string, t *deploymentTask) error {
	return taskstore.SaveAndPublish(m.ledger(), m.tasks, id, t, writeDeploymentJSON)
}

func writeDeploymentJSON(path string, v any) error {
	return atomicfile.WriteJSON(path, v, atomicfile.JSONOptions{
		WriteOptions: atomicfile.WriteOptions{TempPattern: ".write-*"},
	})
}
func (m *deploymentManager) sourceDir(id string) string {
	return filepath.Join(m.sourceRoot, id, "content")
}
func (m *deploymentManager) saveSource(s *sourceRecord) error {
	return writeDeploymentJSON(filepath.Join(m.sourceRoot, s.ID, "source.json"), s)
}
func (m *deploymentManager) cleanup() {
	m.mu.Lock()
	defer m.mu.Unlock()
	now := time.Now()
	for id, s := range m.sources {
		expiry, _ := time.Parse(time.RFC3339, s.ExpiresAt)
		used := false
		for _, t := range m.tasks {
			if t.SourceID == id && t.State == "awaiting-config" && expiry.Before(now) {
				expired := *t
				expired.State = "failed"
				expired.Stage = "来源保留期已到期"
				expired.Error = "临时来源保留 24 小时，请重新上传或拉取"
				expired.UpdatedAt = now.UTC().Format(time.RFC3339)
				if err := m.publishTaskLocked(t.ID, &expired); err != nil {
					used = true
					continue
				}
				_ = os.RemoveAll(filepath.Join(m.sourceRoot, t.ID+"-output"))
			}
			if t.SourceID == id && activeDeployment(t.State) {
				used = true
			}
		}
		if !used && expiry.Before(now) {
			delete(m.sources, id)
			_ = os.RemoveAll(filepath.Join(m.sourceRoot, id))
		}
	}
	for id, t := range m.tasks {
		m.releaseStagedCertificate(t)
		deadline, _ := taskstore.RetentionDeadline(t.CreatedAt)
		if !activeDeployment(t.State) && t.State != "awaiting-config" && deadline.Before(now) {
			delete(m.tasks, id)
			_ = m.ledger().Remove(id)
			_ = os.Remove(filepath.Join(m.logRoot, id+".log"))
		}
	}
}
func (m *deploymentManager) newSource(kind, mode, name string) (*sourceRecord, error) {
	if mode != "source" && mode != "artifact" {
		return nil, shared.InvalidRequest("请选择源码或已构建产物")
	}
	now := time.Now()
	s := &sourceRecord{ID: newDeploymentID(), Type: kind, Mode: mode, State: "preparing", Name: name, CreatedAt: now.UTC().Format(time.RFC3339), ExpiresAt: now.Add(24 * time.Hour).UTC().Format(time.RFC3339)}
	if err := os.MkdirAll(m.sourceDir(s.ID), 0700); err != nil {
		return nil, err
	}
	m.mu.Lock()
	m.sources[s.ID] = s
	err := m.saveSource(s)
	m.mu.Unlock()
	return s, err
}
func (m *deploymentManager) archive(ctx context.Context, name, mode string, r io.Reader) (sourceRecord, error) {
	s, err := m.newSource("archive", mode, filepath.Base(name))
	if err != nil {
		return sourceRecord{}, err
	}
	f, err := os.CreateTemp(filepath.Join(m.sourceRoot, s.ID), "upload-*")
	if err != nil {
		return sourceRecord{}, err
	}
	filename := f.Name()
	defer os.Remove(filename)
	n, err := io.Copy(f, io.LimitReader(contextReader{ctx, r}, m.engine.limits.ArchiveBytes+1))
	ce := f.Close()
	if err == nil {
		err = ce
	}
	if err == nil && n > m.engine.limits.ArchiveBytes {
		err = shared.TooLarge("压缩包超过上传上限")
	}
	if err == nil {
		err = extractArchive(ctx, filename, m.sourceDir(s.ID), m.engine.limits)
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	if err != nil {
		s.State = "failed"
		s.Error = "上传或解压失败：" + err.Error()
		_ = os.RemoveAll(m.sourceDir(s.ID))
		_ = m.saveSource(s)
		var limit *shared.InvalidRequestError
		if errors.As(err, &limit) {
			return *s, limit
		}
		return *s, shared.InvalidRequest(err.Error())
	}
	report, err := analyzeSource(m.sourceDir(s.ID), mode)
	if err != nil {
		s.State = "failed"
		s.Error = err.Error()
	} else {
		s.Report = &report
		s.State = "ready"
	}
	if e := m.saveSource(s); err == nil {
		err = e
	}
	return *s, err
}
func validateGitURL(raw, ref, token string) error {
	u, e := url.Parse(raw)
	if e != nil || u.Scheme != "https" || u.Hostname() == "" || u.User != nil || u.RawQuery != "" || u.Fragment != "" {
		return shared.InvalidRequest("Git 仅支持不含凭据的 HTTPS 地址")
	}
	if len(raw) > 2048 || len(ref) > 256 || strings.HasPrefix(ref, "-") || strings.ContainsAny(ref, "\x00\n\r") || len(token) > 8192 || strings.ContainsAny(token, "\x00\n\r") {
		return shared.InvalidRequest("Git 地址、引用或令牌无效")
	}
	return nil
}
func (m *deploymentManager) git(raw, ref, token, mode string) (sourceRecord, error) {
	if m.service.deps.dockerDisabled {
		return sourceRecord{}, errDockerUnavailable
	}
	if err := validateGitURL(raw, ref, token); err != nil {
		return sourceRecord{}, err
	}
	s, err := m.newSource("git", mode, strings.TrimSuffix(filepath.Base(raw), ".git"))
	if err != nil {
		return sourceRecord{}, err
	}
	m.mu.Lock()
	s.GitURL = raw
	s.Ref = ref
	ctx, cancel := context.WithTimeout(context.Background(), m.engine.limits.Timeout)
	m.cancel[s.ID] = cancel
	err = m.saveSource(s)
	copy := *s
	m.mu.Unlock()
	if err != nil {
		cancel()
		return copy, err
	}
	go m.prepareGit(ctx, s.ID, raw, ref, token)
	return copy, nil
}
func (m *deploymentManager) prepareGit(ctx context.Context, id, raw, ref, token string) {
	// 令牌只传入 tmpfs；不放在 argv、环境、持久日志或登记。Git 工作区不携带 .git。
	var err error
	var container string
	var commit string
	report, err := m.service.RuntimeCatalog(ctx)
	image := ""
	if err == nil && len(report.Catalog.Go) > 0 {
		image = report.Catalog.Go[0].Image
	}
	if image == "" && err == nil {
		err = errors.New("没有可用的官方 Git 获取环境（Go 构建镜像）")
	}
	if err == nil {
		err = m.engine.pull(ctx, image)
	}
	if err == nil {
		container, err = m.engine.create(ctx, image, []string{"sh", "-c", "sleep " + strconv.FormatInt(int64(m.engine.limits.Timeout/time.Second)+60, 10)}, []string{"GIT_TERMINAL_PROMPT=0", "GIT_CONFIG_NOSYSTEM=1", "GIT_ASKPASS=sh /run/credentials/askpass"}, true)
	}
	defer m.engine.remove(container)
	if container != "" {
		m.mu.Lock()
		if s := m.sources[id]; s != nil {
			s.FetchContainer = container
			s.FetchImage = image
			err = m.saveSource(s)
		}
		m.mu.Unlock()
	}
	if err == nil {
		err = m.engine.put(ctx, container, m.sourceDir(id))
	}
	if err == nil {
		_, err = m.engine.json(ctx, "POST", "/containers/"+container+"/start", nil)
	}
	if err == nil {
		err = m.engine.secret(ctx, container, token)
	}
	if ref == "" {
		ref = "HEAD"
	}
	script := "set -eu; git -c core.hooksPath=/dev/null init /app; cd /app; git remote add origin " + shellQuote(raw) + "; git -c core.hooksPath=/dev/null fetch --no-tags --depth=1 origin " + shellQuote(ref) + "; git -c core.hooksPath=/dev/null checkout --detach FETCH_HEAD; git rev-parse HEAD > .elysian-commit; rm -rf .git"
	diag := &diagnostics{}
	if err == nil {
		err = m.engine.exec(ctx, container, []string{"sh", "-c", script}, diag)
	}
	if err == nil {
		err = m.engine.export(ctx, container, "/app", m.sourceDir(id))
	}
	if err == nil {
		commit = strings.TrimSpace(smallText(filepath.Join(m.sourceDir(id), ".elysian-commit")))
		_ = os.Remove(filepath.Join(m.sourceDir(id), ".elysian-commit"))
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	if c := m.cancel[id]; c != nil {
		c()
		delete(m.cancel, id)
	}
	s := m.sources[id]
	if s != nil {
		s.FetchContainer = ""
	}
	if s == nil {
		return
	}
	if err != nil {
		s.State = "failed"
		s.Error = diag.explain("git", false, err).Error()
		_ = os.RemoveAll(m.sourceDir(id))
	} else {
		r, e := analyzeSource(m.sourceDir(id), s.Mode)
		if e != nil {
			s.State = "failed"
			s.Error = e.Error()
		} else {
			s.State = "ready"
			s.Commit = commit
			s.Report = &r
		}
	}
	_ = m.saveSource(s)
}
func (m *deploymentManager) getSource(id string) (sourceRecord, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	s := m.sources[id]
	if s == nil {
		return sourceRecord{}, shared.NotFound("来源不存在或已过期")
	}
	b, _ := json.Marshal(s)
	var copy sourceRecord
	_ = json.Unmarshal(b, &copy)
	copy.FetchContainer = ""
	return copy, nil
}
func (m *deploymentManager) mutate(id string, fn func(*deploymentTask)) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	t := m.tasks[id]
	if t == nil {
		return errors.New("部署任务不存在")
	}
	b, _ := json.Marshal(t)
	var updated deploymentTask
	_ = json.Unmarshal(b, &updated)
	fn(&updated)
	updated.UpdatedAt = time.Now().UTC().Format(time.RFC3339)
	return m.publishTaskLocked(id, &updated)
}
func (m *deploymentManager) getTask(id string) (deploymentTask, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	t := m.tasks[id]
	if t == nil {
		return deploymentTask{}, shared.NotFound("部署任务不存在")
	}
	b, _ := json.Marshal(t)
	var copy deploymentTask
	_ = json.Unmarshal(b, &copy)
	return copy, nil
}

func (m *deploymentManager) trackAuxContainer(taskID, container string) error {
	return m.mutate(taskID, func(t *deploymentTask) { t.AuxContainers = append(t.AuxContainers, container) })
}

func (m *deploymentManager) removeTaskContainer(taskID, container string) error {
	if err := m.engine.remove(container); err != nil {
		return err
	}
	return m.mutate(taskID, func(t *deploymentTask) {
		if t.BuildContainer == container {
			t.BuildContainer = ""
		}
		remaining := t.AuxContainers[:0]
		for _, existing := range t.AuxContainers {
			if existing != container {
				remaining = append(remaining, existing)
			}
		}
		t.AuxContainers = remaining
	})
}
func (m *deploymentManager) log(id, text string) {
	_ = tasklog.Append(filepath.Join(m.logRoot, id+".log"), text+"\n", 0)
}

// 仅清理本安装标识的一次性容器，覆盖创建容器后尚未落任务检查点的重启窗口。
func (m *deploymentManager) cleanupContainers() {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	filters, _ := json.Marshal(map[string][]string{"label": {"elysian.website.deployment-owner=" + m.engine.owner}})
	response, err := m.engine.transport.Request(ctx, seam.EngineRequest{Method: "GET", Path: "/containers/json", Query: url.Values{"all": {"true"}, "filters": {string(filters)}}})
	if err != nil || response.Status != 200 {
		return
	}
	var containers []struct {
		ID     string            `json:"Id"`
		Labels map[string]string `json:"Labels"`
	}
	if json.Unmarshal(response.Body, &containers) != nil {
		return
	}
	for _, container := range containers {
		if containerIDPattern.MatchString(container.ID) && container.Labels["elysian.website.deployment-owner"] == m.engine.owner && (container.Labels["elysian.website.build"] == "true" || container.Labels["elysian.website.probe"] == "true") {
			m.engine.remove(container.ID)
		}
	}
}

// reportTasks 只给响应副本补状态，不迁移或改写持久化历史任务。
func (m *deploymentManager) reportTasks(ctx context.Context, tasks []deploymentTask) ([]deploymentTask, error) {
	projects, err := m.service.deps.registry.List(ctx)
	if err != nil {
		return nil, err
	}
	present := map[string]bool{}
	for _, row := range projects {
		present[row.ID] = true
	}
	for i := range tasks {
		task := &tasks[i]
		if task.ProjectID != "" && present[task.ProjectID] {
			task.ProjectStatus = "present"
		} else if task.State == "unknown" {
			task.ProjectStatus = "not-created"
		} else if task.ProjectID != "" && (task.Release != nil || task.Previous != nil || task.Input.ProjectID != "" || task.State == "succeeded") {
			task.ProjectStatus = "deleted"
		} else {
			task.ProjectStatus = "not-created"
		}
		*task = deploymentResponse(*task)
	}
	return tasks, nil
}

// 仅首次部署独占暂存证书。结果尚未核实时保留证书供恢复，不清理已有项目引用。
func (m *deploymentManager) releaseStagedCertificate(t *deploymentTask) {
	if t.StagedCertificate == nil || t.Input.ProjectID != "" || t.Release != nil || unsettledDeployment(*t) || (t.State != "failed" && t.State != "cancelled" && t.State != "interrupted") {
		return
	}
	ctx := context.Background()
	rows, err := m.service.deps.registry.List(ctx)
	if err != nil {
		return
	}
	for _, row := range rows {
		if row.Certificate != nil && row.Certificate.Ref == t.StagedCertificate.Ref {
			return
		}
	}
	if m.service.deps.certificates.Remove(ctx, t.StagedCertificate.Ref) == nil {
		cleared := *t
		cleared.StagedCertificate = nil
		_ = m.publishTaskLocked(t.ID, &cleared)
	}
}
