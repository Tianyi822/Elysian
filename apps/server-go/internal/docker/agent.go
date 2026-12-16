package docker

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net/http"
	"net/url"
	"regexp"
	"strings"
	"sync"

	"elysian/server/internal/contract"
	"elysian/server/internal/seam"
	"elysian/server/internal/shared"
)

// AgentFacade exposes a narrow, host-owned capability surface, never Engine.
type AgentFacade struct {
	service            *dockerService
	authorize          func(context.Context) error
	credentials        *agentCredentialStore
	portOpener         seam.PortOpener
	hostCapacity       seam.HostCapacity
	taskMu             sync.Mutex
	pullTasks          map[string]*AgentPullTask
	taskRoot           string
	pullCancel         map[string]context.CancelFunc
	taskWG             sync.WaitGroup
	closed             bool
	databaseContainers seam.AgentDatabaseContainers
	websiteContainers  seam.AgentWebsiteContainers
	recreateMu         sync.Mutex
	recreatePlans      map[string]recreatePlan
	operationMu        sync.Mutex
	operations         map[string]ContainerOperationTask
	operationRoot      string
	operationCancel    map[string]context.CancelFunc
	operationClosed    bool
	operationWG        sync.WaitGroup
}

func (a *AgentFacade) CreateContainer(ctx context.Context, body any, dispatch string) (contract.ContainerCreateResult, error) {
	if err := a.check(ctx); err != nil {
		return contract.ContainerCreateResult{}, err
	}
	s := a.service
	s.createMu.Lock()
	defer s.createMu.Unlock()
	spec, err := s.prepareCreate(ctx, convertJSONValue(body))
	if err != nil {
		return contract.ContainerCreateResult{}, err
	}
	release, err := s.beginDatabaseMutation(ctx, "", spec.name)
	if err != nil {
		return contract.ContainerCreateResult{}, err
	}
	defer release()
	// Web 等待账本提交后返回完整响应，任务回执不保存环境变量和挂载详情。
	sum := sha256.Sum256([]byte(dispatch))
	done := make(chan error, 1)
	var response contract.ContainerCreateResult
	_, err = a.startContainerOperation(hex.EncodeToString(sum[:]), "name:"+spec.name, body, nil, done, func(runCtx context.Context, _ string) (any, error) {
		var runErr error
		response, runErr = s.executeCreate(runCtx, spec)
		return containerSummary(response.Container), runErr
	})
	if err != nil {
		return contract.ContainerCreateResult{}, err
	}
	err = <-done
	return response, err
}

// SetDatabaseMutationLease wires the database-owned mutation reservation at startup.
func (a *AgentFacade) SetDatabaseMutationLease(lease seam.ContainerMutationLease) {
	a.service.databaseMutation = lease
}

func (a *AgentFacade) SetWebDatabaseContainers(bridge seam.WebDatabaseContainers) {
	a.service.webDatabases = bridge
}

func (a *AgentFacade) Authorize(ctx context.Context) error { return a.check(ctx) }

type AgentCreateInput struct {
	Name      string `json:"name"`
	Image     string `json:"image"`
	RequestID string `json:"requestId"`
}

var agentDigestImage = regexp.MustCompile(`^[a-z0-9][a-z0-9._:/-]*@sha256:[a-f0-9]{64}$`)

// agentRestrictedMemory 是 restricted-v1 模板的固定内存上限，容量核对与创建体共用。
const agentRestrictedMemory = 512 << 20

func (a *AgentFacade) check(ctx context.Context) error {
	if a == nil || a.service == nil || a.authorize == nil {
		return errors.New("容器 Agent 服务或派发授权不可用")
	}
	return a.authorize(ctx)
}

func (a *AgentFacade) Action(ctx context.Context, id, action string) (contract.Container, error) {
	return a.action(ctx, id, action, scopeHost, nil)
}

// ManagedAction 保留 power v1 的目标范围：Agent 模板容器与按登记路由的数据库、网站容器。
func (a *AgentFacade) ManagedAction(ctx context.Context, id, action string) (contract.Container, error) {
	return a.action(ctx, id, action, scopeManaged, nil)
}

// LegacyAction preserves the target restrictions of accepted version-1 tools.
func (a *AgentFacade) LegacyAction(ctx context.Context, id, action string) (contract.Container, error) {
	return a.action(ctx, id, action, scopeTemplates, nil)
}

func (a *AgentFacade) ActionWithNotes(ctx context.Context, id, action string) (contract.Container, AgentTargetNotes, error) {
	var notes AgentTargetNotes
	container, err := a.action(ctx, id, action, scopeHost, &notes)
	return container, notes, err
}

func (a *AgentFacade) action(ctx context.Context, id, action string, scope agentScope, notes *AgentTargetNotes) (contract.Container, error) {
	if err := a.check(ctx); err != nil {
		return contract.Container{}, err
	}
	if action != "start" && action != "stop" && action != "restart" {
		return contract.Container{}, shared.InvalidRequest("容器动作无效")
	}
	if seam.PanelScope(ctx) != "" {
		return a.service.actionWithGuard(ctx, id, action, a.CheckContainerMutation)
	}
	if err := a.CheckContainerMutation(ctx, id, "", ""); err != nil {
		return contract.Container{}, agentRejected(err)
	}
	var inspected any
	if scope == scopeHost {
		value, err := a.inspectHostTarget(ctx, id)
		if err != nil {
			return contract.Container{}, agentRejected(err)
		}
		if err := readableAgentTarget(value, a.service.deps.selfContainerID); err != nil {
			return contract.Container{}, agentRejected(err)
		}
		inspected = value
		if notes != nil {
			*notes = describeAgentTarget(value, a.service.deps.selfContainerID)
		}
	}
	if scope >= scopeManaged && a.databaseContainers != nil {
		handled, err := a.databaseContainers.Lifecycle(ctx, id, action)
		if handled || err != nil {
			if err != nil {
				return contract.Container{}, err
			}
			value, readErr := a.service.inspectContainerByID(ctx, id, actionTimeout)
			if readErr != nil {
				return contract.Container{}, readErr
			}
			return mapContainer(value)
		}
	}
	// 网站容器与数据库容器同法：v2 生命周期按所属领域登记核验后路由；
	// v1 旧快照保持原有受限目标语义，不获得网站路由。
	if scope >= scopeManaged && a.websiteContainers != nil {
		handled, err := a.websiteContainers.Lifecycle(ctx, id, action)
		if handled || err != nil {
			if err != nil {
				return contract.Container{}, err
			}
			value, readErr := a.service.inspectContainerByID(ctx, id, actionTimeout)
			if readErr != nil {
				return contract.Container{}, readErr
			}
			return mapContainer(value)
		}
	}
	var target string
	var err error
	if scope == scopeHost {
		target, err = a.operableTargetInspect(inspected)
	} else {
		target, err = a.safeTarget(ctx, id)
	}
	if err != nil {
		return contract.Container{}, agentRejected(err)
	}
	var guard seam.ContainerOperationGuard
	if scope == scopeHost {
		guard = a.CheckContainerMutation
	}
	container, err := a.service.actionWithGuard(ctx, target, action, guard)
	if err != nil {
		return contract.Container{}, agentRejected(err)
	}
	return container, nil
}

func (a *AgentFacade) Remove(ctx context.Context, id string) error {
	return a.remove(ctx, id, scopeHost)
}

// ManagedRemove 保留 remove v2/v3 的目标范围，v4 起放开到非面板容器。
func (a *AgentFacade) ManagedRemove(ctx context.Context, id string) error {
	return a.remove(ctx, id, scopeManaged)
}

func (a *AgentFacade) LegacyRemove(ctx context.Context, id string) error {
	return a.remove(ctx, id, scopeTemplates)
}

func (a *AgentFacade) remove(ctx context.Context, id string, scope agentScope) error {
	if err := a.check(ctx); err != nil {
		return agentRejected(err)
	}
	if seam.PanelScope(ctx) != "" {
		return a.service.removeWithGuard(ctx, id, a.CheckContainerMutation)
	}
	if err := a.CheckContainerMutation(ctx, id, "", ""); err != nil {
		return agentRejected(err)
	}
	var inspected any
	if scope == scopeHost {
		value, err := a.inspectHostTarget(ctx, id)
		if err != nil {
			return agentRejected(err)
		}
		if err := readableAgentTarget(value, a.service.deps.selfContainerID); err != nil {
			return agentRejected(err)
		}
		inspected = value
	}
	if scope >= scopeManaged && a.databaseContainers != nil {
		handled, err := a.databaseContainers.Lifecycle(ctx, id, "remove")
		if handled || err != nil {
			return err
		}
	}
	var target string
	var err error
	if scope == scopeHost {
		target, err = a.operableTargetInspect(inspected)
	} else {
		target, err = a.safeTarget(ctx, id)
	}
	if err != nil {
		return agentRejected(err)
	}
	var guard seam.ContainerOperationGuard
	if scope == scopeHost {
		guard = a.CheckContainerMutation
	}
	return agentRejected(a.service.removeWithGuard(ctx, target, guard))
}

func (a *AgentFacade) safeTarget(ctx context.Context, id string) (string, error) {
	value, err := a.inspectAgentTarget(ctx, id)
	if err != nil {
		return "", err
	}
	return a.safeTargetInspect(value)
}

// inspectAgentTarget 校验完整 64 位容器 ID 并读取 inspect，供各类目标核验共用。
func (a *AgentFacade) inspectAgentTarget(ctx context.Context, id string) (any, error) {
	if len(id) != 64 {
		return nil, shared.InvalidRequest("Agent 容器操作必须使用完整 ID")
	}
	if _, err := hex.DecodeString(id); err != nil {
		return nil, shared.InvalidRequest("容器 ID 无效")
	}
	return a.service.inspectContainerByID(ctx, id, actionTimeout)
}

// safeTargetInspect 是 Agent 模板容器与域归属容器的既有核验，语义不变。
func (a *AgentFacade) safeTargetInspect(value any) (string, error) {
	r, ok := asRecord(value)
	if !ok {
		return "", errors.New("容器身份无效")
	}
	cfg, _ := asRecord(mustGet(r, "Config"))
	if cfg == nil {
		return "", errors.New("容器配置身份无效")
	}
	labels, _ := asRecord(mustGet(cfg, "Labels"))
	host, _ := asRecord(mustGet(r, "HostConfig"))
	if labels == nil || host == nil {
		return "", errors.New("容器权限身份无效")
	}
	if mustGet(labels, labelManaged) != labelTrueValue || selfInspectCheck(value, a.service.deps.selfContainerID) {
		return "", shared.InvalidRequest("Agent 只操作已纳管的安全容器")
	}
	for _, key := range []string{"elysian.database", "elysian.website", "elysian.agent.execution"} {
		if mustGet(labels, key) == "true" {
			return "", shared.InvalidRequest("该容器必须通过所属领域操作")
		}
	}
	if mustGet(host, "Privileged") == true {
		return "", shared.InvalidRequest("Agent 不操作特权容器")
	}
	for _, key := range []string{"NetworkMode", "PidMode", "IpcMode", "UTSMode", "CgroupnsMode", "UsernsMode"} {
		if mustGet(host, key) == "host" {
			return "", shared.InvalidRequest("Agent 不操作共享宿主命名空间的容器")
		}
	}
	for _, key := range []string{"Devices", "DeviceRequests", "CapAdd"} {
		if rows, ok := mustGet(host, key).([]any); ok && len(rows) > 0 {
			return "", shared.InvalidRequest("Agent 不操作额外设备或权限容器")
		}
	}
	switch mustGet(labels, "elysian.agent.template") {
	case "restricted-v1":
		return a.guardRestrictedTarget(value, r, cfg, labels, host)
	case agentServiceTemplate:
		return a.guardServiceTarget(value, r, host)
	}
	return "", shared.InvalidRequest("Agent 仅操作固定安全模板容器")
}

// guardRestrictedTarget 是 restricted-v1（一次性任务容器）的既有核验，语义不变。
func (a *AgentFacade) guardRestrictedTarget(value any, r, cfg, labels, host *jsonObject) (string, error) {
	user, _ := asString(mustGet(cfg, "User"))
	if user == "" || strings.Split(user, ":")[0] == "0" || strings.Split(user, ":")[0] == "root" {
		return "", shared.InvalidRequest("Agent 只操作已纳管的非 root 安全容器")
	}
	if mustGet(host, "ReadonlyRootfs") != true || mustGet(host, "NetworkMode") != "none" {
		return "", shared.InvalidRequest("Agent 仅操作固定安全模板容器")
	}
	if !hasAgentOption(mustGet(host, "CapDrop"), "ALL") || !hasAgentOption(mustGet(host, "SecurityOpt"), "no-new-privileges:true") {
		return "", shared.InvalidRequest("Agent 容器缺少强制权限隔离")
	}
	if mounts, ok := mustGet(r, "Mounts").([]any); ok && len(mounts) != 0 {
		return "", shared.InvalidRequest("通用容器工具不操作任何持久挂载")
	}
	return requireID(value, "容器")
}

// guardServiceTarget 是 service-v1（服务容器）的核验：只认面板托管的 elysian-agent- 卷。
func (a *AgentFacade) guardServiceTarget(value any, r, host *jsonObject) (string, error) {
	if mustGet(host, "ReadonlyRootfs") == true {
		return "", shared.InvalidRequest("服务模板容器不得为只读根")
	}
	if mounts, ok := mustGet(r, "Mounts").([]any); ok {
		for _, mount := range mounts {
			record, ok := asRecord(mount)
			if !ok {
				return "", shared.InvalidRequest("服务容器挂载身份无效")
			}
			kind, _ := asString(mustGet(record, "Type"))
			source, _ := asString(mustGet(record, "Name"))
			if kind != "volume" || !strings.HasPrefix(source, agentVolumePrefix) {
				return "", shared.InvalidRequest("Agent 仅操作面板托管的专属卷容器")
			}
		}
	}
	return requireID(value, "容器")
}

// CreateRestricted starts an installed digest image with one fixed safe template.
// 输入预检拒绝转未派发业务错误交回模型纠正；执行中失败原样上抛。
func (a *AgentFacade) CreateRestricted(ctx context.Context, input AgentCreateInput) (contract.Container, error) {
	container, err := a.createRestricted(ctx, input)
	if err != nil {
		return contract.Container{}, agentRejected(err)
	}
	return container, nil
}

func (a *AgentFacade) createRestricted(ctx context.Context, input AgentCreateInput) (contract.Container, error) {
	if err := a.check(ctx); err != nil {
		return contract.Container{}, err
	}
	if !namePattern.MatchString(input.Name) || !containerIDPattern.MatchString(input.RequestID) || !agentDigestImage.MatchString(input.Image) {
		return contract.Container{}, shared.InvalidRequest("安全模板需要固定名称、镜像摘要和请求标识")
	}
	raw, _ := json.Marshal(input)
	digest := sha256.Sum256(raw)
	want := hex.EncodeToString(digest[:])
	s := a.service
	s.createMu.Lock()
	defer s.createMu.Unlock()
	release, err := s.beginDatabaseMutation(ctx, "", input.Name)
	if err != nil {
		return contract.Container{}, err
	}
	defer release()
	// A retry can only adopt the exact previously accepted creation.
	status, existing, err := s.engineJSON(ctx, http.MethodGet, "/containers/"+url.PathEscape(input.Name)+"/json", nil, nil, actionTimeout)
	if err != nil {
		return contract.Container{}, err
	}
	if status == http.StatusOK {
		r, _ := asRecord(existing)
		if r == nil {
			return contract.Container{}, errors.New("容器创建回执格式无效")
		}
		cfg, _ := asRecord(mustGet(r, "Config"))
		if cfg == nil {
			return contract.Container{}, errors.New("容器创建回执格式无效")
		}
		labels, _ := asRecord(mustGet(cfg, "Labels"))
		if labels == nil {
			return contract.Container{}, shared.InvalidRequest("容器名称已被其他请求使用")
		}
		if mustGet(labels, "elysian.agent.create-digest") != want {
			return contract.Container{}, shared.InvalidRequest("容器名称已被其他请求使用")
		}
		id, err := requireID(existing, "容器")
		if err != nil {
			return contract.Container{}, err
		}
		if _, err = a.safeTarget(ctx, id); err != nil {
			return contract.Container{}, err
		}
		return mapContainer(existing)
	}
	if status != http.StatusNotFound {
		return contract.Container{}, errors.New("查询容器名称占用失败")
	}
	if err := a.requireCapacity(ctx, " 该容器", agentRestrictedMemory); err != nil {
		return contract.Container{}, agentRejected(err)
	}
	imageID, err := a.resolveAgentImage(ctx, input.Image)
	if err != nil {
		return contract.Container{}, err
	}
	imageStatus, image, err := s.engineJSON(ctx, http.MethodGet, "/images/"+encodeEngineID(imageID)+"/json", nil, nil, actionTimeout)
	if err != nil || imageStatus != http.StatusOK {
		return contract.Container{}, errors.New("读取镜像配置失败")
	}
	im, _ := asRecord(image)
	if im == nil {
		return contract.Container{}, errors.New("镜像配置格式无效")
	}
	cfg, _ := asRecord(mustGet(im, "Config"))
	if cfg == nil {
		return contract.Container{}, errors.New("镜像配置格式无效")
	}
	volumes, _ := asRecord(mustGet(cfg, "Volumes"))
	if volumes != nil && len(volumes.orderedKeys()) != 0 {
		return contract.Container{}, shared.InvalidRequest("安全模板不允许镜像声明匿名卷")
	}
	body, _ := json.Marshal(map[string]any{"Image": imageID, "User": "65532:65532", "Healthcheck": map[string]any{"Test": []string{"NONE"}}, "Labels": map[string]string{labelManaged: labelTrueValue, "elysian.agent.template": "restricted-v1", "elysian.agent.create-digest": want}, "HostConfig": map[string]any{"NetworkMode": "none", "ReadonlyRootfs": true, "CapDrop": []string{"ALL"}, "SecurityOpt": []string{"no-new-privileges:true"}, "PidsLimit": 128, "Memory": agentRestrictedMemory, "NanoCpus": 1000000000, "Tmpfs": map[string]string{"/tmp": "rw,nosuid,nodev,noexec,size=64m,mode=1777"}, "RestartPolicy": map[string]string{"Name": "no"}}})
	id, status, err := s.createFromSpec(ctx, input.Name, body)
	if status != 0 && status != http.StatusCreated {
		return contract.Container{}, errors.New("安全模板创建失败")
	}
	if err != nil {
		return contract.Container{}, err
	}
	return s.Action(ctx, id, "start")
}

func hasAgentOption(value any, want string) bool {
	rows, ok := value.([]any)
	if !ok {
		return false
	}
	for _, row := range rows {
		if row == want {
			return true
		}
	}
	return false
}
