import { useEffect, useEffectEvent, useState } from 'react'
import type { ContainerRecreateTask } from '@elysian/contracts'
import type { ElysianGateway } from '../contracts/adapters'
import { useMessageStore } from '../stores/messageStore'
import { captureAuthGeneration } from '../utils/authGeneration'
import { messageOf } from '../utils/errorMessage'
import { Button } from './Button'
import { Alert, AlertDescription, AlertTitle } from './easyui/Alert'

const taskLabels = { running: '正在重建', succeeded: '重建完成', failed: '重建未完成', unknown: '等待核实' } as const
const stages: Record<string, string> = {
  accepted: '已受理', dispatched: '正在检查配置', 'recreate-creating': '正在创建候选容器',
  'recreate-candidate': '候选容器已创建', 'recreate-switching': '正在切换容器',
  'recreate-verifying': '正在核对运行状态', 'recreate-rolling-back': '正在恢复原容器',
}

export function ContainerRecreateStatus({ task, gateway, onChange, refresh }: {
  task: ContainerRecreateTask; gateway: ElysianGateway; onChange(task: ContainerRecreateTask): void; refresh(): void
}) {
  const [error, setError] = useState('')
  const [attempt, setAttempt] = useState(0)
  const commit = useEffectEvent((next: ContainerRecreateTask) => {
    onChange(next)
    if (task.state === 'running' && next.state !== 'running') {
      useMessageStore.getState().notify({ tone: next.state === 'succeeded' ? 'success' : 'warning', message: `${next.recreate.name} · ${taskLabels[next.state]}` })
      refresh()
    }
  })
  useEffect(() => {
    if (task.state !== 'running' || !gateway.containers.recreateTask) return
    const auth = captureAuthGeneration()
    const abort = new AbortController()
    let timer: ReturnType<typeof setTimeout>
    const poll = async () => {
      try {
        const next = await gateway.containers.recreateTask!(task.requestId, abort.signal)
        if (abort.signal.aborted || auth !== captureAuthGeneration()) return
        setError('')
        commit(next)
        if (next.state !== 'running') return
      } catch (cause) {
        if (abort.signal.aborted || auth !== captureAuthGeneration()) return
        setError(messageOf(cause, '无法读取重建任务'))
      }
      timer = setTimeout(() => { void poll() }, 1_000)
    }
    timer = setTimeout(() => { void poll() }, attempt === 0 ? 350 : 0)
    return () => { abort.abort(); clearTimeout(timer) }
  }, [task.requestId, task.state, gateway, attempt])
  const [checking, setChecking] = useState(false)
  const check = async () => {
    if (!gateway.containers.recreateTask) return
    setChecking(true)
    try {
      const next = await gateway.containers.recreateTask(task.requestId)
      onChange(next)
      if (next.state !== task.state) refresh()
    } catch (cause) { setError(messageOf(cause, '无法核实重建任务')) }
    finally { setChecking(false) }
  }
  return <Alert tone={task.state === 'succeeded' ? 'success' : task.state === 'running' ? 'info' : 'warning'} role="status">
    <AlertTitle>{taskLabels[task.state]}</AlertTitle>
    <AlertDescription className="space-y-1">
      {task.message ? <p>{task.message}</p> : task.state === 'running' ? <p>{stages[task.stage] ?? '正在执行'}</p> : null}
      {task.state === 'succeeded' && <p className="[overflow-wrap:anywhere]">原容器保留为 {task.recreate.backupName}</p>}
      {error && <p>{error} <Button variant="link" type="button" onClick={() => setAttempt(value => value + 1)}>重试</Button></p>}
      {task.state === 'unknown' && <Button variant="outline" type="button" isLoading={checking} onClick={() => void check()}>核实状态</Button>}
    </AlertDescription>
  </Alert>
}
