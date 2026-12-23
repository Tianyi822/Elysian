import { useShallow } from 'zustand/react/shallow'
import { useEffect } from 'react'
import { useGateway } from '../../adapters/GatewayProvider'
import { AgentUnavailableState } from './AgentUnavailableState'
import { useSilentPolling } from '../../components/useSilentPolling'
import { ErrorState, LoadingState } from '../../components/states/StateViews'
import { useAgentRuntimeStore } from '../../stores/agentRuntimeStore'
import { useModelSettingsStore } from '../../stores/modelSettingsStore'
import { ModelProfilesPanel } from './ModelProfilesPanel'
import { Button } from '../../components/Button'

/** 仅模型设置依赖 Agent 内核；其他设置页签不受内核不可用影响。 */
export function ModelSettingsSection({ active }: { active: boolean }) {
  const gateway = useGateway()
  const runtime = useAgentRuntimeStore(useShallow(({ status, errorMessage, unavailableReason, load, info }) => ({
    status, errorMessage, unavailableReason, load, available: info?.available,
    reason: info?.reason, worker: info?.worker, storage: info?.storage,
  })))
  const settings = useModelSettingsStore(useShallow(({ status, errorMessage, refreshing, load }) =>
    ({ status, errorMessage, refreshing, load })))
  useEffect(() => { void runtime.load(gateway) }, [gateway, runtime.load])
  useEffect(() => {
    if (runtime.status === 'ready' && runtime.available) void settings.load(gateway, { silent: true })
  }, [gateway, runtime.status, runtime.available, settings.load])
  const { degraded } = useSilentPolling((signal) => runtime.load(gateway, { silent: true, signal, throwOnError: true }), { intervalMs: 15_000, enabled: active })
  if (runtime.status === 'idle' || runtime.status === 'loading') return <LoadingState />
  if (runtime.status === 'error') return <ErrorState notify={false} title="模型运行时读取失败" description={runtime.errorMessage} onRetry={() => void runtime.load(gateway)} />
  if (!runtime.available || runtime.unavailableReason) return <AgentUnavailableState reason={runtime.unavailableReason ?? runtime.reason} worker={runtime.worker} storage={runtime.storage} />
  return <div className="flex flex-col gap-3">
    <div className="relative rounded-xl" aria-busy={settings.refreshing}>
      {settings.status === 'idle' || settings.status === 'loading' ? <LoadingState label="正在读取模型配置…" /> : null}
      {active && degraded && !runtime.errorMessage && <p role="status" className="mb-3 text-xs text-warning">运行时连接中断，正在重试。</p>}
      {runtime.errorMessage ? <p role="alert" className="mb-3 text-xs text-danger">{runtime.errorMessage}<Button variant="link" type="button" className="ml-2 underline" onClick={() => void runtime.load(gateway)}>重试</Button></p> : null}
      {settings.status === 'ready' && settings.errorMessage ? <p role="alert" className="mb-3 text-xs text-danger">{settings.errorMessage}<Button variant="link" type="button" className="ml-2 underline" onClick={() => void settings.load(gateway)}>重试</Button></p> : null}
      {settings.status === 'error' ? <ErrorState notify={false} title="模型配置读取失败" description={settings.errorMessage} onRetry={() => void settings.load(gateway)} /> : null}
      {settings.status === 'ready' ? <ModelProfilesPanel active={active} refreshing={settings.refreshing} onRefresh={() => void settings.load(gateway)} /> : null}
    </div>
  </div>
}
