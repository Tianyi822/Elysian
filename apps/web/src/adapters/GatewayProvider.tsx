import { createContext, useContext } from 'react'
import type { ReactNode } from 'react'
import type { ElysianGateway, GatewayEntry } from '../contracts/adapters'

const GatewayContext = createContext<GatewayEntry | null>(null)

/**
 * 适配层的注入点。真实接线时只需换掉传进来的 gateway，
 * 页面、store 与组件都不用改——这是整个前端唯一的测试接缝。
 */
export function GatewayProvider({
  children,
  gateway,
}: {
  children: ReactNode
  gateway: GatewayEntry
}) {
  return <GatewayContext.Provider value={gateway}>{children}</GatewayContext.Provider>
}

export function useSessionGateway(): GatewayEntry {
  const gateway = useContext(GatewayContext)
  if (!gateway) throw new Error('useGateway 必须在 GatewayProvider 内使用')
  return gateway
}

export function useGateway(): ElysianGateway {
  const gateway = useSessionGateway()
  if ('loadGateway' in gateway) throw new Error('业务网关尚未就绪')
  return gateway
}
