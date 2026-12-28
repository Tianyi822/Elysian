import { createHttpAgentExtensionsAdapter } from './agent/agentExtensionsHttpAdapter'
import { createHttpPanelAdapter } from './panelHttpAdapter'
import { createHttpLogsAdapter } from './logsHttpAdapter'
import { createHttpResourceHistoryAdapter } from './resourceHistoryAdapter'
import { createHttpFirewallAdapter } from './firewallHttpAdapter'
import { createHttpSshAdapter } from './sshHttpAdapter'
import { createHttpUsersAdapter } from './usersHttpAdapter'
import { createHttpFilesAdapter } from './filesHttpAdapter'
import { createHttpContainersAdapter } from './containersHttpAdapter'
import { createHttpWebsitesAdapter } from './websitesHttpAdapter'
import { createHttpCronAdapter } from './cronHttpAdapter'
import { createHttpDependenciesAdapter } from './dependenciesHttpAdapter'
import { createHttpPlatformMemoryAdapter } from './platformMemoryAdapter'
import { createHttpPlatformDiskAdapter } from './platformDiskAdapter'
import { createHttpSessionAdapter } from './sessionHttpAdapter'
import { createTerminalWsAdapter } from './terminalWsAdapter'
import { createHttpDatabaseAdapter } from './databaseHttpAdapter'
import { createHttpModelSettingsAdapter } from './agent/modelSettingsHttpAdapter'
import { createHttpAgentRuntimeAdapter } from './agent/agentRuntimeAdapter'
import { createHttpAgentConversationAdapter } from './agent/agentConversationHttpAdapter'
import { createAgentHttpClient } from './agent/agentShared'
import type { ElysianGateway } from '../../contracts/adapters'
import { attachDockerContainerWatch } from '../sse/containerWatch'
import { createResourceEventsAdapter } from '../sse/eventsAdapter'

export function createHttpGateway(onGlobalUnavailable?: (reason: string) => void, session = createHttpSessionAdapter()): ElysianGateway {
  const containers = createHttpContainersAdapter()
  const agent = createAgentHttpClient(onGlobalUnavailable)
  return {
    agentConversation: createHttpAgentConversationAdapter(agent),
    agentExtensions: createHttpAgentExtensionsAdapter(undefined, agent),
    agentRuntime: createHttpAgentRuntimeAdapter(agent),
    modelSettings: createHttpModelSettingsAdapter(undefined, agent),
    panel: createHttpPanelAdapter(),
    session,
    containers,
    databases: createHttpDatabaseAdapter(),
    firewall: createHttpFirewallAdapter(),
    ssh: createHttpSshAdapter(),
    users: createHttpUsersAdapter(),
    files: createHttpFilesAdapter(),
    logs: createHttpLogsAdapter(),
    terminals: createTerminalWsAdapter(),
    websites: createHttpWebsitesAdapter(),
    cron: createHttpCronAdapter(),
    resources: createHttpResourceHistoryAdapter(),
    platformMemory: createHttpPlatformMemoryAdapter(),
    platformDisk: createHttpPlatformDiskAdapter(),
    dependencies: createHttpDependenciesAdapter(),
    events: attachDockerContainerWatch(createResourceEventsAdapter(), containers),
  }
}
