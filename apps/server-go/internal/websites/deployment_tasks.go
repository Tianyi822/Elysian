package websites

import (
	"archive/tar"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"time"

	"elysian/server/internal/shared"
	"elysian/server/internal/tasklog"
)

func (m *deploymentManager) submit(ctx context.Context, in deploymentInput) (deploymentTask, error) {
	if !safeDeploymentID(in.RequestID) {
		return deploymentTask{}, shared.InvalidRequest("请求标识无效")
	}
	// 在填充默认值或移除 PEM 字段之前，先对调用方完整输入做哈希。
	// 该摘要允许精确重试，而无需持久化证书材料。
	rawInput, err := json.Marshal(in)
	if err != nil {
		return deploymentTask{}, shared.InvalidRequest("部署请求格式无效")
	}
	hash := sha256.Sum256(rawInput)
	requestDigest := hex.EncodeToString(hash[:])
	m.mu.Lock()
	for _, t := range m.tasks {
		if t.Input.RequestID == in.RequestID {
			if t.RequestDigest == "" || t.RequestDigest != requestDigest {
				m.mu.Unlock()
				return deploymentTask{}, shared.InvalidRequest("请求标识已用于其他部署")
			}
			copy := *t
			m.mu.Unlock()
			return copy, nil
		}
	}
	for _, t := range m.tasks {
		if conflictsWithDeployment(t, in.ProjectID, in.Name) {
			m.mu.Unlock()
			return deploymentTask{}, shared.Conflict("项目已有未结束的部署任务")
		}
	}
	m.mu.Unlock()
	src, err := m.getSource(in.SourceID)
	if err != nil {
		return deploymentTask{}, err
	}
	if src.State != "ready" {
		return deploymentTask{}, shared.InvalidRequest("来源尚未准备完成")
	}
	c, build, runtime, err := m.validateConfig(ctx, src, in.Config)
	if err != nil {
		return deploymentTask{}, shared.InvalidRequest(err.Error())
	}
	if in.Config.ToolVersion == "" {
		in.Config.ToolVersion = c.ToolVersion
		if in.Config.ToolVersion == "" {
			in.Config.ToolVersion = map[string]string{"maven": "3.9.11", "gradle": "8.14.3", "pnpm": "10.17.1", "yarn": "1.22.22", "bun": "1.2.22", "uv": "0.8.22", "poetry": "2.2.1"}[c.Tool]
		}
	}
	if m.service.deps.dockerDisabled && (build != "" || runtime != "") {
		return deploymentTask{}, errDockerUnavailable
	}
	if in.Config.Target == "static" {
		in.Config.Command = ""
		in.Config.RuntimeVersion = ""
	}
	if !isValidWebsiteProjectName(in.Name) || (in.ProjectID == "" && !(in.Config.Target == "static" && in.Access.Mode == "domain") && (in.Port < 1 || in.Port > 65535)) {
		return deploymentTask{}, shared.InvalidRequest("项目名称或端口无效")
	}
	if in.Access.Mode != "direct" && in.Access.Mode != "domain" {
		return deploymentTask{}, shared.InvalidRequest("访问方式无效")
	}
	var certificate *WebsiteCertificateRef
	accepted := false
	defer func() {
		if !accepted && in.ProjectID == "" && certificate != nil {
			_ = m.service.deps.certificates.Remove(context.WithoutCancel(ctx), certificate.Ref)
		}
	}()
	if in.ProjectID != "" {
		row, err := m.service.record(ctx, in.ProjectID)
		if err != nil {
			return deploymentTask{}, err
		}
		if err = checkTarget(row, in.Config.Target); err != nil {
			return deploymentTask{}, err
		}
		if !acceptsSource(row, c, src.Mode) {
			return deploymentTask{}, shared.InvalidRequest("重新部署的项目类型必须与原项目一致")
		}
		if row.Name != in.Name || row.Port != in.Port {
			return deploymentTask{}, shared.InvalidRequest("重新部署保持项目名称与端口，请通过访问设置修改配置")
		}
		if in.Config.Target == "service" && in.Config.HealthCheck == nil && row.CurrentRelease != nil {
			in.Config.HealthCheck = row.CurrentRelease.HealthCheck
		}
		in.Access = accessInput{Mode: row.AccessMode}
		if row.Domain != nil {
			in.Access.Domain = *row.Domain
		}
		certificate = row.Certificate
	} else if in.Access.Mode == "domain" {
		if !isValidWebsiteDomain(in.Access.Domain) {
			return deploymentTask{}, shared.InvalidRequest("域名无效")
		}
		in.Access.Domain = strings.ToLower(strings.TrimSpace(in.Access.Domain))
		if in.Config.Target == "static" {
			in.Port = 0
		}
		if in.Access.CertificatePEM == nil || in.Access.PrivateKeyPEM == nil {
			return deploymentTask{}, shared.InvalidRequest("域名访问需要公开 CA 证书链与私钥")
		}
		material := CertificateMaterial{CertificatePEM: *in.Access.CertificatePEM, PrivateKeyPEM: *in.Access.PrivateKeyPEM}
		metadata, err := ValidateWebsiteCertificate(material, in.Access.Domain, m.service.deps.trustedRoots, time.Now())
		if err != nil {
			return deploymentTask{}, err
		}
		if _, err := m.service.deps.caddy.CurrentConfig(ctx); err != nil {
			return deploymentTask{}, err
		}
		ref, err := m.service.deps.certificates.Save(ctx, material)
		if err != nil {
			return deploymentTask{}, err
		}
		certificate = &WebsiteCertificateRef{Ref: ref, Issuer: metadata.Issuer, NotAfter: metadata.NotAfter, Fingerprint256: metadata.Fingerprint256}
	}
	// PEM 先收口到专用证书存储，任务登记只保留引用。
	in.Access.CertificatePEM = nil
	in.Access.PrivateKeyPEM = nil
	id := newDeploymentID()
	now := time.Now().UTC().Format(time.RFC3339)
	t := deploymentTask{RequestDigest: requestDigest, Port: in.Port, ID: id, SourceID: src.ID, ProjectID: in.ProjectID, Name: in.Name, State: "queued", Stage: "等待构建资源", CreatedAt: now, UpdatedAt: now, Config: in.Config, BuildImage: build, RuntimeImage: runtime, TestResult: "pending", Input: in, StagedCertificate: certificate}
	if src.Mode == "artifact" || in.Config.SkipTests || (in.Config.TestSteps != nil && len(*in.Config.TestSteps) == 0) {
		t.TestResult = "skipped"
	} else if len(c.TestSteps) == 0 && in.Config.TestSteps == nil {
		t.TestResult = "absent"
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	for _, existing := range m.tasks {
		if existing.Input.RequestID == in.RequestID {
			if existing.RequestDigest == "" || existing.RequestDigest != requestDigest {
				return deploymentTask{}, shared.InvalidRequest("请求标识已用于其他部署")
			}
			return *existing, nil
		}
		if conflictsWithDeployment(existing, in.ProjectID, in.Name) {
			return deploymentTask{}, shared.Conflict("项目已有部署任务")
		}
	}
	if err = m.publishTaskLocked(id, &t); err != nil {
		return deploymentTask{}, err
	}
	accepted = true
	ctx, cancel := context.WithCancel(context.Background())
	m.cancel[id] = cancel
	go m.execute(ctx, id, false)
	return t, nil
}

func (m *deploymentManager) taskForResume(taskID string) (deploymentTask, error) {
	task, err := m.getTask(taskID)
	if err != nil {
		return deploymentTask{}, err
	}
	if task.State != "awaiting-config" || unsettledDeployment(task) {
		return deploymentTask{}, shared.Conflict("任务没有等待补充配置")
	}
	return task, nil
}

// resume 让等待补充配置的原任务按补充后的产物、入口与启动命令继续发布。
// 网页与 Agent 共用这一份校验：构建结果不重做，只允许改动续跑所需的字段。
func (m *deploymentManager) resume(task deploymentTask, cfg buildConfig) (deploymentTask, error) {
	taskID := task.ID
	allowed := task.Config
	allowed.Artifact = cfg.Artifact
	if allowed.Target == "service" {
		allowed.Entry, allowed.Command = cfg.Entry, cfg.Command
	}
	if !reflect.DeepEqual(cfg, allowed) {
		return deploymentTask{}, shared.InvalidRequest("构建已完成，仅可补充入口、产物和启动命令")
	}
	if cfg.Artifact == "" {
		return deploymentTask{}, shared.InvalidRequest("请填写部署产物路径")
	}
	src, err := m.getSource(task.SourceID)
	if err != nil {
		return deploymentTask{}, err
	}
	c, err := candidateFor(src, cfg.CandidateID)
	if err == nil {
		err = validateDeploymentOptions(src, c, cfg)
	}
	if err != nil {
		return deploymentTask{}, shared.InvalidRequest(err.Error())
	}
	m.mu.Lock()
	t := m.tasks[taskID]
	if t == nil || t.State != "awaiting-config" || unsettledDeployment(*t) ||
		t.Input.RequestID != task.Input.RequestID || t.SourceID != task.SourceID || !reflect.DeepEqual(t.Config, task.Config) {
		m.mu.Unlock()
		return deploymentTask{}, shared.Conflict("任务已经继续执行")
	}
	expiry, _ := time.Parse(time.RFC3339, src.ExpiresAt)
	if !expiry.After(time.Now()) || !exists(filepath.Join(m.sourceRoot, taskID+"-output", ".ready")) {
		m.mu.Unlock()
		m.cleanup()
		return deploymentTask{}, shared.Conflict("来源已过期或已构建工作区丢失，请取消原任务并重新部署")
	}
	updated := *t
	updated.Config = cfg
	updated.Input.Config = cfg
	updated.State = "queued"
	updated.Stage = "等待继续发布"
	updated.Artifacts = nil
	updated.SuggestedCommand = ""
	updated.Error = ""
	updated.UpdatedAt = time.Now().UTC().Format(time.RFC3339)
	if err = m.publishTaskLocked(taskID, &updated); err != nil {
		m.mu.Unlock()
		return deploymentTask{}, err
	}
	ctx, cancel := context.WithCancel(context.Background())
	m.cancel[taskID] = cancel
	m.mu.Unlock()
	go m.execute(ctx, taskID, true)
	return updated, nil
}

func (m *deploymentManager) execute(parent context.Context, id string, resume bool) {
	var finish func(*deploymentTask)
	defer func() { m.finishExecution(id, finish, parent.Err() != nil) }()
	select {
	case m.workers <- struct{}{}:
	case <-parent.Done():
		m.fail(id, parent.Err(), true)
		_ = os.RemoveAll(filepath.Join(m.sourceRoot, id+"-output"))
		return
	}
	defer func() { <-m.workers }()
	ctx, cancel := context.WithTimeout(parent, m.engine.limits.Timeout)
	defer cancel()
	t, err := m.getTask(id)
	if err != nil {
		return
	}
	key := t.ProjectID
	if key == "" {
		key = "deployment-name:" + t.Name
	}
	if !m.service.inProgress.acquire(key) {
		m.fail(id, errors.New("项目正在执行其他操作"), false)
		return
	}
	defer m.service.inProgress.remove(key)
	src, err := m.getSource(t.SourceID)
	if err != nil {
		m.fail(id, err, false)
		return
	}
	c, err := candidateFor(src, t.Config.CandidateID)
	if err != nil {
		m.fail(id, err, false)
		return
	}
	workspace := filepath.Join(m.sourceRoot, id+"-output")
	keepWorkspace := false
	defer func() {
		if !keepWorkspace {
			_ = os.RemoveAll(workspace)
		}
	}()
	if !exists(filepath.Join(workspace, ".ready")) {
		if resume {
			m.fail(id, errors.New("已构建工作区丢失，请重新部署"), false)
			return
		}
		if src.Mode == "artifact" || c.Kind == KindHTML {
			err = copyDeploymentTree(ctx, filepath.Join(m.sourceDir(src.ID), c.Directory), filepath.Join(workspace, "app"))
			m.log(id, "已构建产物或静态目录：跳过测试与构建")
			if err == nil {
				err = m.mutate(id, func(t *deploymentTask) {
					for _, name := range []string{"安装依赖", "测试", "构建"} {
						t.Phases = append(t.Phases, deploymentPhase{Name: name, Result: "skipped"})
					}
				})
			}
		} else {
			_ = m.mutate(id, func(t *deploymentTask) { t.State = "building"; t.Stage = "准备精确版本构建镜像" })
			if err = m.timed(id, "准备构建镜像", func() error { return m.engine.pull(ctx, t.BuildImage) }); err == nil {
				arch := "amd64"
				info, e := m.engine.json(ctx, "GET", "/info", nil)
				if e != nil {
					err = e
				} else {
					a, _ := info["Architecture"].(string)
					switch a {
					case "aarch64", "arm64":
						arch = "arm64"
					case "x86_64", "amd64":
					default:
						err = errors.New("部署机器架构暂不支持：" + a)
					}
				}
				plan := planBuild(c, t.Config, arch)
				if err == nil {
					var container string
					container, err = m.engine.create(ctx, t.BuildImage, []string{"sleep", strconv.Itoa(int(m.engine.limits.Timeout/time.Second) + 60)}, nil, false)
					if err == nil {
						err = m.mutate(id, func(t *deploymentTask) { t.BuildContainer = container; t.Stage = "安装依赖、测试与构建" })
						if err == nil {
							err = m.engine.put(ctx, container, filepath.Join(m.sourceDir(src.ID), c.Directory))
						}
						if err == nil {
							err = m.stageTool(ctx, c, container, id, t.Config)
						}
						if err == nil {
							f, e := tasklog.OpenAppend(filepath.Join(m.logRoot, id+".log"))
							if e != nil {
								err = e
							} else {
								err = m.runBuild(ctx, id, container, c, plan, f)
								_ = f.Close()
							}
						}
						if err == nil {
							err = m.exportBuild(ctx, container, filepath.Join(workspace, "app"))
						}
						if cleanupErr := m.removeTaskContainer(id, container); cleanupErr != nil {
							err = errors.Join(err, cleanupErr)
						}
					}
				}
			}
		}
		if err != nil {
			m.fail(id, err, ctx.Err() == context.Canceled)
			return
		}
		if err = os.WriteFile(filepath.Join(workspace, ".ready"), []byte("ready"), 0600); err != nil {
			m.fail(id, err, false)
			return
		}
	}
	_ = m.mutate(id, func(t *deploymentTask) {
		if t.TestResult == "pending" {
			t.TestResult = "unknown"
		}
		t.Stage = "校验部署产物"
	})
	pattern := planBuild(c, t.Config, "amd64").artifact
	if t.Config.Target == "static" && t.Config.Artifact == "" && src.Mode == "artifact" {
		pattern = "."
	}
	app := filepath.Join(workspace, "app")
	selection := time.Now()
	artifacts, err := findDeploymentArtifacts(app, pattern, t.Config.Target, t.Config.Artifact == "")
	if err != nil {
		m.fail(id, err, false)
		return
	}
	phase := deploymentPhase{Name: "校验部署产物", Result: "passed", DurationMS: time.Since(selection).Milliseconds()}
	if len(artifacts) != 1 {
		phase.Result = "awaiting-config"
		phase.Name = "校验部署产物（匹配 " + strconv.Itoa(len(artifacts)) + " 项）"
	}
	if err = m.mutate(id, func(t *deploymentTask) { t.Phases = append(t.Phases, phase) }); err != nil {
		m.fail(id, err, false)
		return
	}
	if len(artifacts) != 1 {
		keepWorkspace = true
		finish = func(t *deploymentTask) {
			t.State = "awaiting-config"
			t.Stage = "请选择唯一部署产物"
			if len(artifacts) == 0 {
				t.Stage = "未找到有效产物，请填写工作区内的产物路径"
				if t.Config.Target == "static" {
					t.Stage = "未找到有效静态目录，请确认目录内包含 index.html"
					if t.Config.Artifact != "" {
						t.Stage = "未找到指定的部署目录 " + t.Config.Artifact + "，或该目录缺少 index.html。请更正路径后继续部署"
					}
				}
			}
			t.Artifacts = artifacts
		}
		return
	}
	suggestion, err := suggestArtifactCommand(app, artifacts[0], c, t.Config)
	if err != nil {
		m.fail(id, err, false)
		return
	}
	if t.Config.Target == "service" && (t.Config.Command == "" || (c.Kind == KindJava && c.SuggestedCommand == "" && t.Config.Artifact == "")) {
		keepWorkspace = true
		finish = func(t *deploymentTask) {
			t.State = "awaiting-config"
			t.Stage = "确认产物与启动命令"
			t.Artifacts = artifacts
			t.SuggestedCommand = suggestion
		}
		return
	}
	if err = m.prepareImages(ctx, id, t.RuntimeImage); err != nil {
		m.fail(id, err, ctx.Err() == context.Canceled)
		return
	}
	err = m.publish(ctx, id, app, artifacts[0], c)
	if err != nil {
		m.fail(id, err, ctx.Err() == context.Canceled)
		return
	}

	finish = finishSuccessfulRelease
}
func (m *deploymentManager) exportBuild(ctx context.Context, container, dest string) error {
	// 宿主解包始终拒绝链接与特殊文件。
	tmp, err := os.MkdirTemp(m.sourceRoot, "export-*")
	if err != nil {
		return err
	}
	defer os.RemoveAll(tmp)
	if err = m.engine.export(ctx, container, "/app/.elysian-export", tmp); err != nil {
		return err
	}
	f, err := os.Open(filepath.Join(tmp, "app.tar"))
	if err != nil {
		return err
	}
	defer f.Close()
	if err = os.MkdirAll(dest, 0755); err != nil {
		return err
	}
	b := extractBudget{limits: m.engine.limits}
	return extractTar(ctx, tar.NewReader(f), dest, &b, "")
}
func (m *deploymentManager) fail(id string, err error, cancelled bool) {
	state := "failed"
	if cancelled {
		state = "cancelled"
	}
	_ = m.mutate(id, func(t *deploymentTask) {
		t.State = state
		if unsettledDeployment(*t) {
			t.State = "unknown"
		}
		t.Error = err.Error()
		t.Stage = "部署停止"
		if t.State == "cancelled" {
			t.Stage, t.Error = "已取消", ""
		}
		if t.State == "unknown" {
			t.Stage = "清理或恢复结果未确认"
		}
		if t.TestResult == "pending" {
			t.TestResult = "unknown"
		}
	})
	m.log(id, "任务停止："+err.Error())
}
func validateArtifactPattern(pattern string) error {
	if _, err := archivePath("/app", pattern); err != nil || strings.TrimSpace(pattern) != pattern {
		return errors.New("产物必须是工作区内的相对路径")
	}
	for _, part := range strings.Split(pattern, "/") {
		if _, err := filepath.Match(part, ""); err != nil || part == ".." {
			return errors.New("产物路径模式无效")
		}
	}
	return nil
}

func findDeploymentArtifacts(root, pattern, target string, automatic bool) ([]string, error) {
	if pattern == "" {
		if target == "static" {
			pattern = "*"
		} else {
			pattern = "."
		}
	}
	if err := validateArtifactPattern(pattern); err != nil {
		return nil, err
	}
	matches, err := filepath.Glob(filepath.Join(root, pattern))
	if err != nil {
		return nil, errors.New("产物路径模式无效")
	}
	// HTML / 静态成品默认根目录与子目录同时参与选择。Node 源码的
	// 根 index.html 通常是构建输入，只有用户明确选择 "." 才可发布。
	if automatic && target == "static" && pattern == "." {
		children, e := filepath.Glob(filepath.Join(root, "*"))
		if e != nil {
			return nil, e
		}
		matches = append(matches, children...)
	}
	out := []string{}
	for _, p := range matches {
		info, e := os.Stat(p)
		if e != nil {
			continue
		}
		rel, _ := filepath.Rel(root, p)
		if target == "static" {
			if !info.IsDir() || !exists(filepath.Join(p, "index.html")) {
				continue
			}
		}
		if strings.HasSuffix(p, "-sources.jar") || strings.HasSuffix(p, "-javadoc.jar") || strings.HasSuffix(p, ".original") {
			continue
		}
		out = append(out, filepath.ToSlash(rel))
	}
	return out, nil
}
func suggestArtifactCommand(root, artifact string, c projectCandidate, cfg buildConfig) (string, error) {
	if cfg.Target == "static" {
		return "", nil
	}
	if c.Kind != KindJava {
		return c.SuggestedCommand, nil
	}
	path := filepath.Join(root, artifact)
	if strings.HasSuffix(artifact, ".jar") {
		if required := jarRequiredVersion(path); required > versionMajor(cfg.RuntimeVersion) {
			return "", errors.New("构建产物的 Java 字节码版本高于所选 JRE，请调整运行版本后重新部署")
		}
		main, err := jarMainClass(path)
		if err != nil {
			return "", errors.New("JAR 产物损坏")
		}
		if main != "" {
			if hasDirectory(filepath.Join(filepath.Dir(path), "dependencies")) || hasDirectory(filepath.Join(root, "lib")) {
				return "java -cp '/app/app.jar:/app/lib/*' " + main, nil
			}
			return "java -jar /app/app.jar", nil
		}
		entry := cfg.Entry
		if entry == "" && len(c.Entries) == 1 {
			entry = c.Entries[0]
		}
		if entry == "" {
			return "", nil
		}
		return "java -cp '/app/app.jar:/app/lib/*' " + entry, nil
	}
	bins, _ := filepath.Glob(filepath.Join(path, "bin", "*"))
	if len(bins) == 1 {
		return "/app/bin/" + filepath.Base(bins[0]), nil
	}
	return "", nil
}
