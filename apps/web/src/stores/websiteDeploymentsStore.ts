import { registerSessionCleanup } from './sessionCleanup'
import { create } from 'zustand'
import { websiteDeploymentIsActive } from '@elysian/contracts'
import type { WebsiteDeploymentTask } from '@elysian/contracts'
import type { ElysianGateway } from '../contracts/adapters'
import { useWebsitesStore } from './websitesStore'
import { useMessageStore } from './messageStore'
import { messageOf } from '../utils/errorMessage'
import { createRequestGuard } from './requestGuard'

export function deploymentPending(task: WebsiteDeploymentTask) {
  return deploymentCancellable(task) || task.state === 'unknown'
}

export function deploymentCancellable(task: WebsiteDeploymentTask) {
  return websiteDeploymentIsActive(task.state) || task.state === 'awaiting-config'
}

function newestFirst(a: WebsiteDeploymentTask, b: WebsiteDeploymentTask) {
  return b.createdAt.localeCompare(a.createdAt)
}

function notifyTransition(previous: WebsiteDeploymentTask | undefined, task: WebsiteDeploymentTask) {
  if (!previous || !deploymentPending(previous) || previous.state === task.state || websiteDeploymentIsActive(task.state)) return
  const tone = task.state === 'succeeded' ? 'success' : task.state === 'failed' ? 'danger' : task.state === 'cancelled' ? 'info' : 'warning'
  const result = task.state === 'succeeded' ? '部署已完成' : task.state === 'failed' ? '部署失败' : task.state === 'cancelled' ? '部署已取消' : task.state === 'awaiting-config' ? '部署需要补充配置' : task.state === 'unknown' ? '清理或恢复结果未确认' : '部署已中断'
  useMessageStore.getState().notify({ tone, message: `项目 ${task.name}：${result}${task.error ? `，${task.error}` : ''}` })
}

function keepTask(previous: WebsiteDeploymentTask, incoming: WebsiteDeploymentTask) {
  return (!deploymentPending(previous) && deploymentPending(incoming))
    || Date.parse(previous.updatedAt) > Date.parse(incoming.updatedAt)
    || (previous.updatedAt === incoming.updatedAt && JSON.stringify(previous) === JSON.stringify(incoming))
}

type DeploymentState = {
  tasks: readonly WebsiteDeploymentTask[]
  status: 'idle' | 'loading' | 'ready' | 'error'
  errorMessage?: string
  clearDisplay(): void
  load(gateway: ElysianGateway): Promise<void>
  verify(gateway: ElysianGateway, id: string): Promise<void>
  put(task: WebsiteDeploymentTask, gateway?: ElysianGateway): void
  dismissed: readonly string[]
  dismiss(id: string): void
  cancelling: readonly string[]
  cancel(gateway: ElysianGateway, id: string): Promise<void>
}

const initialDisplay = { tasks: [], dismissed: [], cancelling: [], status: 'idle', errorMessage: undefined } as const
const reads = createRequestGuard()
const details = new Map<string, {
  gateway: ElysianGateway; current: () => boolean; previous?: WebsiteDeploymentTask; promise: Promise<void>
}>()

export const useWebsiteDeploymentsStore = create<DeploymentState>((set, get) => ({
  ...initialDisplay,
  clearDisplay() {
    reads.invalidate()
    details.clear()
    set(initialDisplay)
  },
  dismiss(id) {
    set(state => ({ dismissed: [...state.dismissed, id] }))
  },
  async cancel(gateway, id) {
    const api = gateway.websites.deployment
    if (!api || get().cancelling.includes(id) || get().tasks.some(task => task.id === id && !deploymentCancellable(task))) return
    const current = reads.capture()
    set(state => ({ cancelling: [...state.cancelling, id] }))
    try {
      await api.cancel(id)
      if (!current()) return
      const latest = await api.task(id)
      if (current()) get().put(latest, gateway)
    } catch (cause) {
      if (current()) throw cause
    } finally {
      if (current()) set(state => ({ cancelling: state.cancelling.filter(value => value !== id) }))
    }
  },
  verify(gateway, id) {
    const api = gateway.websites.deployment
    if (!api) return Promise.resolve()
    const previous = get().tasks.find(row => row.id === id)
    const pending = details.get(id)
    if (pending?.gateway === gateway && pending.previous === previous && pending.current()) return pending.promise
    const current = reads.capture()
    const promise = api.task(id).then(task => {
      if (current() && task.id === id && get().tasks.find(row => row.id === id) === previous) get().put(task, gateway)
    }).finally(() => {
      if (details.get(id)?.promise === promise) details.delete(id)
    })
    details.set(id, { gateway, previous, current, promise })
    return promise
  },
  put(task, gateway) {
    const previous = get().tasks.find(row => row.id === task.id)
    if (previous && keepTask(previous, task)) return
    notifyTransition(previous, task)
    set(state => ({ tasks: [task, ...state.tasks.filter(row => row.id !== task.id)].sort(newestFirst) }))
    if (gateway && !deploymentPending(task) && (!previous || deploymentPending(previous))) {
      useWebsitesStore.getState().refreshAfterDeployment(gateway, task.projectId ? [task.projectId] : [])
    }
  },
  async load(gateway) {
    const api = gateway.websites.deployment
    if (get().status === 'loading' || !api) return
    const current = reads.capture()
    const before = new Map(get().tasks.map(task => [task.id, task]))
    set({ status: 'loading' })
    try {
      const rows = await api.list()
      if (!current()) return
      // 读取期间可能提交了新任务、补充配置或收到弹窗回执。只合并未变更的行。
      const merged = new Map(rows.map(task => [task.id, task]))
      const latest = new Map(get().tasks.map(task => [task.id, task]))
      const missing: string[] = []
      for (const task of latest.values()) {
        const row = merged.get(task.id)
        if (!row && deploymentCancellable(task) && before.get(task.id) === task) missing.push(task.id)
        if (before.get(task.id) !== task || (!row && deploymentCancellable(task)) || (row && keepTask(task, row))) {
          merged.set(task.id, task)
        }
      }
      const tasks = [...merged.values()].sort(newestFirst)
      const finished: WebsiteDeploymentTask[] = []
      const registered = new Set(useWebsitesStore.getState().projects.map(project => project.id))
      for (const task of tasks) {
        const previous = latest.get(task.id)
        // 首次读取项目后、读取任务前也可能恰好发布成功。
        if (!previous && task.state === 'succeeded' && task.projectStatus === 'present'
          && task.projectId && !registered.has(task.projectId)) finished.push(task)
        if (!previous || previous === task) continue
        notifyTransition(previous, task)
        if (deploymentPending(previous) && !deploymentPending(task)) finished.push(task)
      }
      const existing = get().tasks
      const unchanged = existing.length === tasks.length && tasks.every((task, i) => existing[i] === task)
      set({ tasks: unchanged ? existing : tasks, status: 'ready', errorMessage: undefined })
      for (const id of missing) void get().verify(gateway, id).catch(() => {
        if (current()) set({ errorMessage: '部署任务未出现在清单中，暂时无法核实进度' })
      })
      if (finished.length) {
        useWebsitesStore.getState().refreshAfterDeployment(gateway, finished.flatMap(task => task.projectId ? [task.projectId] : []))
      }
    } catch (error) {
      if (!current()) return
      set({ status: 'error', errorMessage: messageOf(error, '部署任务加载失败') })
      for (const task of get().tasks.filter(deploymentCancellable)) {
        void get().verify(gateway, task.id).catch(() => { /* 保留列表错误，下一轮重新核实。 */ })
      }
    }
  },
}))

registerSessionCleanup({ id: 'websiteDeploymentsStore', clear: () => useWebsiteDeploymentsStore.getState().clearDisplay() })
