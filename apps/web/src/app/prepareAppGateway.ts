import type { ElysianGateway, GatewayEntry } from '../contracts/adapters'
import { createHttpSessionAdapter } from '../adapters/http/sessionHttpAdapter'
import { captureAuthGeneration } from '../utils/authGeneration'
import { useSessionStore } from '../stores/sessionStore'

export async function prepareGatewayEntry(): Promise<GatewayEntry> {
  if (import.meta.env.ELYSIAN_DOCKER === '1') {
    const session = createHttpSessionAdapter()
    let current: { generation: number; pending: Promise<ElysianGateway> } | undefined
    function loadGateway() {
      const generation = captureAuthGeneration()
      if (current?.generation === generation) return current.pending
      const pending = import('./businessGateway')
        .then(({ createBusinessGateway }) => {
          if (generation !== captureAuthGeneration()) throw new Error('登录已变更')
          return createBusinessGateway(session)
        }).catch(error => {
          if (current?.generation === generation) current = undefined
          throw error
        })
      current = { generation, pending }
      return pending
    }
    return { session, loadGateway }
  }
  const { createMockGateway } = await import('../adapters/mock/gateway')
  const gateway = createMockGateway()
  // 演示身份来自内存 adapter，在首屏前落位；真实会话仍交给路由闸门。
  await useSessionStore.getState().probe(gateway)
  return gateway
}

/** 需要完整装配的独立入口和测试继续复用同一工厂。 */
export async function prepareAppGateway(): Promise<ElysianGateway> {
  const entry = await prepareGatewayEntry()
  return 'loadGateway' in entry ? entry.loadGateway() : entry
}
