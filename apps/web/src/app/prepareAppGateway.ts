import { createHttpGateway } from '../adapters/http/gateway'
import { useAgentRuntimeStore } from '../stores/agentRuntimeStore'
import { useSessionStore } from '../stores/sessionStore'

export async function prepareAppGateway() {
  if (import.meta.env.ELYSIAN_DOCKER === '1') {
    return createHttpGateway(reason => useAgentRuntimeStore.getState().reportUnavailable(reason))
  }
  const { createMockGateway } = await import('../adapters/mock/gateway')
  const gateway = createMockGateway()
  // 演示身份来自内存 adapter，在首屏前落位；真实会话仍交给路由闸门。
  await useSessionStore.getState().probe(gateway)
  return gateway
}
