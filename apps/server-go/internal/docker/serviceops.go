package docker

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"sort"
	"strings"
	"sync"
	"time"

	"elysian/server/internal/contract"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

// 容器动作 / 创建 / 拉取 / 删除（dockerService.ts runAction / runRemove / create /
// pull / removeImage 逐字移植）。

// tryLockAction 按请求 id 记账加锁：同 id 已有动作在途 → 409「该容器正在执行其他操作」。
func (s *dockerService) tryLockAction(id string) (func(), error) {
	s.actionMu.Lock()
	defer s.actionMu.Unlock()
	if _, busy := s.actionLocks[id]; busy {
		return nil, shared.Conflict(actionBusyMessage)
	}
	s.actionLocks[id] = struct{}{}
	var once sync.Once
	return func() {
		once.Do(func() {
			s.actionMu.Lock()
			delete(s.actionLocks, id)
			s.actionMu.Unlock()
		})
	}, nil
}

// Action start/stop/restart：inspect 自检 → paused 拦截 →（restart 先推 restarting
// 事件，必须在 Engine 动作之前）→ Engine 动作（304 视为成功）→ inspect 回读。
func (s *dockerService) Action(ctx context.Context, id, action string) (contract.Container, error) {
	return s.actionWithGuard(ctx, id, action, nil)
}

func (s *dockerService) actionWithGuard(ctx context.Context, id, action string, guard seam.ContainerOperationGuard) (contract.Container, error) {
	release, err := s.tryLockAction(id)
	if err != nil {
		return contract.Container{}, err
	}
	defer release()

	// 自我保护以 inspect 解析出的完整 Id 为准：容器名、前缀等寻址形态解析后
	// 都归一到同一 Id，按名寻址不再绕过守卫。
	preInspect, err := s.inspectContainerByID(ctx, id, actionTimeout)
	if err != nil {
		return contract.Container{}, err
	}
	targetID, releaseCanonical, err := s.lockMutationTarget(ctx, id, preInspect, guard)
	if err != nil {
		return contract.Container{}, err
	}
	defer releaseCanonical()
	if (action == "stop" || action == "restart") && selfInspectCheck(preInspect, s.deps.selfContainerID) {
		return contract.Container{}, &shared.InvalidRequestError{Status: http.StatusBadRequest, Message: actionSelfMessage}
	}
	if isPausedInspect(preInspect) {
		return contract.Container{}, shared.Conflict(actionPausedMessage)
	}

	if action == "restart" && s.deps.onRestarting != nil {
		s.deps.onRestarting(targetID)
	}

	status, _, err := s.postAction(ctx, targetID, action)
	if err != nil {
		return contract.Container{}, err
	}
	if status == http.StatusNotFound {
		return contract.Container{}, shared.NotFound(containerNotFoundMessage)
	}
	if !actionAccepted(status) {
		return contract.Container{}, fmt.Errorf("容器%s失败（HTTP %d）", action, status)
	}
	postInspect, err := s.inspectContainerByID(ctx, targetID, actionTimeout)
	if err != nil {
		return contract.Container{}, err
	}
	return mapContainer(postInspect)
}

func actionAccepted(status int) bool {
	return status == http.StatusOK || status == http.StatusNoContent || status == http.StatusNotModified
}

func (s *dockerService) postAction(ctx context.Context, targetID, action string) (int, any, error) {
	var query url.Values
	actionPath := "/containers/" + encodeEngineID(targetID) + "/" + action
	if action == "stop" {
		query = url.Values{"t": {"10"}}
	}
	return s.engineJSON(ctx, http.MethodPost, actionPath, query, nil, actionTimeout)
}

func (s *dockerService) beginDatabaseMutation(ctx context.Context, id, name string) (func(), error) {
	if s.databaseMutation == nil {
		return func() {}, nil
	}
	return s.databaseMutation(ctx, id, name)
}

// lockMutationTarget uses the real ID for the operation ledger and shares the
// update worker's lock even when the HTTP caller addressed a container by name.
func (s *dockerService) lockMutationTarget(ctx context.Context, requested string, value any, guard seam.ContainerOperationGuard) (string, func(), error) {
	release := func() {}
	if guard == nil {
		return requested, release, nil
	}
	id, err := requireID(value, "容器")
	if err != nil {
		return "", nil, err
	}
	if agentOperationIDPattern.MatchString(requested) && requested != id {
		return "", nil, shared.InvalidRequest("容器详情与请求 ID 不匹配")
	}
	row, _ := asRecord(value)
	name := strings.TrimPrefix(agentText(row, "Name"), "/")
	if id != requested {
		release, err = s.tryLockAction(id)
		if err != nil {
			return "", nil, err
		}
	}
	releaseDatabase, err := s.beginDatabaseMutation(ctx, id, name)
	if err != nil {
		release()
		return "", nil, err
	}
	if err := guard(ctx, id, name, ""); err != nil {
		releaseDatabase()
		release()
		return "", nil, err
	}
	return id, func() { releaseDatabase(); release() }, nil
}

// containerRemovalProtection 与 Docker 页展示共用归属保护，不暴露原始标签。
func containerRemovalProtection(inspect any, selfID string) (int, string) {
	if selfInspectCheck(inspect, selfID) {
		return http.StatusBadRequest, actionSelfMessage
	}
	if record, ok := asRecord(inspect); ok {
		if config, ok := asRecord(mustGet(record, "Config")); ok {
			if labels, ok := asRecord(mustGet(config, "Labels")); ok {
				switch {
				case mustGet(labels, labelDatabase) == labelTrueValue:
					return http.StatusConflict, "受管数据库请在 Docker 页使用“删除容器及数据”"
				case mustGet(labels, "elysian.website") == labelTrueValue:
					return http.StatusConflict, "网站容器须在网站页处理"
				}
			}
		}
	}
	return 0, ""
}

func containerRemovalStateConflict(inspect any) string {
	record, ok := asRecord(inspect)
	if !ok {
		return "容器未处于可删除的停止状态"
	}
	state, ok := asRecord(mustGet(record, "State"))
	if ok {
		status, _ := asString(mustGet(state, "Status"))
		if status == "running" || status == "paused" || status == "restarting" ||
			mustGet(state, "Running") == true || mustGet(state, "Paused") == true || mustGet(state, "Restarting") == true {
			return containerRunningRemoveMessage
		}
		switch status {
		case "created", "exited", "dead":
			return ""
		}
	}
	return "容器未处于可删除的停止状态"
}

// RemoveContainer 删除前重查归属和状态；引擎无 force 的 DELETE 保护检查后的启动竞争。
func (s *dockerService) RemoveContainer(ctx context.Context, id string) error {
	return s.removeWithGuard(ctx, id, nil)
}

func (s *dockerService) removeWithGuard(ctx context.Context, id string, guard seam.ContainerOperationGuard) error {
	release, err := s.tryLockAction(id)
	if err != nil {
		return err
	}
	defer release()

	inspect, err := s.inspectContainerByID(ctx, id, actionTimeout)
	if err != nil {
		return err
	}
	_, releaseCanonical, err := s.lockMutationTarget(ctx, id, inspect, guard)
	if err != nil {
		return err
	}
	defer releaseCanonical()
	if status, reason := containerRemovalProtection(inspect, s.deps.selfContainerID); reason != "" {
		return &shared.InvalidRequestError{Status: status, Message: reason}
	}
	if reason := containerRemovalStateConflict(inspect); reason != "" {
		return shared.Conflict(reason)
	}
	targetID, err := requireID(inspect, "容器")
	if err != nil {
		return err
	}
	if s.webDatabases != nil {
		if err := s.webDatabases.CheckGenericRemoval(ctx, targetID); err != nil {
			return err
		}
	}
	status, value, err := s.engineJSON(ctx, http.MethodDelete, "/containers/"+encodeEngineID(targetID), nil, nil, actionTimeout)
	if err != nil {
		return err
	}
	if status == http.StatusNotFound {
		return shared.NotFound(containerNotFoundMessage)
	}
	if status == http.StatusConflict {
		return shared.Conflict(containerRunningRemoveMessage)
	}
	if status != http.StatusOK && status != http.StatusNoContent {
		return fmt.Errorf("容器删除失败（HTTP %d）：%s", status, engineErrorMessage(value, "未知错误"))
	}
	s.reconcileFirewallAfterRemoval(ctx)
	return nil
}

func (s *dockerService) reconcileFirewallAfterRemoval(ctx context.Context) {
	if s.deps.containerFirewall != nil {
		cleanupCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 5*time.Second)
		defer cancel()
		// The runtime also reconciles after external deletions and transient failures.
		_ = s.deps.containerFirewall.Reconcile(cleanupCtx)
	}
}

func (s *dockerService) removeDatabaseData(ctx context.Context, id, volumeName string) error {
	if !agentOperationIDPattern.MatchString(id) || id == s.deps.selfContainerID {
		return shared.InvalidRequest("数据库数据清理需要有效的完整容器 ID")
	}
	if s.webDatabases == nil {
		return shared.Unavailable("数据库容器管理不可用")
	}
	release, err := s.tryLockAction(id)
	if err != nil {
		return err
	}
	defer release()
	if _, err := seam.PanelAction(ctx, "database_instance_delete", map[string]any{"id": id, "volumeName": volumeName}, func() (bool, error) { return true, s.webDatabases.RemoveStoppedInstance(ctx, id, volumeName) }); err != nil {
		return err
	}
	s.reconcileFirewallAfterRemoval(ctx)
	return nil
}

// Create 创建并启动容器：全局串行 → 并发列表 → buildCreateSpec → 逐级 mkdir →
// create → start（失败撤销，撤销也失败时附容器 ID）→ inspect。
func (s *dockerService) Create(ctx context.Context, body any) (contract.ContainerCreateResult, error) {
	s.createMu.Lock()
	defer s.createMu.Unlock()

	spec, err := s.prepareCreate(ctx, body)
	if err != nil {
		return contract.ContainerCreateResult{}, err
	}
	release, err := s.beginDatabaseMutation(ctx, "", spec.name)
	if err != nil {
		return contract.ContainerCreateResult{}, err
	}
	defer release()

	return s.executeCreate(ctx, spec)
}

func (s *dockerService) prepareCreate(ctx context.Context, body any) (buildCreateSpecResult, error) {
	containersValues, err := s.listWithInspect(ctx, "/containers/json", url.Values{"all": {"1"}},
		func(id string) string { return "/containers/" + encodeEngineID(id) + "/json" },
		"容器",
		func(_, inspect any) (any, error) { return mapContainer(inspect) })
	if err != nil {
		return buildCreateSpecResult{}, err
	}
	images, err := s.imagesFromList(ctx)
	if err != nil {
		return buildCreateSpecResult{}, err
	}

	containers := make([]containerBrief, 0, len(containersValues))
	for _, value := range containersValues {
		container, ok := value.(contract.Container)
		if !ok {
			return buildCreateSpecResult{}, errors.New("容器详情格式无效：根对象必须是对象")
		}
		brief := containerBrief{name: container.Name}
		for _, port := range container.Ports {
			brief.ports = append(brief.ports, portBrief{hostPort: port.HostPort, protocol: port.Protocol, hostIP: port.HostIP})
		}
		containers = append(containers, brief)
	}
	imageBriefs := make([]imageBrief, 0, len(images))
	for _, image := range images {
		imageBriefs = append(imageBriefs, imageBrief{id: image.ID, name: image.Name})
	}

	return buildCreateSpec(buildCreateSpecInput{
		body:          body,
		images:        imageBriefs,
		containers:    containers,
		mountRoot:     s.deps.mountRoot,
		reservedPorts: s.deps.reservedPorts,
		realpath:      s.deps.realpath,
	})
}

// The returned status distinguishes a rejected create from a lost response.
func (s *dockerService) createFromSpec(ctx context.Context, name string, body []byte) (string, int, error) {
	status, value, err := s.engineJSON(ctx, http.MethodPost, "/containers/create", url.Values{"name": {name}}, body, actionTimeout)
	if err != nil {
		return "", status, err
	}
	if status < 200 || status >= 300 {
		return "", status, fmt.Errorf("创建容器失败（HTTP %d）：%s", status, engineErrorMessage(value, "未知错误"))
	}
	id, err := requireCreateID(value)
	return id, status, err
}

func (s *dockerService) executeCreate(ctx context.Context, spec buildCreateSpecResult) (contract.ContainerCreateResult, error) {
	for _, dir := range spec.mkdirPaths {
		if err := s.deps.mkdir(dir, 0o755); err != nil {
			return contract.ContainerCreateResult{}, err
		}
	}

	containerID, _, err := s.createFromSpec(ctx, spec.name, spec.createBody)
	if err != nil {
		return contract.ContainerCreateResult{}, err
	}

	startStatus, startValue, err := s.postAction(ctx, containerID, "start")
	if err != nil {
		return contract.ContainerCreateResult{}, err
	}
	if !actionAccepted(startStatus) {
		reason := engineErrorMessage(startValue, fmt.Sprintf("HTTP %d", startStatus))
		deleteStatus, _, deleteErr := s.engineJSON(ctx, http.MethodDelete, "/containers/"+encodeEngineID(containerID), nil, nil, actionTimeout)
		deleted := deleteErr == nil && (deleteStatus == http.StatusOK || deleteStatus == http.StatusNoContent || deleteStatus == http.StatusNotFound)
		message := fmt.Sprintf("容器启动失败，已撤销创建：%s", reason)
		if !deleted {
			message += fmt.Sprintf("且撤销失败，容器 ID 为 %s", containerID)
		}
		return contract.ContainerCreateResult{}, &shared.InvalidRequestError{Status: http.StatusBadRequest, Message: message}
	}

	inspect, err := s.inspectContainerByID(ctx, containerID, actionTimeout)
	if err != nil {
		return contract.ContainerCreateResult{}, err
	}
	container, err := mapContainer(inspect)
	if err != nil {
		return contract.ContainerCreateResult{}, err
	}
	created := contract.ContainerCreateResult{Container: container}
	var bindings []contract.DockerPublishedPort
	var bindingErr error
	if s.deps.containerFirewall != nil {
		bindings, bindingErr = inspectPortBindings(container.ID, inspect, false)
	}
	for _, port := range spec.ports {
		if !port.allowFirewall {
			continue
		}
		result := contract.ContainerFirewallResult{Port: port.hostPort, Protocol: port.protocol}
		switch {
		case bindingErr != nil || container.ID != containerID || container.Status != "running":
			result.State, result.Detail = "unknown", "无法确认容器正在发布此端口"
		case s.deps.containerFirewall == nil:
			result.State, result.Detail = "skipped", "当前运行模式不支持宿主防火墙联动"
		default:
			result.State, result.Detail = "unknown", "Docker 未确认请求中的宿主端口绑定"
			for _, binding := range bindings {
				if binding.HostPort == port.hostPort && binding.ContainerPort == port.containerPort && binding.Protocol == port.protocol && binding.HostIP == port.hostIP {
					result.State, result.Detail = s.deps.containerFirewall.Allow(ctx, binding)
					break
				}
			}
		}
		created.FirewallResults = append(created.FirewallResults, result)
	}
	return created, nil
}

// Pull 拉取镜像：单飞 → 已存在拒 → 镜像源校验（内嵌/显式互斥）→ Engine 拉取
// （流式，客户端断开即取消）→ 自定义源打标签并删源标签 → 回查本地镜像。
func (s *dockerService) Pull(ctx context.Context, body any, onProgress func(imagePullProgress)) (contract.ContainerImage, error) {
	return s.pull(ctx, body, onProgress, false)
}

func (s *dockerService) pull(ctx context.Context, body any, onProgress func(imagePullProgress), confirmFailure bool) (contract.ContainerImage, error) {
	reject := func(err error) error {
		if confirmFailure {
			return confirmedPullError(err)
		}
		return err
	}
	if !s.pullInFlight.CompareAndSwap(false, true) {
		return contract.ContainerImage{}, reject(shared.Conflict(pullBusyMessage))
	}
	defer s.pullInFlight.Store(false)
	timeout := pullTimeout
	if confirmFailure {
		timeout = s.deps.agentPullTimeout
	}
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	emit := func(phase, message string) {
		if onProgress != nil {
			onProgress(imagePullProgress{Phase: phase, Message: message})
		}
	}

	input, err := parsePullBody(body)
	if err != nil {
		return contract.ContainerImage{}, reject(err)
	}
	embeddedHost, hasEmbedded := embeddedRegistryHost(input.name)
	if hasEmbedded && input.hasRegistry {
		return contract.ContainerImage{}, reject(shared.InvalidRequest(registryReferenceConflictMsg))
	}

	emit("preparing", "正在检查本地镜像")
	exists, err := s.imageExistsByTag(ctx, input.name, input.tag)
	if err != nil {
		return contract.ContainerImage{}, reject(err)
	}
	if exists {
		return contract.ContainerImage{}, reject(shared.InvalidRequest(fmt.Sprintf("镜像已存在：%s:%s", input.name, input.tag)))
	}

	fromImage := fmt.Sprintf("%s:%s", input.name, input.tag)
	registryPullRef := ""
	if input.hasRegistry || hasEmbedded {
		emit("preparing", "正在校验镜像源")
	}
	if input.hasRegistry {
		registryHost, err := s.assertRegistryAllowed(ctx, input.registry)
		if err != nil {
			return contract.ContainerImage{}, reject(err)
		}
		fromImage = buildRegistryFromImage(registryHost, input.name, input.tag)
		registryPullRef = fromImage
	} else if hasEmbedded {
		if _, err := s.assertRegistryAllowed(ctx, embeddedHost); err != nil {
			return contract.ContainerImage{}, reject(err)
		}
	}

	emit("preparing", "正在等待 Docker 返回镜像拉取进度")
	if err := s.pullStreamMode(ctx, fromImage, onProgress, confirmFailure); err != nil {
		return contract.ContainerImage{}, err
	}

	if registryPullRef != "" {
		emit("finalizing", "正在写入镜像标签")
		if err := s.tagImageRef(ctx, registryPullRef, input.name, input.tag); err != nil {
			return contract.ContainerImage{}, err
		}
		untag, err := s.deleteImageRef(ctx, registryPullRef)
		if err != nil {
			return contract.ContainerImage{}, err
		}
		if untag.message != "" {
			return contract.ContainerImage{}, shared.InvalidRequest("拉取后清理镜像源标签失败：" + untag.message)
		}
	}

	emit("finalizing", "正在核对本地镜像")
	images, err := s.imagesFromList(ctx)
	if err != nil {
		return contract.ContainerImage{}, err
	}
	for _, image := range images {
		if image.Name == input.name && image.Tag == input.tag {
			return image, nil
		}
	}
	return contract.ContainerImage{}, errors.New("拉取完成但未找到本地镜像")
}

// RemoveImage 删除镜像：引用计数 → 详情 → 无 RepoTags 按 ID 删，有则按字典序
// 逐个删（中途失败的消息含首个已删标签）。
func (s *dockerService) RemoveImage(ctx context.Context, id string) error {
	normalizedID := normalizeImageID(strings.TrimSpace(id))
	if normalizedID == "" {
		return shared.InvalidRequest("镜像 ID 不能为空")
	}

	refs, err := s.countContainerImageReferences(ctx, normalizedID)
	if err != nil {
		return err
	}
	if refs > 0 {
		return shared.Conflict(imageInUseMessage)
	}

	inspect, err := s.inspectImageByID(ctx, normalizedID)
	if err != nil {
		return err
	}
	repoTags := []string{}
	if record, ok := asRecord(inspect); ok {
		if rawTags, ok := asArray(mustGet(record, "RepoTags")); ok {
			for _, tag := range rawTags {
				if tagStr, ok := asString(tag); ok && tagStr != "" {
					repoTags = append(repoTags, tagStr)
				}
			}
		}
	}

	if len(repoTags) == 0 {
		result, err := s.deleteImageRef(ctx, normalizedID)
		if err != nil {
			return err
		}
		if result.message != "" {
			return shared.InvalidRequest("删除镜像失败：" + result.message)
		}
		return nil
	}

	sorted := append([]string(nil), repoTags...)
	sort.SliceStable(sorted, func(i, j int) bool { return repoTagCompare(sorted[i], sorted[j]) })
	removed := []string{}
	for _, tag := range sorted {
		result, err := s.deleteImageRef(ctx, tag)
		if err != nil {
			return err
		}
		if result.message != "" {
			removedHint := ""
			if len(removed) > 0 {
				removedHint = "已移除 " + removed[0] + "，"
			}
			return shared.InvalidRequest(removedHint + "删除 " + tag + " 失败：" + result.message)
		}
		removed = append(removed, tag)
	}
	return nil
}
