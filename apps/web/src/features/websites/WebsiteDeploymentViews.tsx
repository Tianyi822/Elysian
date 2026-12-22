import { useState } from 'react'
import { WEBSITE_DEPLOYMENT_STATE_LABELS, websiteDeploymentIsActive, type WebsiteDeploymentTask } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { Button } from '../../components/Button'
import { LoadingOrb } from '../../components/LoadingOrb'
import { StatusTag } from '../../components/StatusTag'
import { CTL_CARD_ACTION, CTL_TILE } from '../../components/formControl'
import { formatDateTime } from '../../components/format'
import { Globe } from '../../components/icons'
import { deploymentPending, useWebsiteDeploymentsStore } from '../../stores/websiteDeploymentsStore'
import { messageOf } from '../../utils/errorMessage'
import { deploymentTaskSummary } from './deploymentTaskSummary'

export type OpenDeployment = (task: WebsiteDeploymentTask, retry?: boolean) => void

export function DeploymentHistory({ tasks, onOpen, disabled }: {
  tasks: readonly WebsiteDeploymentTask[]
  onOpen: OpenDeployment
  disabled?: boolean
}) {
  if (!tasks.length) return <p className="text-xs text-fg-muted">暂无部署记录</p>
  return (
    <ul className="divide-y divide-line" aria-label="部署记录">
      {tasks.map(task => (
        <li key={task.id}>
          <Button unstyled type="button" disabled={disabled} onClick={() => onOpen(task)}
            className="flex w-full flex-wrap items-center justify-between gap-2 rounded-lg p-2 text-left text-xs hover:bg-surface-raised">
            <span className="min-w-0 space-y-1 wrap-anywhere">
              <span className="block font-medium">{task.name} · {deploymentTaskSummary(task)}</span>
              <time className="block text-fg-muted" dateTime={task.updatedAt}>{formatDateTime(task.updatedAt)}</time>
            </span>
            <span className="shrink-0 text-fg-muted">{deploymentPending(task) ? '查看进度' : '查看日志'}</span>
          </Button>
        </li>
      ))}
    </ul>
  )
}

export function CancelDeployment({ task, disabled }: { task: WebsiteDeploymentTask; disabled?: boolean }) {
  const gateway = useGateway()
  const cancelling = useWebsiteDeploymentsStore(state => state.cancelling.includes(task.id))
  const cancel = useWebsiteDeploymentsStore(state => state.cancel)
  const [error, setError] = useState<string>()
  return <>
    <Button variant="outline" type="button" className={CTL_CARD_ACTION} disabled={disabled} isLoading={cancelling}
      onClick={() => {
        setError(undefined)
        void cancel(gateway, task.id).catch(cause => setError(messageOf(cause, '取消任务失败')))
      }}>取消任务</Button>
    {error && <p role="alert" className="basis-full text-xs text-danger wrap-anywhere">{error}</p>}
  </>
}

export function DeploymentStatus({ task }: { task: WebsiteDeploymentTask }) {
  if (task.state === 'unknown') return <StatusTag tone="warning" label={WEBSITE_DEPLOYMENT_STATE_LABELS.unknown} />
  return <p role="status" className="flex items-center gap-2 text-sm font-medium wrap-anywhere">
    {websiteDeploymentIsActive(task.state) && <LoadingOrb size={14} paused={task.state === 'queued'} />}
    {deploymentTaskSummary(task)}
  </p>
}

export function DeploymentActions({ task, onOpen }: { task: WebsiteDeploymentTask; onOpen: OpenDeployment }) {
  const pending = deploymentPending(task)
  const dismiss = useWebsiteDeploymentsStore(state => state.dismiss)
  if (task.state === 'unknown') return <Button variant="outline" type="button" className={CTL_CARD_ACTION}
    onClick={event => { event.stopPropagation(); onOpen(task) }}>查看待核实事项</Button>
  const action = task.state === 'awaiting-config' ? '补充配置' : task.state === 'building' || !pending ? '查看日志' : '查看进度'
  return <div className="mt-auto flex flex-wrap items-center gap-2" onClick={event => event.stopPropagation()}>
    <Button variant="outline" type="button" className={CTL_CARD_ACTION} onClick={() => onOpen(task)}>{action}</Button>
    {pending ? <CancelDeployment task={task} /> : task.state !== 'succeeded' && <>
      <Button variant="outline" type="button" className={CTL_CARD_ACTION} onClick={() => onOpen(task, true)}>重新配置</Button>
      <Button variant="link" type="button" className="ml-auto text-xs" onClick={() => dismiss(task.id)}>收起至历史</Button>
    </>}
  </div>
}

export function TemporaryProjectCard({ task, onOpen }: { task: WebsiteDeploymentTask; onOpen: OpenDeployment }) {
  const active = websiteDeploymentIsActive(task.state)
  const waiting = task.state === 'awaiting-config'
  const syncing = task.state === 'succeeded'
  const label = WEBSITE_DEPLOYMENT_STATE_LABELS[task.state]
  return (
    <article aria-label={task.name} className="flex h-full min-w-0 flex-col gap-3 panel-surface p-4">
      <div className="flex min-w-0 items-center gap-2">
        <span className="inline-flex size-10 shrink-0 items-center justify-center rounded-lg border border-control-line bg-surface-raised text-fg-muted">
          <Globe aria-hidden size={18} />
        </span>
        <h3 className="min-w-0 flex-1 text-sm font-semibold wrap-anywhere">{task.name}</h3>
        {active ? <span className="flex items-center gap-2 text-xs text-fg-muted">
          <LoadingOrb size={14} paused={task.state === 'queued'} />{label}
        </span> : <StatusTag tone={syncing ? 'success' : waiting || task.state === 'unknown' ? 'warning' : 'danger'} label={label} />}
      </div>
      <div className={CTL_TILE}>
        <p className="text-xs text-fg-subtle">{active || waiting || syncing ? '当前阶段' : '停止原因'}</p>
        <p className="mt-1 text-sm wrap-anywhere">{syncing ? '等待读取项目运行状态' : task.error || task.stage || label}</p>
      </div>
      <DeploymentActions task={task} onOpen={onOpen} />
    </article>
  )
}
