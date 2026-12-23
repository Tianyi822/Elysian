import { registerSessionCleanup } from './sessionCleanup'
import { create } from 'zustand'
import type { DatabaseContainerEngine, FirewallRule } from '@elysian/contracts'
import type { ElysianGateway, RootDiskUsage } from '../contracts/adapters'
import { captureAuthGeneration } from '../utils/authGeneration'

type OverviewValues = {
  agent: number
  containers: number
  images: number
  disk: RootDiskUsage
  databases: Record<DatabaseContainerEngine, number>
  sqlite: number
  ports: number
  websites: number
}

type OverviewKey = keyof OverviewValues
// 项存在即表示首读已结束；没有值时由卡片显示破折号。
type OverviewMetrics = { [K in OverviewKey]?: { value?: OverviewValues[K] } }

function countPorts(rules: readonly FirewallRule[]): number {
  const intervals = rules.map(({ port, portTo }) => [port, portTo ?? port] as const)
    .sort(([left], [right]) => left - right)
  let count = 0
  let lastPort = 0
  for (const [from, to] of intervals) {
    if (to <= lastPort) continue
    count += to - Math.max(from - 1, lastPort)
    lastPort = to
  }
  return count
}

const readers: { [K in OverviewKey]: (gateway: ElysianGateway, signal: AbortSignal) => Promise<OverviewValues[K]> } = {
  agent: async ({ agentConversation }, signal) => agentConversation.available
    ? agentConversation.activeSessionCount(signal) : 0,
  containers: async ({ containers }) => (await containers.list()).length,
  images: async ({ containers }) => new Set((await containers.listImages()).map(image => image.id)).size,
  disk: ({ platformDisk }, signal) => platformDisk.readRoot(signal),
  databases: async ({ databases }) => {
    const counts = { MySQL: 0, MariaDB: 0, Redis: 0 }
    for (const row of await databases.list()) {
      if (row.status !== 'missing') counts[row.engine]++
    }
    return counts
  },
  sqlite: ({ databases }, signal) => databases.sqliteFileCount(signal),
  ports: async ({ firewall }) => countPorts(await firewall.list()),
  websites: async ({ websites }) => (await websites.list()).projects.length,
}

const overviewKeys = Object.keys(readers) as OverviewKey[]
export const LIVE_OVERVIEW_KEYS = ['agent', 'disk'] as const

type OverviewRead = { controller: AbortController; promise: Promise<void> }

export const useDashboardOverviewStore = create<{
  metrics: OverviewMetrics
  load: (gateway: ElysianGateway, keys?: readonly OverviewKey[]) => Promise<void>
  clearDisplay: () => void
}>((set, get) => {
  const pending = new Map<OverviewKey, OverviewRead>()
  let boundGateway: ElysianGateway | undefined
  let boundAuth: number | undefined

  function clearDisplay() {
    for (const read of pending.values()) read.controller.abort()
    pending.clear()
    boundGateway = undefined
    boundAuth = undefined
    set({ metrics: {} })
  }

  function read<K extends OverviewKey>(gateway: ElysianGateway, auth: number, key: K): Promise<void> {
    const existing = pending.get(key)
    if (existing) return existing.promise
    const controller = new AbortController()
    const current = () => pending.get(key) === operation && auth === captureAuthGeneration()
    const update = (metric: { value?: OverviewValues[K] }) => {
      if (current()) set(state => ({ metrics: { ...state.metrics, [key]: metric } }))
    }
    const operation = {
      controller,
      promise: Promise.resolve().then(() => {
        controller.signal.throwIfAborted()
        return readers[key](gateway, controller.signal)
      })
        .then(value => update({ value }), () => {
          if (get().metrics[key] === undefined) update({})
        })
        .finally(() => { if (pending.get(key) === operation) pending.delete(key) }),
    }
    pending.set(key, operation)
    return operation.promise
  }

  return {
    metrics: {},
    async load(gateway, keys = overviewKeys) {
      const auth = captureAuthGeneration()
      if (boundGateway !== gateway || boundAuth !== auth) {
        clearDisplay()
        boundGateway = gateway
        boundAuth = auth
      }
      await Promise.all(keys.map(key => read(gateway, auth, key)))
    },
    clearDisplay,
  }
})

registerSessionCleanup({ id: 'dashboardOverviewStore', clear: () => useDashboardOverviewStore.getState().clearDisplay() })
