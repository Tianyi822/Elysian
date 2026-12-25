import { createHttpGateway } from '../adapters/http/gateway'
import type { SessionAdapter } from '../contracts/adapters'
import { useAgentRuntimeStore } from '../stores/agentRuntimeStore'

export function createBusinessGateway(session: SessionAdapter) {
  return createHttpGateway(reason => useAgentRuntimeStore.getState().reportUnavailable(reason), session)
}
