import { useShallow } from 'zustand/react/shallow'
import { useEffect } from 'react'
import { useGateway } from '../../adapters/GatewayProvider'
import { useAgentRuntimeStore } from '../../stores/agentRuntimeStore'
import { ErrorState, LoadingState } from '../../components/states/StateViews'
import { useSessionStore } from '../../stores/sessionStore'
import { AgentUnavailableState } from './AgentUnavailableState'
import { useSilentPolling } from '../../components/useSilentPolling'
import { deferredView } from '../../components/deferredView'

const McpSection = deferredView(() => import('./McpSection').then(m => m.McpSection))
const SkillsSection = deferredView(() => import('./SkillsSection').then(m => m.SkillsSection))

/** 设置区的扩展入口复用内核门禁，域级故障由各分区独立显示。 */
export function ExtensionSettingsSection({ kind, active }: { kind: 'mcp' | 'skills'; active: boolean }) {
  const gateway = useGateway()
  const runtime = useAgentRuntimeStore(useShallow(({ status, errorMessage, unavailableReason, load, info }) => ({
    status, errorMessage, unavailableReason, load, available: info?.available,
    reason: info?.reason, worker: info?.worker, storage: info?.storage,
  })))
  const phase = useSessionStore(state => state.phase)
  const demo = useSessionStore(state => state.mode === 'demo')
  useEffect(() => { if (runtime.status === 'idle') void runtime.load(gateway) }, [gateway, runtime.status, runtime.load])
  const { degraded } = useSilentPolling(signal => runtime.load(gateway, { silent: true, signal, throwOnError: true }), { intervalMs: 15000, enabled: active })
  if (phase !== 'authed') return null
  if (runtime.status === 'idle' || runtime.status === 'loading') return <LoadingState />
  if (runtime.status === 'error' && runtime.available === undefined) return <ErrorState notify={false} title="Agent 运行时读取失败" description={runtime.errorMessage} onRetry={() => void runtime.load(gateway)} />
  if (!runtime.available || runtime.unavailableReason) return <AgentUnavailableState reason={runtime.unavailableReason ?? runtime.reason} worker={runtime.worker} storage={runtime.storage} />
  return <div className="space-y-3">
    {active && degraded && <p role="status" className="text-xs text-warning">运行时连接中断，正在重试。</p>}
    {demo && <p className="text-xs text-fg-subtle">演示数据 · 配置与导入仅在当前浏览器内模拟</p>}
    {kind === 'mcp' ? <McpSection active={active} /> : <SkillsSection active={active} />}
  </div>
}
