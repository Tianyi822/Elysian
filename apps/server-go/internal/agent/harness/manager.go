package harness

import (
	"context"
	"elysian/server/internal/agent/hostexec"
	"encoding/json"
	"errors"
	"fmt"
	"regexp"
	"sync"
	"sync/atomic"
	"time"

	"elysian/server/internal/agent/harness/model"
	"elysian/server/internal/agent/harness/sessionstore"
	hstate "elysian/server/internal/agent/harness/state"
	"elysian/server/internal/agent/harness/worker"
	"elysian/server/internal/agent/harness/workspace"
	"elysian/server/internal/agent/toolmeta"
	"elysian/server/internal/agent/tools"
	"elysian/server/internal/contract"
)

type ToolInvoker interface {
	Available() bool
	Schemas() []tools.PublicSchema
	Execute(context.Context, string, map[string]any) (any, error)
}

type ToolHost interface {
	ToolInvoker
	Runtime() *tools.Runtime
}

type Deps struct {
	PrepareCronPlan       func(ctx context.Context, toolName string, rawArgs []byte) (*contract.CronPlan, error)
	StopHostProcesses     func(string)
	Approver              func(context.Context) *hostexec.Approval
	ApprovalActive        func(hostexec.Approval) bool
	DescribeRecreate      func(context.Context, string, string) []string
	DescribeTarget        func(context.Context, string) (ApprovalTarget, error)
	LegacyAgentPolicies   bool // 仅用于兼容性构建与旧策略回归夹具
	VerifyTask            func(context.Context, tools.TaskVerification) (tools.TaskReference, error)
	InspectTask           func(context.Context, tools.TaskReference) (tools.TaskStatus, error)
	CancelTask            func(context.Context, tools.TaskReference) error
	LookupTask            func(context.Context, tools.TaskReference) (tools.TaskReference, error)
	ReconcileTask         func(context.Context, tools.TaskReconciliation) error
	WorkflowRecoveryFence string
	DispatchGuard         func() error
	Workspaces            *workspace.Store
	Catalog               AgentCatalog
	Profiles              *model.Store
	ModelClient           model.Client
	ModelCatalog          model.CatalogClient
	AgentLimits           Limits
	ModelConfigError      string
	Store                 sessionstore.SessionStore
	Tools                 ToolHost
	ToolAuthority         *tools.Authority
	EnforceFrozenCatalog  bool
	Limits                Limits
	Now                   func() time.Time
	NewID                 func() string
	Spawn                 func(context.Context) (worker.Process, error)
	WorkerIdleTimeout     time.Duration
}

// Manager 是父进程的唯一状态写入者。Worker 的消息只能提出请求，不能指定终态。
type Manager struct {
	blockedExecution      bool
	taskCancelWake        chan struct{}
	taskCleanupDone       chan struct{}
	executions            map[string]*executionState
	workers               []*workerSlot
	probes                sync.WaitGroup
	probeCancels          map[string]context.CancelFunc
	mu                    sync.Mutex
	store                 sessionstore.SessionStore
	storageDone           chan struct{}
	deps                  Deps
	ctx                   context.Context
	cancel                context.CancelFunc
	wake                  chan struct{}
	done                  chan struct{}
	closed                bool
	workerState           string
	activeID              string
	finishing             bool
	blocked               string
	storageError          bool
	unresponsive          bool
	closeOnce             sync.Once
	closeDone             chan struct{}
	closeErr              error
	toolRuntime           *tools.Runtime
	toolAuthority         *tools.Authority
	taskDone              chan struct{}
	storageRestored       chan struct{}
	maintenanceDone       chan struct{}
	taskProgress          map[string]taskProgressObservation
	reconciliationRetryAt time.Time
	chatHub               *chatChangeHub
	unsubCommits          func()
	maintenanceCommitSeq  atomic.Uint64
	maintenanceCheckedSeq uint64
	// tokenEstimates 保存每模型 token 比例与官方分词器缓存；重启丢弃，只影响估算精度，不影响保守回退。
	tokenEstimates tokenEstimateStore
}

// executionLocked 返回 Run 的内存执行投影。
// 调用方必须持有 Manager.mu；该投影刻意不写入持久化，
// 因为它只包含取消与协议状态。
func (m *Manager) executionLocked(runID string) *executionState {
	return m.executions[runID]
}

func New(deps Deps) (*Manager, error) {
	if deps.Now == nil {
		deps.Now = time.Now
	}
	if deps.NewID == nil {
		deps.NewID = hstate.RandomID
	}
	if deps.Limits == (Limits{}) {
		deps.Limits = DefaultLimits()
	}
	if err := validateLimits(deps.Limits); err != nil {
		return nil, err
	}
	deps.LegacyAgentPolicies = deps.LegacyAgentPolicies || continuousPolicies == "freeze"
	if deps.WorkerIdleTimeout <= 0 {
		deps.WorkerIdleTimeout = defaultWorkerIdleTimeout
	}
	if deps.AgentLimits == (Limits{}) {
		deps.AgentLimits = DefaultAgentLimits()
	}
	if err := validateAgentLimits(deps.AgentLimits); err != nil {
		return nil, err
	}
	if deps.ModelClient == nil {
		deps.ModelClient = model.NewClient(nil)
	}
	if deps.ModelCatalog == nil {
		deps.ModelCatalog = model.NewCatalogClient(nil)
	}
	if deps.Spawn == nil {
		deps.Spawn = func(ctx context.Context) (worker.Process, error) { return worker.Spawn(ctx, worker.Options{}) }
	}
	s := deps.Store
	if s == nil {
		return nil, errors.New("必须注入 Agent SessionStore")
	}
	if tools.IsNil(deps.Tools) {
		return nil, errors.New("必须注入 Agent 工具运行时")
	}
	runtime := deps.Tools.Runtime()
	if !runtime.Available() || !runtime.HasAuthority(deps.ToolAuthority) {
		return nil, errors.New("Agent 工具运行时与注入的授权服务不匹配")
	}
	if tools.IsNil(deps.Catalog) {
		deps.Catalog = nil
	}
	var err error
	fence, fenceErr := readWorkflowRecoveryFence(deps.WorkflowRecoveryFence)
	if fenceErr != nil {
		return nil, fenceErr
	}
	if err = s.Recover(context.Background(), deps.LegacyAgentPolicies || fence); err == nil {
		err = (&Manager{store: s, deps: deps}).recoverWorkflows(context.Background())
	}
	if err == nil {
		err = (&Manager{store: s, deps: deps}).sweep(context.Background())
	}

	if err != nil {
		return nil, fmt.Errorf("恢复运行记录失败：%w", err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	m := &Manager{store: s, deps: deps, ctx: ctx, cancel: cancel, wake: make(chan struct{}, 1), done: make(chan struct{}), taskDone: make(chan struct{}), closeDone: make(chan struct{}), workerState: "ready", executions: make(map[string]*executionState), chatHub: newChatChangeHub()}
	m.maintenanceCommitSeq.Store(1)
	if observer, ok := s.(sessionstore.CommitObserver); ok {
		m.unsubCommits = observer.ObserveCommits(m.notifyStoreCommit)
	}
	m.toolRuntime = runtime
	m.toolAuthority = deps.ToolAuthority
	if err = m.restoreExecutionRevocations(ctx); err != nil {
		if m.unsubCommits != nil {
			m.unsubCommits()
		}
		cancel()
		return nil, fmt.Errorf("恢复执行授权撤销状态失败：%w", err)
	}
	m.taskCancelWake = make(chan struct{}, 1)
	m.taskCleanupDone = make(chan struct{})
	m.storageDone = make(chan struct{})
	m.storageRestored = make(chan struct{}, 1)
	go m.observeStorage()
	go m.loop()
	go m.taskCleanupLoop()
	m.maintenanceDone = make(chan struct{})
	go m.taskMonitorLoop()
	go m.maintenanceLoop()
	return m, nil
}
func validateLimits(l Limits) error {
	if l.Concurrency < 1 || l.Concurrency > maxConcurrency || l.QueueCapacity < 1 ||
		l.MaxSteps < 1 || l.MaxSteps > maxSteps || l.InputBytes < 1 || l.InputBytes > maxInputBytes ||
		l.CallTimeoutSeconds < 1 || l.RunTimeoutSeconds < 1 || l.ResultBytes < 2 || l.ResultBytes > maxResultBytes ||
		l.RunResultBytes < 2 || l.LogBytes < 1 || l.FrameBytes != worker.MaxFrameBytes ||
		l.RetentionDays < 1 || l.CancelGraceSeconds < 1 {
		return errors.New("任务运行限额无效，并发须为 1 到 4 且输入输出必须有界")
	}
	// 单文件限额为 0 表示不开放图片；张数为 0 不设置数量限制。
	// 旧快照单文件策略保留 5 MiB 配置范围，总字节预算独立限制为 8 MiB。
	if l.ImageCountPerMessage < 0 || l.ImageBytesPerFile < 0 || l.ImageBytesPerFile > maxImageAttachmentFileBytes || l.ImageBytesPerMessage < 0 || l.ImageBytesPerMessage > maxImageAttachmentSetBytes {
		return errors.New("图片附件限额无效")
	}
	return nil
}

func (m *Manager) signal() {
	select {
	case m.wake <- struct{}{}:
	default:
	}
}
func allowed(name string) bool {
	return toolmeta.BatchAllowed(name)
}

var requestPattern = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$`)

func (m *Manager) normalize(input SubmitInput) (SubmitInput, string, error) {
	if !requestPattern.MatchString(input.RequestID) {
		return input, "", bad("invalid-request-id", "请求标识必须为 1 到 128 位字母、数字或 ._:-")
	}
	if input.Kind != "tool-batch" {
		return input, "", bad("invalid-kind", "只支持 tool-batch 顺序工具任务")
	}
	if len(input.Steps) < 1 || len(input.Steps) > m.deps.Limits.MaxSteps {
		return input, "", bad("invalid-steps", "任务步骤数必须在允许范围内")
	}
	// 先复制，后规范化；调用者不能改写已接受的输入快照。
	b, err := json.Marshal(input)
	if err != nil {
		return input, "", bad("invalid-input", "任务参数必须是 JSON 数据")
	}
	if len(b) > m.deps.Limits.InputBytes {
		return input, "", &Error{Status: 413, Code: "input-too-large", Message: "任务请求体过大"}
	}
	var copied SubmitInput
	if err = json.Unmarshal(b, &copied); err != nil {
		return input, "", err
	}
	input = copied
	for i := range input.Steps {
		if input.Steps[i].Args == nil {
			input.Steps[i].Args = map[string]any{}
		}
	}
	// requestId 只作去重键；其余规范化输入组成比较值。
	canonical, err := json.Marshal(struct {
		Kind  string `json:"kind"`
		Steps []Step `json:"steps"`
	}{input.Kind, input.Steps})
	return input, string(canonical), err
}
func (m *Manager) validateSteps(steps []Step) error {
	for _, step := range steps {
		if !allowed(step.Tool) {
			return bad("tool-denied", "任务包含未获准的工具")
		}
		if _, workspaceTool := taskWorkspaceCapability(step.Tool); workspaceTool {
			return bad("tool-denied", "任务工作区工具只能由 Agent v2 运行调用")
		}
		if len(step.Args) != 0 {
			return bad("invalid-arguments", "首版只读工具不接受参数")
		}
	}
	return nil
}
func (m *Manager) availableLocked() error {
	if m.closed {
		return &Error{Status: 503, Code: "runtime-stopped", Message: "任务运行内核已停止"}
	}
	if err := m.store.DispatchError(); err != nil {
		return &Error{Status: 503, Code: "record-storage-unavailable", Message: err.Error()}
	}
	if m.blocked != "" {
		return &Error{Status: 503, Code: "runtime-unavailable", Message: m.blocked}
	}
	if m.workerState != "ready" {
		return &Error{Status: 503, Code: "worker-unavailable", Message: "任务 Worker 尚未就绪"}
	}
	if m.deps.Tools == nil || !m.deps.Tools.Available() {
		return &Error{Status: 503, Code: "tools-unavailable", Message: "只读工具依赖的 Docker 通道不可用"}
	}
	return nil
}
func (m *Manager) Info() RuntimeInfo {
	guardErr := m.checkDispatchGuard()
	m.mu.Lock()
	defer m.mu.Unlock()
	health := m.store.Health()
	i := RuntimeInfo{StorageHealth: &health, Worker: m.workerState, Storage: "ready", Limits: m.deps.Limits, Tools: []tools.PublicSchema{}}
	if m.storageError || m.store.DispatchError() != nil {
		i.Storage = "unavailable"
	}
	if m.closed {
		i.Storage = "closed"
	}
	if m.deps.Tools != nil {
		for _, schema := range m.deps.Tools.Schemas() {
			if allowed(schema.Name) {
				i.Tools = append(i.Tools, schema)
			}
		}
	}
	if !m.closed {
		if ids, err := readView(context.Background(), m.store).Queued(context.Background()); err == nil {
			i.QueueDepth = len(ids)
		} else {
			i.Storage = "unavailable"
		}
	}
	if err := m.availableLocked(); err != nil {
		i.Reason = err.Error()
	} else {
		i.Available = i.Storage == "ready"
	}
	var dispatchError error
	if !m.closed {
		dispatchError = guardErr
		if dispatchError != nil {
			i.Available, i.Reason = false, dispatchError.Error()
		}
	}
	if recordErr := m.store.DispatchError(); recordErr != nil {
		dispatchError = recordErr
		i.Available, i.Reason = false, recordErr.Error()
	}
	i.Batch = RuntimeCapability{Available: i.Available, Reason: i.Reason}
	runtimeReady := !m.closed && !m.storageError && dispatchError == nil
	i.Workflow = RuntimeCapability{Available: false, Reason: "工作流功能已退役"}
	i.WorkflowV2 = i.Workflow
	i.ResourceLocks = RuntimeCapability{Available: runtimeReady}
	if dispatchError != nil {
		i.ResourceLocks.Reason = dispatchError.Error()
	}
	i.Approvals.Available = !m.closed && !m.storageError && dispatchError == nil
	if dispatchError != nil {
		i.Approvals.Reason = dispatchError.Error()
	}
	if m.deps.Catalog != nil {
		i.Skills, i.MCP, i.Execution = m.deps.Catalog.ExtensionStatus()
		if m.closed {
			i.Skills = extensionAvailability(false, i.Skills.Reason, "技能存储未就绪")
			i.MCP = extensionAvailability(false, i.MCP.Reason, "MCP 服务尚未就绪")
			i.Execution = extensionAvailability(false, i.Execution.Reason, "容器执行能力尚未就绪")
		}
	}
	if err := m.agentAvailableLocked(); err != nil {
		i.Agent.Reason = err.Error()
	} else {
		i.Agent.Available = i.Storage == "ready"
	}
	if dispatchError != nil {
		i.Agent = RuntimeCapability{Reason: dispatchError.Error()}
	}
	return i
}

func extensionAvailability(ready bool, reason, fallback string) RuntimeCapability {
	if reason != "" {
		return RuntimeCapability{Reason: reason}
	}
	if !ready {
		return RuntimeCapability{Reason: fallback}
	}
	return RuntimeCapability{Available: true}
}
func (m *Manager) Submit(ctx context.Context, input SubmitInput) (Run, bool, error) {
	input, canonical, err := m.normalize(input)
	if err != nil {
		return Run{}, false, err
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.closed {
		return Run{}, false, &Error{Status: 503, Code: "runtime-stopped", Message: "任务运行内核已停止"}
	}
	r, previous, err := readView(ctx, m.store).Request(ctx, input.RequestID)
	if err != nil {
		return r, false, storageFailure(err)
	}
	if r.ID != "" {
		if previous != canonical {
			return Run{}, false, &Error{Status: 409, Code: "request-conflict", Message: "请求标识已用于不同的任务输入"}
		}
		return r, true, nil
	}
	if err = m.validateSteps(input.Steps); err != nil {
		return Run{}, false, err
	}
	if err = m.availableLocked(); err != nil {
		return Run{}, false, err
	}
	if err = m.promoteWorkflows(ctx); err != nil {
		return Run{}, false, storageFailure(err)
	}
	queue, err := readView(ctx, m.store).Queued(ctx)
	if err != nil {
		return Run{}, false, storageFailure(err)
	}
	if len(queue) >= m.deps.Limits.QueueCapacity {
		return Run{}, false, &Error{Status: 429, Code: "queue-full", Message: "任务队列已满，请稍后重试"}
	}
	t := Task{ID: m.deps.NewID(), RequestID: input.RequestID, Kind: input.Kind, DriverVersion: "v1", CreatedAt: stamp(m.deps.Now()), Steps: input.Steps}
	r = Run{RequestID: input.RequestID, RunNumber: 1, ID: m.deps.NewID(), TaskID: t.ID, Status: StateQueued, CreatedAt: t.CreatedAt, Limits: m.deps.Limits, LastSeq: "0"}
	if err = m.store.Create(ctx, t, r, canonical); err != nil {
		if ctx.Err() == nil && !errors.Is(err, context.Canceled) && !errors.Is(err, context.DeadlineExceeded) {
			m.storageFailedLocked(err)
		}
		return Run{}, false, storageFailure(err)
	}
	r.Task = &t
	r.LastSeq = "1"
	m.signal()
	return r, false, nil
}
func (m *Manager) Get(ctx context.Context, id string) (Run, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.closed {
		return Run{}, closedError()
	}
	value, readErr := storeRead(ctx, m.store, "Get", func(ctx context.Context) (Run, error) {
		r, err := readView(ctx, m.store).Get(ctx, id)
		if err == nil {
			r.Continuation, err = continuation(ctx, m.store, r)
		}
		return r, err
	})
	return value, storageFailure(readErr)
}
func (m *Manager) List(ctx context.Context, q ListQuery) (Page[Run], error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.closed {
		return Page[Run]{}, closedError()
	}
	value, readErr := storeRead(ctx, m.store, "List", func(ctx context.Context) (Page[Run], error) {
		p, err := readView(ctx, m.store).List(ctx, q)
		return p, err
	})
	return value, storageFailure(readErr)
}
func (m *Manager) Calls(ctx context.Context, id, cursor string, limit int) (Page[Call], error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.closed {
		return Page[Call]{}, closedError()
	}
	value, readErr := storeRead(ctx, m.store, "Calls", func(ctx context.Context) (Page[Call], error) {
		p, err := readView(ctx, m.store).Calls(ctx, id, cursor, limit)
		return p, err
	})
	return value, storageFailure(readErr)
}
func (m *Manager) Events(ctx context.Context, id, after string, limit int) (Page[Event], error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.closed {
		return Page[Event]{}, closedError()
	}
	value, readErr := storeRead(ctx, m.store, "Events", func(ctx context.Context) (Page[Event], error) {
		p, err := readView(ctx, m.store).Events(ctx, id, after, limit)
		return p, err
	})
	return value, storageFailure(readErr)
}
func closedError() error {
	return &Error{Status: 503, Code: "runtime-stopped", Message: "任务运行内核已停止"}
}
func (m *Manager) storageFailedLocked(err error) {
	if !commitUnconfirmed(err) {
		var conflict *Error
		if invalidRunTransition(err) || errors.As(err, &conflict) && conflict.Code == runStateConflictCode {
			return
		}
	}
	m.storageError = true
	m.blockedExecution = false
	m.blocked = "运行状态写入失败，已停止派发任务"
	for _, execution := range m.executions {
		execution.cancel()
	}
	m.signal()
}

func (m *Manager) Cancel(ctx context.Context, id string) (Run, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.closed {
		return Run{}, closedError()
	}
	r, err := m.store.ChangeRun(ctx, id, "cancel", func(tx sessionstore.Tx, r *Run) error {
		if hstate.Terminal(r.Status) || r.CancelRequestedAt != "" {
			return nil
		}
		r.CancelRequestedAt = stamp(m.deps.Now())
		if r.Status == StateQueued || hstate.IsWaiting(r.Status) {
			r.Status = StateCancelled
			r.EndReason = "cancelled"
			r.EndedAt = r.CancelRequestedAt
		}
		if r.Status == StateCancelled {
			if err := cancelUserInputs(ctx, tx, id, r.CancelRequestedAt); err != nil {
				return err
			}
			if err := releaseWaitingResourceLeases(ctx, tx, id, r.CancelRequestedAt); err != nil {
				return err
			}
			approvals, err := readApprovalTx(ctx, tx, id)
			if err != nil {
				return err
			}
			for _, a := range approvals {
				if a.Status == "pending" || a.Status == "approved" {
					a.Status = "revoked"
					if err = saveApproval(ctx, tx, a); err != nil {
						return err
					}
				}
			}
		}
		if err := tx.Event(ctx, r, "run/cancel-requested", "", nil, nil); err != nil {
			return err
		}
		if r.Status == StateCancelled {
			return tx.Event(ctx, r, "run/cancelled", "", nil, nil)
		}
		return nil
	})
	if err != nil {
		if _, ok := err.(*Error); !ok && ctx.Err() == nil && !errors.Is(err, context.Canceled) && !errors.Is(err, context.DeadlineExceeded) {
			m.storageFailedLocked(err)
		}
		return r, storageFailure(err)
	}
	if execution := m.executionLocked(r.ID); execution != nil && r.CancelRequestedAt != "" {
		execution.cancel()
	}
	if m.deps.StopHostProcesses != nil && r.CancelRequestedAt != "" {
		m.deps.StopHostProcesses(r.ID)
	}
	m.signal()
	return r, nil
}

func (m *Manager) workerLoop(slot *workerSlot) {
	defer m.closeWorker(slot)
	sweep := time.NewTicker(time.Hour)
	defer sweep.Stop()
	approvalTick := time.NewTicker(time.Minute)
	defer approvalTick.Stop()
	idleTimeout := m.deps.WorkerIdleTimeout
	var idleDeadline time.Time
	backoff := time.Second
	for {
		if m.ctx.Err() != nil {
			return
		}
		m.mu.Lock()
		blocked := m.blocked != "" || m.store.DispatchError() != nil
		p := slot.process
		if blocked {
			slot.clearClaim()
		}
		m.mu.Unlock()
		if p == nil {
			idleDeadline = time.Time{}
		} else {
			if idleDeadline.IsZero() {
				idleDeadline = time.Now().Add(idleTimeout)
			}
			exited := false
			select {
			case <-processDone(p):
				exited = true
			default:
			}
			if exited || !time.Now().Before(idleDeadline) {
				if err := closeWorkerProcess(p); err != nil {
					// 在确认旧进程退出前保持对其的所有权。
					if !m.waitWorkerRetry(time.Second) {
						return
					}
					continue
				}
				m.mu.Lock()
				slot.clearClaim()
				slot.process = nil
				m.setWorkerStateLocked(slot, "idle")
				m.mu.Unlock()
				if exited && !m.waitWorkerRetry(time.Second) {
					return
				}
				continue
			}
		}
		if blocked {
			if !m.waitWorkerQueue(nil, processDone(p), nil, idleDeadline) {
				return
			}
			continue
		}
		// 即使持续有队列，也要在两个任务之间执行到期清理。
		select {
		case <-sweep.C:
			m.sweepWorkerQueue()
			continue
		default:
		}
		if err := m.checkDispatchGuard(); err != nil {
			m.mu.Lock()
			slot.clearClaim()
			m.mu.Unlock()
			if !m.waitWorkerRetry(time.Second) {
				return
			}
			continue
		}
		m.mu.Lock()
		slot.clearClaim()
		if m.ctx.Err() != nil {
			m.mu.Unlock()
			return
		}
		if m.blocked != "" || m.store.DispatchError() != nil {
			m.mu.Unlock()
			continue
		}
		if err := m.expireApprovals(m.ctx); err != nil && m.ctx.Err() == nil {
			m.storageFailedLocked(err)
		}
		if err := m.promoteWorkflows(m.ctx); err != nil {
			m.storageFailedLocked(err)
		}
		if _, err := m.promoteResourceWaiters(m.ctx); err != nil && m.ctx.Err() == nil {
			m.storageFailedLocked(err)
		}
		if m.blocked != "" || m.store.DispatchError() != nil {
			m.mu.Unlock()
			continue
		}
		r, err := m.nextWorkerRunLocked()
		if err != nil {
			if m.ctx.Err() == nil {
				m.storageFailedLocked(err)
			}
			m.mu.Unlock()
			continue
		}
		if r.ID == "" {
			m.mu.Unlock()
			if !m.waitWorkerQueue(approvalTick.C, processDone(p), sweep.C, idleDeadline) {
				return
			}
			continue
		}
		if p == nil {
			// 只预留内存槽位。握手后常规队列会再次检查，
			// 因取消与维护仍会在派发前优先胜出。
			slot.claimedID, slot.claimedRoot = r.ID, executionRoot(r)
			m.setWorkerStateLocked(slot, "starting")
			m.signal()
			m.mu.Unlock()
			if err := m.spawnWorker(slot); err != nil {
				if !m.waitWorkerRetry(backoff) {
					return
				}
				backoff = min(2*backoff, 30*time.Second)
				m.mu.Lock()
				m.setWorkerStateLocked(slot, "idle")
				m.mu.Unlock()
			} else {
				backoff = time.Second
			}
			continue
		}
		if workflowDriver(r) == "agent" {
			_, supported := p.(worker.AgentProcess)
			if !supported {
				err = bad("driver-unavailable", "Worker 不支持单 Agent 循环")
			}
		} else if r.WorkflowID == "" {
			err = m.validateSteps(r.Task.Steps)
			var failure *Error
			if errors.As(err, &failure) && failure.Code == "tool-denied" {
				m.finishLocked(r.ID, StateFailed, catalogChangedCode, catalogChangedMessage)
				m.mu.Unlock()
				continue
			}
			if err == nil && (r.Task.Kind != "tool-batch" || r.Task.DriverVersion != "v1") {
				err = bad("driver-unavailable", "任务驱动版本不可用")
			}
			if err == nil && (m.deps.Tools == nil || !m.deps.Tools.Available()) {
				err = &Error{Status: 503, Code: "tools-unavailable", Message: "只读工具依赖不可用"}
			}
		}
		if err != nil {
			m.finishLocked(r.ID, StateFailed, "task-unavailable", err.Error())
			m.mu.Unlock()
			continue
		}
		if r.WorkflowID != "" {
			w, e := readWorkflow(m.ctx, m.store, r.WorkflowID)
			if e == nil {
				e = m.checkWorkflowEnvironment(m.ctx, w)
			}
			if e != nil {
				m.finishLocked(r.ID, StateFailed, "capability-revoked", "流程固定环境已撤销或无法核验")
				m.mu.Unlock()
				continue
			}
		}
		taskSnapshot := r.Task
		r, err = m.store.ChangeRun(m.ctx, r.ID, "start", func(tx sessionstore.Tx, run *Run) error {
			if run.Status != StateQueued {
				return errors.New("任务状态已变化")
			}
			if err := m.workflowReserveTime(m.ctx, tx, run); err != nil {
				return err
			}
			run.Status = StateRunning
			if run.StartedAt == "" {
				run.StartedAt = stamp(m.deps.Now())
			}
			return tx.Event(m.ctx, run, "run/started", "", nil, nil)
		})
		if err != nil {
			if e, ok := err.(*Error); ok {
				m.finishLocked(r.ID, StateFailed, e.Code, e.Message)
			} else if m.ctx.Err() == nil {
				m.storageFailedLocked(err)
			}
			m.mu.Unlock()
			continue
		}
		r.Task = taskSnapshot
		if m.store.DispatchError() != nil {
			if hstate.ContinuousRun(r) {
				m.mu.Unlock()
				err := (&agentExecution{manager: m, run: r}).suspendForRecovery(StateWaitingStorage, &Failure{Code: "record-storage-unavailable", Message: "启动检查点已保存，记录副本暂时无法同步，恢复后自动继续"}, "")
				if !errors.Is(err, worker.ErrSuspended) {
					m.mu.Lock()
					m.storageFailedLocked(err)
					m.mu.Unlock()
				}
				continue
			}
			m.finishLocked(r.ID, StateInterrupted, "record-storage-unavailable", "JSONL 记录副本不可用，未启动执行")
			m.mu.Unlock()
			continue
		}
		remaining := time.Duration(r.Limits.RunTimeoutSeconds)*time.Second - time.Duration(r.ActiveMilliseconds)*time.Millisecond
		if r.WorkflowID != "" && time.Duration(r.WorkflowActiveReserved)*time.Millisecond < remaining {
			remaining = time.Duration(r.WorkflowActiveReserved) * time.Millisecond
		}
		runCtx, cancel := context.WithTimeout(m.ctx, remaining)
		if hstate.ContinuousRun(r) {
			cancel()
			runCtx, cancel = context.WithCancel(m.ctx)
		}
		activeStart := m.deps.Now()
		execution := &executionState{deletedDone: make(chan struct{}), runID: r.ID, rootID: executionRoot(r), cancel: cancel}
		m.executions[r.ID] = execution
		m.refreshLegacyLocked()
		m.signal()
		m.mu.Unlock()
		idleDeadline = time.Time{}
		m.runWorkerExecution(slot, p, runCtx, cancel, r, execution, activeStart)
	}
}

func closeWorkerProcess(p worker.Process) error {
	closeCtx, stop := context.WithTimeout(context.Background(), 5*time.Second)
	err := p.Close(closeCtx)
	stop()
	return err
}

func (m *Manager) spawnWorker(slot *workerSlot) error {
	proc, err := m.deps.Spawn(m.ctx)
	m.mu.Lock()
	if err != nil {
		slot.clearClaim()
		m.setWorkerStateLocked(slot, "unavailable")
		m.signal()
	} else {
		slot.process = proc
		m.setWorkerStateLocked(slot, "ready")
	}
	m.mu.Unlock()
	return err
}

func (m *Manager) waitWorkerRetry(delay time.Duration) bool {
	timer := time.NewTimer(delay)
	select {
	case <-m.ctx.Done():
		timer.Stop()
		return false
	case <-timer.C:
		return true
	}
}

func (m *Manager) sweepWorkerQueue() {
	m.mu.Lock()
	if err := m.sweep(m.ctx); err != nil && m.ctx.Err() == nil {
		m.storageFailedLocked(err)
	}
	m.mu.Unlock()
}

func (m *Manager) waitWorkerQueue(approvals <-chan time.Time, exited <-chan struct{}, sweep <-chan time.Time, idleDeadline time.Time) bool {
	var idle <-chan time.Time
	if !idleDeadline.IsZero() {
		timer := time.NewTimer(time.Until(idleDeadline))
		defer timer.Stop()
		idle = timer.C
	}
	select {
	case <-m.ctx.Done():
		return false
	case <-m.wake:
	case <-approvals:
	case <-exited:
	case <-idle:
	case <-sweep:
		m.sweepWorkerQueue()
	}
	return true
}

func (m *Manager) runWorkerExecution(slot *workerSlot, p worker.Process, runCtx context.Context, cancel context.CancelFunc, r Run, execution *executionState, activeStart time.Time) {
	var err error
	if workflowDriver(r) == "agent" {
		agent := &agentExecution{manager: m, run: r}
		m.mu.Lock()
		execution.agent = agent
		m.mu.Unlock()
		err = p.(worker.AgentProcess).RunAgent(runCtx, r.ID, agent)
	} else if r.WorkflowID != "" {
		err = m.executeWorkflowStep(runCtx, r)
	} else {
		steps := make([]worker.Step, len(r.Task.Steps))
		for i, step := range r.Task.Steps {
			args, _ := json.Marshal(step.Args)
			steps[i] = worker.Step{Tool: step.Tool, Args: args}
		}
		err = p.Run(runCtx, r.ID, steps, func(ctx context.Context, index int, name string, args json.RawMessage) (json.RawMessage, error) {
			return m.invoke(ctx, r, index, name, args)
		})
	}
	if err != nil && !errors.Is(err, worker.ErrSuspended) && execution.agent != nil {
		execution.agent.summarizeFailure(runCtx, err)
	}
	ctxErr := runCtx.Err()
	cancel()
	// 子进程退出不能证明父工具已退出。先关闭本次运行的新调用入口，再等待
	// 已登记的调用完成持久化或明确报告不协作，才允许释放唯一执行槽。
	m.mu.Lock()
	execution.finishing = true
	m.refreshLegacyLocked()
	callDone := execution.callDone
	m.mu.Unlock()
	if callDone != nil {
		timer := time.NewTimer(time.Duration(r.Limits.CancelGraceSeconds+1) * time.Second)
		select {
		case <-callDone:
			timer.Stop()
		case <-execution.deletedDone:
			timer.Stop()
		case <-timer.C:
			m.mu.Lock()
			m.executionUnresponsiveLocked(execution, "工具未确认停止，任务派发已暂停，请重启面板后检查")
			m.mu.Unlock()
		}
	}
	// 关闭与挂起同时发生时，真实 Worker 可能优先返回 context.Canceled。
	// 只有父侧调用已完成检查且 Worker 已确认回收，才能依据持久审批边界保留暂停。
	stoppedDuringShutdown := false
	if m.ctx.Err() != nil && errors.Is(err, context.Canceled) {
		stoppedDuringShutdown = closeWorkerProcess(p) == nil
		if stoppedDuringShutdown {
			m.mu.Lock()
			slot.process = nil
			m.setWorkerStateLocked(slot, "stopped")
			m.mu.Unlock()
		}
	}
	m.mu.Lock()
	var interrupted *worker.InterruptedError
	if !m.storageError && !execution.deleted {
		_, e := m.store.ChangeRun(context.Background(), r.ID, "active-time", func(tx sessionstore.Tx, current *Run) error {
			elapsed := m.deps.Now().Sub(activeStart)
			if err := m.workflowSettleTime(context.Background(), tx, current, elapsed); err != nil {
				return err
			}
			current.ActiveMilliseconds += elapsed.Milliseconds()
			return saveRun(context.Background(), tx, current)
		})
		if e != nil {
			m.storageFailedLocked(e)
		}
	}
	if !m.storageError && !execution.deleted {
		current, getErr := readView(context.Background(), m.store).Get(context.Background(), r.ID)
		if getErr != nil {
			m.storageFailedLocked(getErr)
		} else {
			if hstate.ContinuousRun(current) && !hstate.Terminal(current.Status) && !current.PolicyFrozen && current.CancelRequestedAt == "" && current.SupersededByRunID == "" && !execution.unresponsive && (m.ctx.Err() != nil || execution.maintenance || errors.As(err, &interrupted)) {
				handled, recoverErr := m.recoverWorkerCheckpointLocked(slot, p, current, execution, err)
				if handled {
					m.mu.Unlock()
					return
				}
				if recoverErr != nil {
					var failure *Error
					if errors.As(recoverErr, &failure) {
						err = recoverErr
					} else {
						m.storageFailedLocked(recoverErr)
					}
				}
			}
			state, reason, message := StateSucceeded, "completed", ""
			if (current.Status == StateQueued || hstate.IsWaiting(current.Status)) && (errors.Is(err, worker.ErrSuspended) || stoppedDuringShutdown) && current.CancelRequestedAt == "" && !execution.unresponsive && !execution.maintenance {
				delete(m.executions, r.ID)
				m.refreshLegacyLocked()
				m.signal()
				m.mu.Unlock()
				return
			}
			switch {
			case execution.unresponsive:
				state, reason, message = StateInterrupted, "tool-unresponsive", "工具未确认停止，运行结果未确认"
				if current.SessionID != "" {
					reason, message = "operation-unresponsive", "模型或工具未确认停止，运行结果未确认"
				}
			case current.CancelRequestedAt != "":
				state, reason = StateCancelled, "cancelled"
			case execution.maintenance || updateMaintenanceError(err):
				state, reason, message = StateInterrupted, "panel-update", "面板更新中断了任务，进度已保存，请在更新结束后手动继续"
			case m.ctx.Err() != nil:
				state, reason, message = StateInterrupted, "panel-stopped", "面板停止中断了运行，未自动重跑"
			case errors.Is(ctxErr, context.DeadlineExceeded):
				state, reason, message = StateFailed, "run-timeout", "运行超过总时间限制"
			case errors.As(err, &interrupted):
				state, reason, message = StateInterrupted, "worker-lost", "Worker 中断，未自动重跑"
			case err != nil:
				state, reason, message = StateFailed, "tool-failed", "工具执行失败，后续步骤已停止"
				var cause *Error
				if errors.As(err, &cause) {
					reason, message = cause.Code, cause.Message
				}
				if reason == "outcome-unknown" || reason == "no-progress" {
					state = StateInterrupted
				}
			}
			m.finishLocked(r.ID, state, reason, message)
		}
	}
	if m.deps.StopHostProcesses != nil {
		m.deps.StopHostProcesses(r.ID)
	}
	if !execution.unresponsive || execution.deleted {
		delete(m.executions, r.ID)
		m.refreshLegacyLocked()
		m.signal()
	}
	// 取消、协议中断与关闭后的进程不复用；工具业务错误可继续下一任务。
	recycle := ctxErr != nil || errors.As(err, &interrupted) || m.blocked != ""
	if recycle {
		slot.process = nil
		m.setWorkerStateLocked(slot, "idle")
	}
	m.mu.Unlock()
	if recycle {
		_ = closeWorkerProcess(p)
	}
}

// recoverWorkerCheckpointLocked 返回是否已处理本次收尾；等待进程关闭时临时释放锁。
func (m *Manager) recoverWorkerCheckpointLocked(slot *workerSlot, p worker.Process, current Run, execution *executionState, err error) (bool, error) {
	var interrupted *worker.InterruptedError
	_, recoverErr := m.store.ChangeRun(context.Background(), current.ID, "continuous-worker-checkpoint", func(tx sessionstore.Tx, r *Run) error {
		if hstate.Terminal(r.Status) || r.PolicyFrozen || r.CancelRequestedAt != "" || r.SupersededByRunID != "" {
			return nil
		}
		unknown, e := unsettledRun(context.Background(), tx, r.ID)
		if e != nil {
			return e
		}
		if unknown {
			return nil
		}
		if m.ctx.Err() == nil && !execution.maintenance && errors.As(err, &interrupted) {
			if r.WorkerProgress != r.Usage.Calls {
				r.WorkerRestarts = 0
				r.WorkerProgress = r.Usage.Calls
			}
			if r.WorkerRestarts >= workerRestarts {
				return bad("no-progress", "执行进程已连续恢复三次，仍未取得新的工具执行事实；已保留检查点并停止重复重启，请检查进程故障后继续")
			}
			r.WorkerRestarts++
		}
		if e := interruptModelRequests(context.Background(), tx, r.ID, m.deps.Now()); e != nil {
			return e
		}
		r.Status, r.Phase = StateQueued, "recovering"
		return tx.Event(context.Background(), r, "recovery/worker-checkpoint", "", nil, nil)
	})
	if recoverErr != nil {
		return false, recoverErr
	}
	latest, e := readView(context.Background(), m.store).Get(context.Background(), current.ID)
	if e != nil || latest.Status != StateQueued {
		return false, nil
	}
	m.mu.Unlock()
	closeErr := closeWorkerProcess(p)
	m.mu.Lock()
	if closeErr != nil {
		m.executionUnresponsiveLocked(execution, "执行进程未确认回收，已停止派发以保护原检查点")
		m.finishLocked(execution.runID, StateInterrupted, "worker-stop-unconfirmed", "执行进程未确认回收，检查点已保存，须先核实原进程")
		return true, nil
	}
	delete(m.executions, execution.runID)
	m.refreshLegacyLocked()
	m.signal()
	slot.process = nil
	m.setWorkerStateLocked(slot, "idle")
	return true, nil
}

func processDone(p worker.Process) <-chan struct{} {
	if observed, ok := p.(interface{ Done() <-chan struct{} }); ok {
		return observed.Done()
	}
	return nil
}

func (m *Manager) finishLocked(id, state, reason, message string) {
	ctx := context.Background()
	_, err := m.store.ChangeRun(ctx, id, "finish", func(tx sessionstore.Tx, r *Run) error {
		if hstate.Terminal(r.Status) {
			return nil
		}
		if state == StateSucceeded {
			if r.CancelRequestedAt != "" {
				state, reason = StateCancelled, "cancelled"
			} else if workflowDriver(*r) == "agent" {
				execution := m.executionLocked(r.ID)
				if execution == nil || execution.agent == nil || !execution.agent.finalized {
					state, reason, message = StateInterrupted, "incomplete-run", "Agent 未完成收尾，运行结果未确认"
				}
			} else if r.WorkflowID == "" {
				var count int
				if err := tx.SucceededCallCount(ctx, id, &count); err != nil {
					return err
				}
				var taskJSON string
				if err := tx.TaskSnapshot(ctx, r.TaskID, &taskJSON); err != nil {
					return err
				}
				var t Task
				if err := json.Unmarshal([]byte(taskJSON), &t); err != nil {
					return err
				}
				if count != len(t.Steps) {
					state, reason, message = StateInterrupted, "incomplete-run", "Worker 未完成全部步骤，运行结果未确认"
				}
			}
		}
		if (state == StateFailed || state == StateInterrupted) && r.CancelRequestedAt == "" {
			if r.Recovery != nil && r.Recovery.Status == "correcting" {
				r.Recovery.Status, r.Recovery.Message = "exhausted", "本轮纠正或重试已结束，请查看具体原因和下一步"
			}
			if stop := budgetStopFor(*r, reason); stop != nil {
				r.BudgetStop = stop
				state = StateInterrupted
				message = "本轮额度已用完，进度已保存"
			}
		}
		r.Status = state
		if hstate.EvidenceRecoveryRun(*r) && state == StateCancelled {
			if r.Recovery != nil && r.Recovery.Status == "correcting" {
				r.Recovery.Status, r.Recovery.Message = "exhausted", "用户已停止本轮纠正，已取得的事实保留"
			}
			r.Report = nil
			r.FailureAnalysis = ""
		}
		if (state == StateCancelled || state == StateInterrupted && reason == "panel-update") && r.SessionID != "" && r.WorkflowID == "" {
			if err := tx.SaveStoppedReply(ctx, *r); err != nil {
				return err
			}
		}
		if state != StateSucceeded && r.SessionID != "" {
			r.MemoryStatus = "stale"
		}
		if state == StateSucceeded && workflowDriver(*r) == "agent" {
			if err := m.executionLocked(r.ID).agent.commitFinal(ctx, tx, r); err != nil {
				return err
			}
		}
		r.EndReason = reason
		r.EndedAt = stamp(m.deps.Now())
		if err := releaseWaitingResourceLeases(ctx, tx, id, r.EndedAt); err != nil {
			return err
		}
		if message != "" {
			r.Error = &Failure{Code: reason, Message: message}
		}
		if err := interruptCalls(ctx, tx, id, m.deps.Now()); err != nil {
			return err
		}
		return tx.Event(ctx, r, "run/"+state, "", nil, r.Error)
	})
	if err != nil {
		m.storageFailedLocked(err)
	}
}

func (m *Manager) SubscribeChatRun(runID string) (<-chan struct{}, func()) {
	if m.chatHub == nil || m.unsubCommits == nil {
		return nil, func() {}
	}
	return m.chatHub.subscribe(runID)
}

func (m *Manager) notifyChatRun(runID string) {
	if m != nil && m.chatHub != nil {
		m.chatHub.notifyRun(runID)
	}
}

func (m *Manager) notifyStoreCommit(runIDs []string) {
	if m == nil {
		return
	}
	m.maintenanceCommitSeq.Add(1)
	if runIDs == nil {
		m.chatHub.notifyAll()
		return
	}
	for _, id := range runIDs {
		m.notifyChatRun(id)
	}
}

// Close 可重复调用；调用者的 deadline 只限制等待，后台清理仍完整进行。
func (m *Manager) Close(ctx context.Context) error {
	m.closeOnce.Do(func() {
		updating := m.deps.DispatchGuard != nil && updateMaintenanceError(m.deps.DispatchGuard())
		m.mu.Lock()
		if updating && !m.storageError {
			m.interruptForMaintenanceLocked()
		}
		m.closed = true
		m.cancel()
		for _, execution := range m.executions {
			execution.cancel()
		}
		m.mu.Unlock()
		if m.unsubCommits != nil {
			m.unsubCommits()
		}
		m.chatHub.close()
		go func() {
			<-m.storageDone
			<-m.done
			<-m.taskDone
			<-m.taskCleanupDone
			<-m.maintenanceDone
			m.probes.Wait()
			close(m.closeDone)
		}()
	})
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-m.closeDone:
		return m.closeErr
	}
}
