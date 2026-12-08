import { createHttpAgentExtensionsAdapter } from '../http/agent/agentExtensionsHttpAdapter'
import { AgentExtensionsMockAdapter } from './agent/agentExtensionsMockAdapter'
import { mockPanelAdapter } from './panelMock'
import { createHttpPanelAdapter } from '../http/panelHttpAdapter'
import type { ElysianGateway } from '../../contracts/adapters'
import { createMockDataset } from './dataset'
import { MockContainerAdapter } from './containerMockAdapter'
import { MockDependenciesAdapter } from './dependenciesMockAdapter'
import { MockFilesAdapter } from './filesMockAdapter'
import { MockFirewallAdapter } from './firewallMockAdapter'
import { MockLogsAdapter } from './logsMockAdapter'
import { createInMemoryEventsAdapter } from './memoryEventsAdapter'
import { MockSessionAdapter } from './sessionMockAdapter'
import { MockSshAdapter } from './sshMockAdapter'
import { MockUserAdapter } from './usersMockAdapter'
import { MockWebsitesAdapter } from './websitesMockAdapter'
import { createResilientEventsAdapter } from '../sse/eventsAdapter'
import { sharedSubscription } from '../sse/sharedSubscription'
import type { ElysianEvent, EventStreamStatus } from '@elysian/contracts'
import { createContainerEventsLayer } from './containerEvents'
import { createHttpLogsAdapter } from '../http/logsHttpAdapter'
import { MockTerminalAdapter } from './terminalAdapter'
import { MockResourceHistoryAdapter } from './resourceHistoryAdapter'
import { createHttpResourceHistoryAdapter } from '../http/resourceHistoryAdapter'
import { createHttpFirewallAdapter } from '../http/firewallHttpAdapter'
import { createHttpSshAdapter } from '../http/sshHttpAdapter'
import { createHttpUsersAdapter } from '../http/usersHttpAdapter'
import { createHttpFilesAdapter } from '../http/filesHttpAdapter'
import { createHttpContainersAdapter } from '../http/containersHttpAdapter'
import { createHttpWebsitesAdapter } from '../http/websitesHttpAdapter'
import { createHttpDependenciesAdapter } from '../http/dependenciesHttpAdapter'
import { createHttpPlatformMemoryAdapter } from '../http/platformMemoryAdapter'
import { createHttpPlatformDiskAdapter } from '../http/platformDiskAdapter'
import { createHttpSessionAdapter } from '../http/sessionHttpAdapter'
import { createTerminalWsAdapter } from '../http/terminalWsAdapter'
import { createHttpDatabaseAdapter } from '../http/databaseHttpAdapter'
import { createHttpModelSettingsAdapter } from '../http/agent/modelSettingsHttpAdapter'
import { ModelSettingsMockAdapter } from './agent/modelSettingsMockAdapter'
import { demoAgentRuntimeInfo } from './agent/agentRuntimeMock'
import { createHttpAgentRuntimeAdapter } from '../http/agent/agentRuntimeAdapter'
import { createHttpAgentConversationAdapter, createUnavailableAgentConversationAdapter } from '../http/agent/agentConversationHttpAdapter'
import { createAgentHttpClient } from '../http/agent/agentShared'
import type { ContainerAdapter, ContainerLiveStatus, EventsAdapter, TerminalAdapter } from '../../contracts/adapters'

const bytesPerGiB = 1024 ** 3

/**
 * 网关工厂。事件流默认优先走同源 mock SSE 端点，连不上就降级到内存事件源，
 * 降级状态会出现在页头的标识上。
 *
 * 各选项让测试可控，并在 Docker 运行时切换到真实 HTTP/WebSocket 适配器：
 * - `eventIntervalMs` 只影响内存降级实现的节奏；
 * - `eventStream: 'memory'` 直接使用内存事件源，不创建真实 EventSource；
 * - `firewall/ssh/users/files/containers/websites/dependencies/logs/session: 'http'`
 *   在 Docker 运行时接通对应的真实端点，缺省仍是内存演示；
 * - `terminals: 'ws'` 在 Docker 运行时经 WebSocket 接容器内真实 PTY；
 * - `session: 'http'` 在 Docker 运行时经 /api/auth 走真实登录。
 * 数据库域没有 mock 取值：始终走 HTTP adapter（/api/databases）。
 */
export function createGateway(
  options: {
    eventIntervalMs?: number
    eventStream?: 'auto' | 'memory'
    firewall?: 'mock' | 'http'
    ssh?: 'mock' | 'http'
    users?: 'mock' | 'http'
    files?: 'mock' | 'http'
    containers?: 'mock' | 'http'
    websites?: 'mock' | 'http'
    dependencies?: 'mock' | 'http'
    logs?: 'mock' | 'http'
    terminals?: 'mock' | 'ws'
    session?: 'mock' | 'http'
    panel?: 'mock' | 'http'
    modelSettings?: 'mock' | 'http'
    agentRuntime?: 'mock' | 'http'
    agentExtensions?: 'mock' | 'http'
    platformDisk?: 'mock' | 'http'
    onGlobalUnavailable?: (reason: string) => void
  } = {},
): ElysianGateway {
  let datasetCache: ReturnType<typeof createMockDataset> | undefined
  const read = () => (datasetCache ??= createMockDataset())
  const eventIntervalMs = options.eventIntervalMs ?? 5000
  const containerEvents = createContainerEventsLayer(read, { intervalMs: eventIntervalMs })
  const terminals: TerminalAdapter & { reset(): void } =
    options.terminals === 'ws' ? createTerminalWsAdapter() : new MockTerminalAdapter()
  const resources =
    options.eventStream === 'memory'
      ? new MockResourceHistoryAdapter()
      : createHttpResourceHistoryAdapter()
  const firewall =
    options.firewall === 'http' ? createHttpFirewallAdapter() : new MockFirewallAdapter(() => read().containers)
  const ssh = options.ssh === 'http' ? createHttpSshAdapter() : new MockSshAdapter()
  const users = options.users === 'http' ? createHttpUsersAdapter() : new MockUserAdapter()
  const files = options.files === 'http' ? createHttpFilesAdapter() : new MockFilesAdapter()
  const useHttpContainers = options.containers === 'http'
  const containers =
    useHttpContainers
      ? createHttpContainersAdapter()
      : new MockContainerAdapter(read, {
          onAction: (containerId) => {
            containerEvents.markControlled(containerId)
            containerEvents.emitUpdated(containerId)
          },
          scheduleRestart: (containerId) => containerEvents.scheduleRestart(containerId),
          onCreate: (containerId) => containerEvents.emitCreated(containerId),
          onRemove: (containerId) => containerEvents.emitRemoved(containerId),
        })
  const logs = options.logs === 'http' ? createHttpLogsAdapter() : new MockLogsAdapter()
  const websites =
    options.websites === 'http' ? createHttpWebsitesAdapter() : new MockWebsitesAdapter()
  const dependencies =
    options.dependencies === 'http' ? createHttpDependenciesAdapter() : new MockDependenciesAdapter()
  const session = options.session === 'http' ? createHttpSessionAdapter() : new MockSessionAdapter()
  const agentHttp = createAgentHttpClient(options.onGlobalUnavailable)
  const modelSettings = options.modelSettings === 'http' ? createHttpModelSettingsAdapter(undefined, agentHttp) : new ModelSettingsMockAdapter()
  const agentRuntime = options.agentRuntime === 'http' ? createHttpAgentRuntimeAdapter(agentHttp) : { runtime: async () => demoAgentRuntimeInfo() }

  return {
    agentConversation: options.modelSettings === 'http' ? createHttpAgentConversationAdapter(agentHttp) : createUnavailableAgentConversationAdapter(),
    panel: options.panel === 'http' ? createHttpPanelAdapter() : mockPanelAdapter,
    session,
    containers,
    databases: createHttpDatabaseAdapter(),
    firewall,
    ssh,
    users,
    files,
    logs,
    terminals,
    websites,
    resources,
    // 本地也能经 Vite 代理读取 Go 进程；没有后端时按真实读取失败呈现。
    platformMemory: createHttpPlatformMemoryAdapter(),
    platformDisk: options.platformDisk === 'http' ? createHttpPlatformDiskAdapter() : {
      readRoot: async () => ({ usedBytes: 172 * bytesPerGiB, totalBytes: 256 * bytesPerGiB }),
    },
    dependencies,
    modelSettings,
    agentRuntime,
    agentExtensions: options.agentExtensions === 'http' ? createHttpAgentExtensionsAdapter(undefined, agentHttp) : new AgentExtensionsMockAdapter(),
    events: attachDockerContainerWatch(
      useHttpContainers
        ? options.eventStream === 'memory'
          ? createInMemoryEventsAdapter(read, { intervalMs: eventIntervalMs })
          : createResilientEventsAdapter({
              url: '/api/events',
              fallback: () => createInMemoryEventsAdapter(read, { intervalMs: eventIntervalMs }),
            })
        : containerEvents.wrap(
            options.eventStream === 'memory'
              ? createInMemoryEventsAdapter(read, { intervalMs: eventIntervalMs })
              : createResilientEventsAdapter({
                  url: '/api/events',
                  fallback: () => createInMemoryEventsAdapter(read, { intervalMs: eventIntervalMs }),
                }),
          ),
      containers,
      useHttpContainers,
    ),
  }
}

/** 向后兼容的别名，仍被测试文件等引用（逐步迁移到 createGateway）。 */
export { createGateway as createMockGateway }

/**
 * Docker 容器列表走 HTTP 时，容器事件来自 watchLive 而非 mock 采样层；
 * 容器连接状态与全局事件流状态分别回报。
 */
function attachDockerContainerWatch(
  underlying: EventsAdapter,
  containers: ContainerAdapter,
  enabled: boolean,
): EventsAdapter {
  if (!enabled) return underlying
  type SharedEvent = { type: 'event'; value: ElysianEvent }
    | { type: 'status'; value: EventStreamStatus }
    | { type: 'container-status'; value: ContainerLiveStatus }
  return {
    subscribe(handlers) {
      return sharedSubscription<SharedEvent>('elysian.global-events.v1', emit => {
        const unsubscribeEvents = underlying.subscribe({
          onEvent: value => emit({ type: 'event', value }),
          onStatus: value => emit({ type: 'status', value }),
        })
        const unsubscribeWatch = containers.watchLive({
          onEvent: value => emit({ type: 'event', value }),
          onStatus: value => emit({ type: 'container-status', value }),
        })
        return () => { unsubscribeEvents(); unsubscribeWatch() }
      }, message => {
        if (message.type === 'event') handlers.onEvent(message.value)
        else if (message.type === 'status') handlers.onStatus(message.value)
        else handlers.onContainerStatus?.(message.value)
      }, message => {
        if (message.type !== 'event') return message.type
        if (message.value.name === 'resource/sample' || message.value.name === 'container/sample') {
          return message.value.name
        }
      })
    },
  }
}
