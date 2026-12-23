import { useRef, useState } from 'react'
import type { DatabaseContainerInstance } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { Button } from '../../components/Button'
import { StatusTag } from '../../components/StatusTag'
import { useSilentPolling } from '../../components/useSilentPolling'
import type { DatabaseLogicalTask } from '../../contracts/adapters'
import { useDatabaseStore } from '../../stores/databaseStore'
import { captureAuthGeneration } from '../../utils/authGeneration'
import { messageOf } from '../../utils/errorMessage'

/** 同一页共用四个读取名额，卸载或切换后排队中的旧读取不再派发。 */
export function createTaskReader() {
  const waiting = new Set<() => void>()
  let active = 0
  return async function read<T>(signal: AbortSignal, load: () => Promise<T>): Promise<T> {
    signal.throwIfAborted()
    if (active >= 4) {
      await new Promise<void>((resolve, reject) => {
        const cancel = () => { waiting.delete(start); reject(signal.reason) }
        const start = () => {
          waiting.delete(start)
          signal.removeEventListener('abort', cancel)
          resolve()
        }
        waiting.add(start)
        signal.addEventListener('abort', cancel, { once: true })
      })
    } else active++
    try {
      signal.throwIfAborted()
      return await load()
    } finally {
      const next = waiting.values().next().value
      if (next) next()
      else active--
    }
  }
}

export function DatabaseLogicalTasks({ instance, revision, read }: { instance: DatabaseContainerInstance; revision: number; read: ReturnType<typeof createTaskReader> }) {
  const gateway = useGateway()
  const [tasks, setTasks] = useState<readonly DatabaseLogicalTask[]>([])
  const [busy, setBusy] = useState<string>()
  const [error, setError] = useState('')
  const previous = useRef<readonly DatabaseLogicalTask[]>([])
  const { degraded } = useSilentPolling(async signal => {
    const auth = captureAuthGeneration()
    const rows = await read(signal, () => gateway.databases.listLogicalTasks(instance.id, undefined, signal))
    if (signal.aborted || auth !== captureAuthGeneration()) return false
    if (rows.some(row => row.state !== 'running' && previous.current.some(old => old.id === row.id && old.state === 'running'))) {
      void useDatabaseStore.getState().refreshAfterMutation(gateway, 'container')
    }
    previous.current = rows
    setTasks(rows)
    return rows.some(row => row.state === 'running')
  }, { scope: revision, immediate: true, abortOnHidden: true, intervalMs: 2000 })

  const reconcile = async (task: DatabaseLogicalTask) => {
    const auth = captureAuthGeneration()
    setBusy(task.id)
    setError('')
    try {
      const receipt = await gateway.databases.reconcileLogical(instance.id, task.id)
      if (auth !== captureAuthGeneration()) return
      setTasks(rows => rows.map(row => row.id === receipt.id ? receipt : row))
      void useDatabaseStore.getState().refreshAfterMutation(gateway, 'container')
    } catch (cause) {
      if (auth === captureAuthGeneration()) setError(messageOf(cause, '尚未取得足够的核实证据'))
    } finally {
      if (auth === captureAuthGeneration()) setBusy(undefined)
    }
  }

  const visible = tasks.filter(task => task.state === 'running' || task.state === 'unknown')
  const latest = tasks.find(task => task.state === 'failed' || task.state === 'succeeded')
  if (latest?.state === 'failed') visible.push(latest)
  if (visible.length === 0) return null
  const title = visible.some(task => task.action) ? '数据库任务' : '建库任务'
  const actionLabels = { 'delete-instance': '删除实例及专属卷', 'delete-logical': '删除逻辑库', 'create-instance': '创建实例' }
  return <section aria-label={`${instance.name} 的${title}`} className="mb-3 shrink-0 space-y-2 rounded-xl border border-line px-3 py-2 text-sm">
    <h3 className="text-xs font-medium text-fg-muted wrap-anywhere">{instance.name} · {title}</h3>
    {degraded && <p role="status" className="text-xs text-warning">暂时无法读取最新任务状态。</p>}
    {error && <p role="alert" className="text-xs text-danger wrap-anywhere">{error}</p>}
    <ul className="space-y-2">
      {visible.map(task => <li key={task.id} className="flex flex-wrap items-center gap-x-3 gap-y-1">
        {task.action && <span>{actionLabels[task.action]}</span>}
        <code className="min-w-0 wrap-anywhere">{task.database}</code>
        <StatusTag tone={task.state === 'failed' ? 'danger' : 'warning'} label={task.state === 'running' ? '正在创建' : task.state === 'unknown' ? '结果待核实' : task.action ? '操作未完成' : '创建未完成'} />
        {task.message && <span className="text-xs text-fg-muted wrap-anywhere">{task.message}</span>}
        {task.state === 'unknown' && <Button type="button" variant="outline" size="sm" disabled={busy !== undefined} isLoading={busy === task.id} onClick={() => void reconcile(task)}>重新核实</Button>}
      </li>)}
    </ul>
  </section>
}
