import type { AgentMCPCatalogProjection, AgentCapabilityRevocationQuery, AgentCapabilityRevocationPage, AgentMCPServer, AgentMCPServerInput, AgentUpdateMCPServerInput, AgentSkill, AgentSkillFilePreview, AgentSkillImportInput, AgentSkillImportTask, RuntimePage } from '@elysian/contracts'
import type { ResourceSamplePoint, TimeRange } from './resourceMetrics'
import type {
  PanelCommit,
  PanelInfo,
  PanelPorts,
  PanelTask,
  PanelTaskReport,
  PanelUpdate,
  PanelUpdateChannel,
  PanelUpdateSource,
  PanelUpdateTarget,
} from '@elysian/contracts'
import type {
  WebsiteSource,
  WebsiteGitSourceInput,
  WebsiteDeploymentInput,
  WebsiteDeploymentTask,
  WebsiteBuildConfig,
  WebsiteDeploymentLogs,
} from '@elysian/contracts'
import type {
  AgentModelProfile,
  AgentModelService,
  AgentModelServiceInput,
  AgentModelDiscoveryInput,
  AgentDiscoveredModel,
  AgentUpdateModelServiceInput,
  AgentModelProfileInput,
  AgentRuntimeInfo,
  AgentUpdateModelProfileInput,
  Container,
  ContainerAction,
  ContainerApp,
  ContainerAppFile,
  ContainerBuildLogs,
  ContainerBuildPlan,
  ContainerBuildPreviewInput,
  ContainerBuildSubmitInput,
  ContainerBuildTask,
  ContainerCreateInput,
  ContainerCreateResult,
  ContainerRecreateConfig,
  ContainerRecreateInput,
  ContainerRecreatePatch,
  ContainerRecreatePreview,
  ContainerRecreateTask,
  ComposeCheckResult,
  ContainerImage,
  ImagePullProgress,
  DatabaseContainerEngine,
  DatabaseContainerInstance,
  DatabaseEngine,
  DatabaseInstance,
  DependencyProbeReport,
  ElysianEvent,
  Events,
  EventStreamHandlers,
  FileEntry,
  FileSearchResult,
  FirewallAdapter,
  FirewallPortSync,
  LoginLocationReport,
  LoginLogListQuery,
  LoginLogListReport,
  LogClearReport,
  LogListQuery,
  OperationLogListQuery,
  OperationLogListReport,
  PlatformLogCategory,
  PlatformMemorySample,
  RuntimeLogListReport,
  SshAdapter,
  Unsubscribe,
  UserAdapter,
  WebsiteAccessInput,
  WebsiteListReport,
  WebsiteProject,
  WebsiteProjectCreateInput,
  WebsiteProjectKind,
  WebsiteProjectUpdateInput,
  WebsiteProxyStatus,
  WebsiteRuntimeCatalogReport,
} from '@elysian/contracts'

/*
 * Web 侧适配接口。界面只依赖这些接口，不关心数据来自 mock、内存降级还是真实网关。
 * 这是整个前端唯一的测试接缝：页面测试在这里注入替代实现。
 */

export type ContainerLiveStatus = 'live' | 'connecting'

export interface EventsAdapter {
  subscribe(handlers: EventStreamHandlers & { onContainerStatus?: (status: ContainerLiveStatus) => void }): Unsubscribe
}

/** 演示 REPL 的执行结果；编辑、历史与候选展示由第三方组件承担。 */
export type MockCommandResult = { lines: readonly string[]; clear?: boolean; prompt?: string }

/** 终端会话的类别：本机 PTY 会话，或某个容器内的 exec 会话。 */
export type TerminalSessionKind = 'host' | 'container'

/**
 * 终端会话身份（ready／attached 帧的 session）。会话归面板管理员身份持有，
 * 不归任何登录会话：登出、顶替、过期只断开接管连接。containerId 只出现在容器会话上。
 */
export type HostTerminalSessionInfo = {
  id: string
  kind: TerminalSessionKind
  user: string
  hostLabel: string
  /** 仅容器会话：打开时路径里的容器标识（即容器列表的 id）。 */
  containerId?: string
  prompt?: string
}

/**
 * 接管现有会话的回执（attached 帧）。流偏移相对会话输出流起点、单调递增，前缀不计入。
 * - from：重放起点；等于本机请求的偏移即续传，更大则是全量重放（屏幕需从头重建）。
 * - end：接管时刻的流末端；重放阶段到 xterm 的已处理末端不小于它为止。
 * - prefixBytes：重放前缀的字节数；大于 0 时该连接上的第一个二进制消息整条是前缀。
 * - input：本连接是否持有输入权；own 为假时恒为假，取得输入权只能靠 claimInput。
 * - own：会话是否由本次登录创建；为假的会话默认只读，界面上称「非本次登录创建的会话」。
 */
export type TerminalAttachInfo = HostTerminalSessionInfo & {
  from: number
  end: number
  truncated: boolean
  prefixBytes: number
  cols: number
  rows: number
  attached: number
  input: boolean
  own: boolean
}

/**
 * 会话列表的一行（GET /api/terminals/sessions）。列表包含面板上全部仍在进行的会话，
 * 不限于本设备开过的；时间戳为 epoch 毫秒。不含 PID、凭据代次、登录会话 ID 与任何输出内容。
 * own 缺失或不是布尔时整份列表视为无效——不能默认当作本次登录创建。
 */
export type TerminalSessionSummary = {
  id: string
  kind: TerminalSessionKind
  user: string
  hostLabel: string
  containerId?: string
  createdAt: number
  lastActivityAt: number
  /** 会话当前的目标尺寸。 */
  cols: number
  rows: number
  /** 当前接管连接数。 */
  attached: number
  /** 进程是否尚未就绪。 */
  starting: boolean
  own: boolean
}

export type HostTerminalFrame =
  | { type: 'output'; data: Uint8Array }
  | { type: 'exit'; exitCode: number }
  /** 会话目标尺寸被另一条连接改变：把 xterm 调到该尺寸且不回发 resize。 */
  | { type: 'resized'; cols: number; rows: number }
  /** 接管连接数变化。 */
  | { type: 'peers'; attached: number }
  /** 本连接取得或失去输入权。 */
  | { type: 'control'; input: boolean }
export type HostTerminalCloseInfo = { code: number; reason: string }
export type HostTerminalHandlers = {
  onFrame: (sessionId: string, frame: HostTerminalFrame) => void
  onClose: (sessionId: string, info: HostTerminalCloseInfo) => void
}
export interface TerminalAdapter {
  readonly mode: 'pty' | 'repl'
  /** 新建会话；打开者直接持有输入权。 */
  connect(handlers: HostTerminalHandlers): Promise<HostTerminalSessionInfo>
  /**
   * 接管现有会话（本机或容器），从 offset 起续传。attach 本身不抢占输入权：
   * 会话由本次登录创建且没有输入连接时才直接持有，否则以只读接管，由 claimInput 申请。
   */
  attach(sessionId: string, offset: number, handlers: HostTerminalHandlers): Promise<TerminalAttachInfo>
  /** 申请成为本会话的输入连接（后到者优先）；只有明确的用户动作才调用。 */
  claimInput(sessionId: string): Promise<void>
  /** 列出面板上全部仍在进行的会话；失败抛中文错误。 */
  listSessions(): Promise<readonly TerminalSessionSummary[]>
  /** 结束会话；不存在或已结束时同样视为成功。 */
  endSession(sessionId: string): Promise<void>
  sendInput(sessionId: string, data: Uint8Array): Promise<void>
  resize(sessionId: string, cols: number, rows: number): Promise<void>
  acknowledge(sessionId: string, bytes: number): void
  executeCommand?(sessionId: string, command: string): Promise<MockCommandResult>
  completions?(sessionId: string, input: string): readonly string[]
  /** 只离开：关闭本条的接管连接，会话本身保留，可再次 attach。 */
  disconnect(sessionId: string): Promise<void>
  cancelConnect?(): void
}

/**
 * 容器域适配接口。Docker 运行时由 HTTP adapter 接 Docker Engine，
 * 本地开发由 mock 改写内存数据集；状态变化同经 container/updated 事件推回。
 */
export type ContainerHostPolicy = {
  mountRoot: string
  reservedPorts: readonly number[]
}

/** 镜像源测速结果：限量下载样本的耗时与字节；ok=false 时 reason 为中文可操作原因。 */
export type RegistryProbeResult = {
  ok: boolean
  elapsedMs?: number
  bytes?: number
  reason?: string
}

export type ImageRegistryPreset = {
  id: string
  label: string
  url: string
  note?: string
}

export interface ContainerAdapter {
  listRegistryPresets(signal?: AbortSignal): Promise<readonly ImageRegistryPreset[]>
  list(): Promise<readonly Container[]>
  listImages(): Promise<readonly ContainerImage[]>
  /** 查询当前镜像源中的仓库名；目录不可用时 searchable=false，仍可手动输入。 */
  searchImageNames(term: string, registry?: string, signal?: AbortSignal): Promise<{ names: readonly string[]; searchable: boolean }>
  /** 查询选定仓库的公开版本标签；不可列出时仍允许手动输入引用。 */
  imageTags(name: string, registry?: string, signal?: AbortSignal): Promise<{ tags: readonly string[]; searchable: boolean }>
  /** 限量下载样本测镜像源带宽；只由用户点击触发，结果不持久化。 */
  probeRegistry(registry: string, signal?: AbortSignal): Promise<RegistryProbeResult>
  /** Docker 运行时读取挂载根与保留端口；mock 返回演示策略。 */
  createPolicy(): Promise<ContainerHostPolicy>
  readonly terminalMode: 'pty' | 'repl'
  /** 在该容器内新建会话（首帧 open）；打开者直接持有输入权。 */
  connectTerminal(containerId: string, handlers: HostTerminalHandlers): Promise<HostTerminalSessionInfo>
  /**
   * 接管现有会话（本机或容器），从 offset 起续传，与本机域的 attach 共用同一端点与语义：
   * 不抢占输入权，由 claimTerminalInput 申请。这条连接归容器域适配器所有，
   * 其后的输入、尺寸、确认与申请都经容器域的方法发出。
   */
  attachTerminal(sessionId: string, offset: number, handlers: HostTerminalHandlers): Promise<TerminalAttachInfo>
  sendTerminalInput(sessionId: string, data: Uint8Array): Promise<void>
  resizeTerminal(sessionId: string, cols: number, rows: number): Promise<void>
  acknowledgeTerminal(sessionId: string, bytes: number): void
  /** 申请成为本会话的输入连接（后到者优先）；只有明确的用户动作才调用。 */
  claimTerminalInput(sessionId: string): Promise<void>
  executeTerminalCommand?(sessionId: string, command: string): Promise<MockCommandResult>
  terminalCompletions?(sessionId: string, input: string): readonly string[]
  /** 只离开：关闭本条的接管连接，会话本身保留。 */
  disconnectTerminal(sessionId: string): Promise<void>
  /** 结束会话（与本机域的 endSession 是同一个动作）；不存在或已结束时同样视为成功。 */
  endTerminal(sessionId: string): Promise<void>
  cancelTerminalConnect?(): void
  /** 请求容器动作（启动/停止/重启）：Docker 运行时落到真实容器，本地演示改写内存数据集。 */
  requestAction(containerId: string, action: ContainerAction): Promise<Container>
  /** 仅删除符合条件的停止态容器，不删除镜像或挂载卷。 */
  removeContainer(containerId: string): Promise<void>
  /** 创建容器：Docker 运行时创建真实容器，本地演示追加内存数据集并推 container/created。 */
  create(input: ContainerCreateInput): Promise<ContainerCreateResult>
  recreateConfig?(id: string, signal?: AbortSignal): Promise<ContainerRecreateConfig>
  previewRecreate?(id: string, patch: ContainerRecreatePatch): Promise<ContainerRecreatePreview>
  submitRecreate?(input: ContainerRecreateInput): Promise<ContainerRecreateTask>
  recreateTask?(requestId: string, signal?: AbortSignal): Promise<ContainerRecreateTask>
  /**
   * 容器工作区：随容器一起上传的配置文件的存放、内容读写、compose 路径自检
   * 与镜像构建（ADR-0021）。面板只落盘并回显真实路径，不执行 docker compose；
   * 镜像构建经 Docker Engine 的 /build 接口异步执行，compose up 不做。
   */
  /** 列全部工作区（含当场扫出的文件清单）。 */
  listApps(): Promise<readonly ContainerApp[]>
  /** 建工作区：标识与展示名按服务端同一规则校验，重名回中文错误。 */
  createApp(input: { slug: string; displayName: string }): Promise<ContainerApp>
  /** 删工作区：连目录一起删，调用方必须已就绝对路径取得二次确认；活跃构建任务期间被拒。 */
  removeApp(slug: string): Promise<void>
  /** 上传单个文件（覆盖同名）；file 是浏览器 File 对象或等价的可读流来源。 */
  uploadAppFile(slug: string, path: string, file: Blob): Promise<ContainerAppFile>
  removeAppFile(slug: string, path: string): Promise<void>
  /** 读文本文件全文；非 UTF-8 或超限回中文错误。 */
  readAppContent(slug: string, path: string): Promise<{ path: string; content: string; file: ContainerAppFile }>
  /** 覆盖写文本文件。 */
  writeAppContent(slug: string, path: string, content: string): Promise<ContainerAppFile>
  /** 对某个 compose 文件做引用路径自检；结果是保守扫描，coverage 字段说明范围。 */
  checkCompose(slug: string, path: string): Promise<ComposeCheckResult>
  /** 构建预览（只读不构建）：路径校验、上下文统计、FROM 镜像源静态校验与占用回查。 */
  previewAppBuild(slug: string, input: ContainerBuildPreviewInput): Promise<ContainerBuildPlan>
  /** 提交构建任务（202）：requestId 同参幂等返回原任务，同工作区活跃任务唯一。 */
  submitAppBuild(slug: string, input: ContainerBuildSubmitInput): Promise<ContainerBuildTask>
  /** 列该工作区的构建任务，按创建时间倒序。 */
  listAppBuilds(slug: string): Promise<readonly ContainerBuildTask[]>
  /** 读单个构建任务；不存在抛中文错误。 */
  getAppBuild(slug: string, taskId: string): Promise<ContainerBuildTask>
  /** 分页读构建日志：offset 为已读字节，单次最多 64 KiB。 */
  getAppBuildLogs(slug: string, taskId: string, offset: number): Promise<ContainerBuildLogs>
  /** 取消活跃构建任务（排队中直接取消，构建中取消引擎流）；已终态抛中文错误。 */
  cancelAppBuild(slug: string, taskId: string): Promise<void>
  /** 删除镜像：仅允许删除未被引用的镜像；Docker 运行时删除真实镜像，本地演示改写内存数据集。 */
  removeImage(imageId: string): Promise<void>
  /** 拉取镜像并回报进度；取消信号关闭真实拉取连接，本地演示停止且不生成新镜像。 */
  pullImage(input: { name: string; tag: string; registry?: string }, onProgress?: (progress: ImagePullProgress) => void, signal?: AbortSignal): Promise<ContainerImage>
  /**
   * 容器状态 SSE：Docker 运行时订阅 /api/docker/events；mock 立即上报 live 并返回空退订
   * （采样仍由 gateway 的 containerEvents.wrap 负责）。
   */
  watchLive(handlers: {
    onEvent: (event: ElysianEvent) => void
    onStatus: (status: ContainerLiveStatus) => void
  }): Unsubscribe
}

/**
 * 创建数据库的输入：表单收集后经 adapter 提交；Docker 运行时由 HTTP adapter 落地。
 * 分两支——容器行由面板初始化数据库容器（管理员凭据由服务端生成并存入登记，
 * 客户端不收集任何账号）；文件型（SQLite）只是一个本地文件，没有容器也没有账号；
 * 真实 SQLite 的路径与大小由服务端决定。
 */
export type DatabaseCreateContainerInput = {
  kind: 'container'
  engine: DatabaseContainerEngine
  /** 数据库版本标签；拒绝 latest 与变体标签。 */
  versionTag: string
  /** 新容器名。 */
  containerName: string
  /** 本地镜像的完整 ID（先经容器域拉取，再提交创建）。 */
  imageId: string
  accessScope: 'localhost' | 'container-network' | 'any-host'
  /** any-host 档的宿主端口。 */
  hostPort?: number
  /** any-host 档的公开访问确认。 */
  confirmPublic?: boolean
}

export type DatabaseCreateFileInput = {
  kind: 'file'
  engine: DatabaseEngine
  /** 数据库名，取文件名去掉扩展名。 */
  name: string
  /** SQLite 文件来源：上传既有文件或新建空库；路径与大小由服务端决定。 */
  origin: 'uploaded' | 'created'
  /** 上传时必须带真实浏览器文件；新建空库不带。 */
  file?: File
}

export type DatabaseCreateInput = DatabaseCreateContainerInput | DatabaseCreateFileInput

/** 数据库区适配接口：Docker 运行时走 HTTP（容器行与 SQLite 文行共用同源前缀）。 */
/** 数据库创建结果：实例之外带回任意主机访问端口的防火墙自动开放事实（其他场景为 null）。 */
export type DatabaseCreateResult = {
  instance: DatabaseContainerInstance | DatabaseInstance
  firewallPort: FirewallPortSync | null
}

export type DatabaseLogicalCreateInput = { database: string; username?: string; requestId: string }
export type DatabaseLogicalTask = {
  action?: 'create-instance' | 'delete-instance' | 'delete-logical'
  id: string; instanceId: string; requestId: string; database: string
  state: 'running' | 'succeeded' | 'failed' | 'unknown'; updatedAt: string; message?: string
}

export interface DatabaseAdapter {
  /** 数据库容器行：以 Docker 容器清单为事实源、按数据库镜像筛选。 */
  list(): Promise<readonly DatabaseContainerInstance[]>
  /** SQLite 文件行。 */
  listSqlite(): Promise<readonly DatabaseInstance[]>
  sqliteFileCount(signal?: AbortSignal): Promise<number>
  /** 创建数据库容器或 SQLite 文件；任意主机访问的端口自动开放结果随实例带回。 */
  create(input: DatabaseCreateInput, onProgress?: (percent: number) => void): Promise<DatabaseCreateResult>
  /** 删除 SQLite 文件（连待处理登记与残留文件一并清理）。 */
  removeSqlite(fileId: string): Promise<void>
  /** 删除数据库容器及其专属卷，并清整组登记；服务端核验容器与卷五元标签、镜像与挂载。 */
  removeContainer(containerId: string, volumeName: string): Promise<void>
  createLogical(containerId: string, input: DatabaseLogicalCreateInput): Promise<DatabaseLogicalTask>
  removeLogical(containerId: string, logicalId: string): Promise<void>
  resetPassword(containerId: string, logicalId?: string): Promise<void>
  listLogicalTasks(containerId: string, requestId?: string, signal?: AbortSignal): Promise<readonly DatabaseLogicalTask[]>
  reconcileLogical(containerId: string, taskId: string): Promise<DatabaseLogicalTask>
  /**
   * 读取面板登记的凭据；只直读登记，不做任何登录验证。省略 target 时返回实例的管理员凭据，
   * 给出时返回 Agent 在该实例里创建的某个逻辑库用户的凭据。
   */
  reveal(containerId: string, target?: { database: string; username: string }): Promise<{ username: string; password: string }>
  /**
   * 用用户填写的管理员凭据核验后接管自装容器：只登记，不改容器与数据。
   * 核验失败时抛中文错误，不留下登记。
   */
  adopt(containerId: string, credentials: { username: string; password: string }): Promise<DatabaseContainerInstance>
  /** 解除接管：只删登记，不动容器与数据；受管实例拒绝。 */
  releaseAdoption(containerId: string): Promise<void>
  /** 纯 Docker 事实核对容器行（容器存在、运行中、镜像匹配、专属卷挂载）；通过后清除 needs-attention。 */
  reconcile(containerId: string): Promise<DatabaseContainerInstance>
  /** 核对 SQLite 文件行。 */
  reconcileSqlite(fileId: string): Promise<DatabaseInstance>
  /** 仅容器已不存在时清整组登记（不删容器与卷）；容器仍在时服务端拒绝。 */
  forget(containerId: string): Promise<void>
  /** 清理 SQLite 待处理登记。 */
  forgetSqlite(fileId: string): Promise<void>
  /** 下载一致性 SQLite 快照；失败（含会话过期）抛中文错误，不再静默下载错误 JSON。 */
  downloadSqlite(fileId: string): Promise<void>
}

/**
 * 防火墙区适配接口。已上提 @elysian/contracts（security/firewall.ts）——server 侧服务层
 * 与 web 侧 adapter 共用同一接口定义，这里 re-export 保持所有消费方 import 路径不变。
 */
export type { FirewallAdapter } from '@elysian/contracts'

/**
 * 日志接缝：平台运行日志、操作日志与登录日志的读取，加一个按类别的清空。
 * 三类在容器内走真实 HTTP（服务端写 `~/.Elysian/logs/platform/`，界面读同一份文件）；
 * 宿主机本地开发仍读内存种子。两种实现跑同一套契约断言（logsAdapterContract）。
 */
export interface LogsAdapter {
  /** 读取平台运行日志（时间倒序，最新在最上，含截断与存储统计）。 */
  runtimeLog(query?: LogListQuery): Promise<RuntimeLogListReport>
  /** 读取平台登录日志（时间倒序，含截断标记）。 */
  loginLogs(query?: LoginLogListQuery): Promise<LoginLogListReport>
  /** 按公网 IP 去重获取全部留存登录记录的归属地。 */
  refreshLoginLocations(signal?: AbortSignal): Promise<LoginLocationReport>
  /** 修改面板级在线归属地设置，返回已保存的开关值。 */
  setOnlineLocation(enabled: boolean): Promise<boolean>
  /** 读取平台操作日志（时间倒序，含截断与存储统计）。 */
  operationLogs(query?: OperationLogListQuery): Promise<OperationLogListReport>
  /**
   * 清空一个类别的日志，返回已删除的事实（不可恢复）。
   * 清空动作本身会留下一条留痕：该类别最多剩一条记录，且必须是本次清空的留痕。
   */
  clearLogs(category: PlatformLogCategory): Promise<LogClearReport>
}

/**
 * 密钥可归属的主机账号（轻量清单）。定义已上提 @elysian/contracts（security/ssh.ts），
 * 这里 re-export 保持消费方 import 路径不变；语义见契约侧 JSDoc。
 */
export type { SshKeyAccount } from '@elysian/contracts'

/**
 * SSH 区适配接口。已上提 @elysian/contracts（security/ssh.ts）——server 侧服务层
 * 与 web 侧 adapter 共用同一接口定义，这里 re-export 保持所有消费方 import 路径不变。
 */
export type { SshAdapter } from '@elysian/contracts'

/**
 * 主机账号适配接口。已上提 @elysian/contracts（security/users.ts）——server 侧服务层
 * 与 web 侧 adapter 共用同一接口定义，这里 re-export 保持所有消费方 import 路径不变。
 */
export type { UserAdapter } from '@elysian/contracts'

/**
 * 网站部署适配接口。mock 实现服务宿主机本地开发（内存演示数据集）；
 * Docker 运行时经同源 HTTP（/api/websites）落真实容器、站点目录与反向代理，
 * 两种实现对同一套契约断言复跑——这就是「mock 可替换」的验证方式。
 */
/** 创建与访问方式切换的结果：项目之外带回直连端口的防火墙自动开放事实（不联动场景为 null）。 */
export type WebsiteMutateResult = {
  project: WebsiteProject
  firewallPort: FirewallPortSync | null
}

export interface WebsiteDeploymentsAdapter {
  archive(file: File, mode: 'source' | 'artifact', signal?: AbortSignal): Promise<WebsiteSource>
  git(input: WebsiteGitSourceInput, signal?: AbortSignal): Promise<WebsiteSource>
  source(id: string, signal?: AbortSignal): Promise<WebsiteSource>
  discardSource(id: string): Promise<void>
  submit(input: WebsiteDeploymentInput): Promise<WebsiteDeploymentTask>
  list(): Promise<readonly WebsiteDeploymentTask[]>
  task(id: string): Promise<WebsiteDeploymentTask>
  logs(id: string, offset: number): Promise<WebsiteDeploymentLogs>
  cancel(id: string): Promise<void>
  resume(id: string, config: WebsiteBuildConfig): Promise<WebsiteDeploymentTask>
  rollback(projectId: string): Promise<WebsiteDeploymentTask>
}

export interface WebsitesAdapter {
  /** 旧 adapter 可缺省；生产与标准 mock 均提供完整部署接缝。 */
  deployment?: WebsiteDeploymentsAdapter
  runtimeCatalog(signal?: AbortSignal): Promise<WebsiteRuntimeCatalogReport>
  /** 全部项目附带反向代理通道状态：列表读取时探测一次，读端点无副作用。 */
  list(): Promise<WebsiteListReport>
  /** 新建项目：新建即已停止、无证书；名称跨类型全局唯一（站点目录只由名称推导）。 */
  create(kind: WebsiteProjectKind, input: WebsiteProjectCreateInput): Promise<WebsiteMutateResult>
  /** 修改项目备注与到期时间。 */
  update(projectId: string, input: WebsiteProjectUpdateInput): Promise<WebsiteProject>
  /** 切换直连或域名访问，并可更换证书。 */
  setAccess(projectId: string, access: WebsiteAccessInput): Promise<WebsiteMutateResult>
  /** 删除项目：停容器、回收反向代理路由、删容器与站点目录、删登记；不幂等。 */
  remove(projectId: string): Promise<void>
  /** 启动或停止项目：每个项目的独立运行容器启停。 */
  setRunning(projectId: string, running: boolean): Promise<WebsiteProject>
  /** 项目运行日志：读取项目容器日志。 */
  logs(projectId: string): Promise<readonly string[]>
  /**
   * 域级对账：从登记全量重新生成并下发反向代理配置，返回下发后的通道状态。
   * 覆盖「降级期间创建了域名站点、通道恢复后路由未下发」与「配置漂移」两个场景。
   */
  reconcileProxy(): Promise<WebsiteProxyStatus>
}

/** 页面级访问区域。权限只做到这一粒度，本阶段不实现更细的权限模型。 */
export type PageArea =
  | 'dashboard'
  | 'security'
  | 'containers'  | 'databases'
  | 'files'
  | 'logs'
  | 'terminals'
  | 'websites'
  | 'incidents'
  | 'agent'
  | 'runs'
  | 'skills'
  | 'approvals'
  | 'audit'
  | 'settings'

/** 下载准备结果。ID 仅在当前登录会话中短时有效，不代替登录凭据。 */
export type FileDownload = { id: string; name: string; sizeBytes: number; expiresAt: string }

/** 上传前核对的目标状态；token 由服务端绑定路径、大小与目标版本。 */
export type FileUploadCheck = {
  state: 'create' | 'replace'
  token: string
  existing?: FileEntry
}

export type FileUploadOptions = {
  signal?: AbortSignal
  onProgress?: (percent: number) => void
}

/** 文件管理接缝：真实运行时走同源 API，本地演示只修改内存目录树。 */
export interface FilesAdapter {
  prepareDownload(path: string, signal?: AbortSignal): Promise<FileDownload>
  /** 交给浏览器下载管理器；后续 HTTP 错误通过回调通知，不宣称保存完成。 */
  startDownload(download: FileDownload, onError?: (error: Error) => void): void
  checkUpload(dirPath: string, name: string, sizeBytes: number, signal?: AbortSignal): Promise<FileUploadCheck>
  uploadFile(dirPath: string, file: File, check: FileUploadCheck, overwrite: boolean, options?: FileUploadOptions): Promise<FileEntry>
  /**
   * 列出一个目录的直接子项。路径须为归一化后的绝对路径；
   * 不承诺任何顺序，排序由界面决定；目录不存在时抛出中文错误。
   */
  list(dirPath: string): Promise<readonly FileEntry[]>
  /**
   * 递归统计一个目录的总大小（字节）。目录大小不在列举里给出——
   * 累计求和代价大，由界面按需触发；真实实现可能明显耗时，界面须有等待状态。
   */
  size(dirPath: string): Promise<number>
  /** 复制一个条目到目标目录。目标重名时自动加「 副本」后缀，返回新条目。 */
  copyEntry(srcPath: string, destDirPath: string): Promise<FileEntry>
  /** 移动一个条目到目标目录。目标与源所在目录相同、或把目录移进它自己内部时报错。 */
  moveEntry(srcPath: string, destDirPath: string): Promise<FileEntry>
  /** 重命名一个条目。名称非法或与同级条目重名时报错，返回重命名后的条目。 */
  renameEntry(path: string, newName: string): Promise<FileEntry>
  /** 把一个条目压缩成同级的「名称.tar.gz」，返回新条目；同级已有同名压缩包时报错。 */
  compressEntry(path: string): Promise<FileEntry>
  /** 改一个条目的权限与所有者；recursive 为真时连同全部后代一起改。 */
  chmod(path: string, input: FilePermissionInput): Promise<void>
  /**
   * 按关键词在全树范围搜索目录与文件。名称与所在路径参与匹配，
   * 口径由契约的 matchesFilePath 定义；空关键词返回空数组。
   * 遍历方式不属于契约，由服务端实现。
   */
  search(keyword: string): Promise<readonly FileSearchResult[]>
}

/** 权限变更：模式为三位八进制，所有者为系统账号名。 */
export type FilePermissionInput = {
  mode: string
  owner: string
  /** 只对目录有意义：连同全部后代一起改。 */
  recursive: boolean
}

/** 会话运行模式：demo 为本地无后端演示（恒放行不强制登录），real 为真实服务端会话。 */
export type SessionMode = 'demo' | 'real'

/** 会话探测结果（GET /api/auth/session）：真实模式由服务端判定，演示模式恒放行。 */
export type SessionStatus = {
  /** demo：本地无后端演示，恒放行不强制登录；real：真实会话。 */
  mode: SessionMode
  authenticated: boolean
  /** 当前已登录身份；未登录不返回。旧服务缺失时兼容默认管理员。 */
  username?: string
  /** 服务端开发固定账号当前可用（仅 real 模式可能为 true）。 */
  devAccount: boolean
  /** 服务端裁决过的回跳地址（仅请求带 returnTo 时回答）：null 表示被拦截，undefined 表示未回答。 */
  returnTo?: string | null
}

/** 活跃会话列表的一行（GET /api/auth/sessions）：不含会话 id（不透明凭据不下发），也没有设备信息（服务端不采集）。 */
export type SessionListRow = {
  /** 会话创建时间（ISO 字符串）。 */
  createdAt: string
  /** 最近一次使用时间（ISO 字符串，服务端滑动窗口的基准）。 */
  lastUsedAt: string
  /** 是否为发起本次请求的当前会话。 */
  current: boolean
}

/** 修改面板密码的输入：三个口令字段只经请求体直达服务端，不进任何日志。 */
export type PanelPasswordChangeInput = {
  currentPassword: string
  newPassword: string
  confirmNewPassword: string
}

export type PanelUsernameChangeInput = {
  newUsername: string
  currentPassword: string
}

/**
 * 会话与权限接缝。`canView` 是页面级权限占位（未来策略接缝）；
 * 登录鉴权走 `status`/`login`/`logout`：Docker 运行时经 /api/auth 承载真实会话，
 * 演示模式（mock、本地无后端）不强制登录。
 */
export interface SessionAdapter {
  canView(area: PageArea): Promise<boolean>
  /** 探测当前会话；带 returnTo 时同时请求服务端裁决回跳地址；passive 后台检查不延长空闲期限。服务端不可达或响应无效时抛中文错误。 */
  status(returnTo?: string, options?: { passive?: boolean }): Promise<SessionStatus>
  /** 登录（用户名 + 密码，Cookie 由服务端下发）；失败抛中文 Error（如「用户名或密码错误」），成功无返回。 */
  login(username: string, password: string): Promise<void>
  /** 登出并清除会话 Cookie；幂等。 */
  logout(): Promise<void>
  /** 列出活跃会话（含当前会话标记），按最近活跃倒序；real 模式经 GET /api/auth/sessions。 */
  listSessions(): Promise<readonly SessionListRow[]>
  /** 修改面板密码：成功后全部会话按 pwdEpoch 语义失效、当前会话 Cookie 一并清除；失败抛中文 Error。 */
  changePassword(input: PanelPasswordChangeInput): Promise<void>
  /** 修改用户名；成功后全部旧会话失效，当前 Cookie 清除。 */
  changeUsername(input: PanelUsernameChangeInput): Promise<void>
  /** 退出除当前会话外的全部活跃会话；成功后重列会话只剩当前会话。 */
  logoutOtherSessions(): Promise<void>
}

/** 按时间窗读取资源指标历史；Docker 运行时由同源持久化提供，本地开发使用内存缓冲。 */
export interface ResourceHistoryAdapter {
  list(range: TimeRange): Promise<readonly ResourceSamplePoint[]>
}

/** 主机运行负载（1/5/15 分钟均值）与资源采样事件使用同一形状。 */
export type SystemLoad = Events['resource/sample']['load']

/** 面板进程内存，与主机负载及仪表盘采样口径独立。 */
export interface PlatformMemoryAdapter {
  read(signal?: AbortSignal): Promise<PlatformMemorySample>
}

/**
 * 宿主依赖检测接缝：现场探测宿主 Docker Engine 与 Caddy 管理通道的就绪性。
 * Docker 运行时经同源 HTTP（/api/platform/dependencies，服务端每次请求现场探测、
 * 结果不吃缓存）；mock 实现恒双 ok（本地开发是演示模式，宿主依赖状态只属于
 * Docker 运行时的真实场景）。探测失败由消费方静默降级，不伪装成依赖缺失。
 */
export interface DependenciesAdapter {
  /** 现场探测宿主 Docker 与 Caddy 通道；mock 实现恒双 ok（演示模式）。 */
  probe(): Promise<DependencyProbeReport>
}

/** 模型设置所需的 Agent 内核就绪报告。 */
export interface AgentRuntimeAdapter {
  runtime(signal?: AbortSignal): Promise<AgentRuntimeInfo>
}

/** 系统设置中的模型目录与服务配置。 */
export interface ModelSettingsAdapter {
  discoverModels(input: AgentModelDiscoveryInput, signal?: AbortSignal): Promise<readonly AgentDiscoveredModel[]>
  listModelServices(signal?: AbortSignal): Promise<readonly AgentModelService[]>
  createModelService(input: AgentModelServiceInput): Promise<AgentModelService>
  updateModelService(serviceId: string, input: AgentUpdateModelServiceInput): Promise<AgentModelService>
  listModelProfiles(signal?: AbortSignal): Promise<readonly AgentModelProfile[]>
  createModelProfile(input: AgentModelProfileInput): Promise<AgentModelProfile>
  /** 更新产生新修订（body 携带 expectedRevision；凭据省略沿用、空串清除）。 */
  updateModelProfile(profileId: string, input: AgentUpdateModelProfileInput): Promise<AgentModelProfile>
}

export interface PanelAdapter {
 preflightUpdate(target: PanelUpdateTarget): Promise<import('@elysian/contracts').PanelUpdatePreflight>
 info(signal?: AbortSignal): Promise<PanelInfo>
 checkUpdate(channel: PanelUpdateChannel, source: PanelUpdateSource): Promise<PanelUpdate>
 /** 更新日志：列所选更新来源最近的提交，只读上游，不改动面板状态。 */
 commits(channel: PanelUpdateChannel, source: PanelUpdateSource): Promise<PanelCommit[]>
 ports(value: PanelPorts, requestId: string): Promise<PanelTask>
 restart(requestId: string): Promise<PanelTask>
 update(target: PanelUpdateTarget, requestId: string): Promise<PanelTask>
 retryCLIRegistration(id: string): Promise<PanelTask>
 /** 只对下载阶段失败的更新任务重新下载安装包，沿用原任务并跳过运行环境检查。 */
 retryDownload(id: string): Promise<PanelTask>
 task(id: string, offset?: number, signal?: AbortSignal): Promise<PanelTaskReport>
 taskByRequest(requestId: string, signal?: AbortSignal): Promise<PanelTask | null>
 ready(origin: string, id: string, signal?: AbortSignal): Promise<boolean>
}

export interface AgentExtensionsAdapter {
  createMcpProbeRequest(serverId: string, input: { revision: number; requestId: string }): Promise<import('@elysian/contracts').AgentMCPProbeRequest>
  getMcpProbeRequest(id: string, signal?: AbortSignal): Promise<import('@elysian/contracts').AgentMCPProbeRequest>
  decideMcpProbeRequest(id: string, input: import('@elysian/contracts').AgentMCPProbeDecision): Promise<import('@elysian/contracts').AgentMCPProbeRequest>
  cancelMcpProbeRequest(id: string, input: { requestId: string }): Promise<import('@elysian/contracts').AgentMCPProbeRequest>
  listSkills(signal?: AbortSignal): Promise<readonly AgentSkill[]>
  getSkill(skillId: string, revision?: number, signal?: AbortSignal): Promise<AgentSkill>
  /** Immutable revision only; binary and over-limit files return a descriptive preview state. */
  getSkillFile(skillId: string, revision: number, path: string, signal?: AbortSignal): Promise<AgentSkillFilePreview>
  listCapabilityRevocations(query?: AgentCapabilityRevocationQuery, signal?: AbortSignal): Promise<AgentCapabilityRevocationPage>
  setSkillEnabled(skillId: string, expectedRevision: number, enabled: boolean): Promise<AgentSkill>
  /** 删除技能（revision 走查询参数；登记容量触顶后的板内自助清理入口）。 */
  deleteSkill(skillId: string, revision: number): Promise<void>
  listSkillImports(query?: { cursor?: string; limit?: number }, signal?: AbortSignal): Promise<RuntimePage<AgentSkillImportTask>>
  /** 导入异步任务：JSON 来源直接提交；archive 存在时按 multipart（metadata+archive 两段）。 */
  createSkillImport(input: AgentSkillImportInput, archive?: Blob): Promise<AgentSkillImportTask>
  getSkillImport(importId: string, signal?: AbortSignal): Promise<AgentSkillImportTask>
  cancelSkillImport(importId: string): Promise<AgentSkillImportTask>
  /** 删除已达终态的导入记录。 */
  deleteSkillImportRecord(importId: string): Promise<void>
  listMcpServers(signal?: AbortSignal): Promise<readonly AgentMCPServer[]>
  createMcpServer(input: AgentMCPServerInput): Promise<AgentMCPServer>
  /** 详情（revision 必填正整数）。 */
  getMcpServer(serverId: string, revision: number, signal?: AbortSignal): Promise<AgentMCPServer>
  updateMcpServer(serverId: string, input: AgentUpdateMCPServerInput): Promise<AgentMCPServer>
  /** 现场探测（revision 必填）：受撤销表与派发守卫约束；结果未知的租约走审批域核实。 */
  probeMcpServer(serverId: string, revision: number): Promise<AgentMCPCatalogProjection>
  /** 读取已固定目录（revision 必填，digest 可选校验）。 */
  getMcpCatalog(serverId: string, revision: number, digest?: string, signal?: AbortSignal): Promise<AgentMCPCatalogProjection>
}

export type RootDiskUsage = { usedBytes: number; totalBytes: number }

export interface ElysianGateway {
  agentExtensions: AgentExtensionsAdapter
  agentConversation: import('./agentChat').AgentConversationAdapter
  modelSettings: ModelSettingsAdapter
  agentRuntime: AgentRuntimeAdapter
 panel: PanelAdapter
  session: SessionAdapter
  events: EventsAdapter
  containers: ContainerAdapter
  databases: DatabaseAdapter
  firewall: FirewallAdapter
  ssh: SshAdapter
  users: UserAdapter
  files: FilesAdapter
  logs: LogsAdapter
  terminals: TerminalAdapter
  websites: WebsitesAdapter
  resources: ResourceHistoryAdapter
  platformMemory: PlatformMemoryAdapter
  platformDisk: { readRoot(signal?: AbortSignal): Promise<RootDiskUsage> }
  dependencies: DependenciesAdapter
}
