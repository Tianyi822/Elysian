import type {
  CronRunLogsPage,
  ScheduledJob,
  ScheduledJobInput,
  ScheduledRun,
  ScheduledRunSummary,
} from '@elysian/contracts'
import { activeCronRuns, cronRunStatusLabel, hasPendingCronResult, unsettledCronRuns } from '@elysian/contracts'
import { create } from 'zustand'
import { subscribeWhileVisible } from '../adapters/subscribeWhileVisible'
import type { ElysianGateway } from '../contracts/adapters'
import { captureAuthGeneration } from '../utils/authGeneration'
import { messageOf } from '../utils/errorMessage'
import { randomId } from '../utils/randomId'
import { withBusyId, withoutBusyId } from './busyIds'
import { useMessageStore } from './messageStore'
import { createRequestGuard } from './requestGuard'
import { registerSessionCleanup } from './sessionCleanup'

export type CronStoreStatus = 'idle' | 'loading' | 'ready' | 'error'
export type CronJobFilter = 'all' | 'enabled' | 'disabled'

export type CronBatchItemStatus = 'succeeded' | 'failed' | 'pending'

export type CronBatchItemResult = {
  jobId: string
  jobName: string
  status: CronBatchItemStatus
  error?: string
}

export type CronBatchReceipt = {
  action: 'enable' | 'disable' | 'delete'
  items: readonly CronBatchItemResult[]
  succeededCount: number
  failedCount: number
  pendingCount: number
  stoppedEarly: boolean
}

type ReadOptions = { silent?: boolean; throwOnError?: boolean }

type CronState = {
  jobs: readonly ScheduledJob[]
  clockOffset: number
  syncVersion: number
  watch: (gateway: ElysianGateway) => () => void
  timezone: string
  status: CronStoreStatus
  refreshing: boolean
  errorMessage: string | undefined
  filter: CronJobFilter
  togglingIds: readonly string[]
  runningActionIds: readonly string[]
  pendingStops: readonly { jobId: string; runId: string }[]
  unknownRequests: Readonly<Record<string, string>>
  verifyRun: (gateway: ElysianGateway, jobId: string) => Promise<ScheduledRun | undefined>
  dismissRequest: (jobId: string) => void
  runsByJob: Readonly<Record<string, readonly ScheduledRun[]>>
  logPagesByRun: Readonly<Record<string, CronRunLogsPage>>
  clearDisplay: () => void
  setFilter: (filter: CronJobFilter) => void
  load: (gateway: ElysianGateway, options?: { silent?: boolean }) => Promise<void>
  createJob: (gateway: ElysianGateway, input: ScheduledJobInput) => Promise<ScheduledJob | undefined>
  updateJob: (gateway: ElysianGateway, jobId: string, input: ScheduledJobInput) => Promise<ScheduledJob | undefined>
  setEnabled: (gateway: ElysianGateway, jobId: string, enabled: boolean) => Promise<ScheduledJob | undefined>
  deleteJob: (gateway: ElysianGateway, jobId: string) => Promise<boolean>
  runNow: (gateway: ElysianGateway, jobId: string, requestId?: string) => Promise<ScheduledRun | undefined>
  cancelRun: (gateway: ElysianGateway, jobId: string, runId: string) => Promise<ScheduledRun | undefined>
  loadRuns: (gateway: ElysianGateway, jobId: string, limit?: number, options?: ReadOptions) => Promise<readonly ScheduledRun[] | undefined>
  loadRunLogs: (gateway: ElysianGateway, jobId: string, runId: string, offset?: number, options?: ReadOptions) => Promise<CronRunLogsPage | undefined>
  batchSetEnabled: (gateway: ElysianGateway, jobIds: readonly string[], enabled: boolean, options?: { notify?: boolean }) => Promise<CronBatchReceipt>
  batchDelete: (gateway: ElysianGateway, jobIds: readonly string[], options?: { notify?: boolean }) => Promise<CronBatchReceipt>
}

function notify(message: string, tone: 'success' | 'danger' = 'success'): void {
  useMessageStore.getState().notify({ message, tone })
}

function toRunSummary(run: ScheduledRun): ScheduledRunSummary {
  return {
    id: run.id,
    trigger: run.trigger,
    status: run.status,
    resultPending: run.resultPending,
    startedAt: run.startedAt,
    finishedAt: run.finishedAt,
    durationMs: run.durationMs,
    exitCode: run.exitCode,
    errorSummary: run.errorSummary,
  }
}

function buildReceipt(action: CronBatchReceipt['action'], items: CronBatchItemResult[], stoppedEarly: boolean): CronBatchReceipt {
  const succeededCount = items.filter((item) => item.status === 'succeeded').length
  const failedCount = items.filter((item) => item.status === 'failed').length
  const pendingCount = items.filter((item) => item.status === 'pending').length
  return { action, items, succeededCount, failedCount, pendingCount, stoppedEarly }
}

function batchActionLabel(action: CronBatchReceipt['action']): string {
  switch (action) {
    case 'enable': return '批量启用'
    case 'disable': return '批量停用'
    case 'delete': return '批量删除'
  }
}

function withoutJobRuns(runsByJob: Readonly<Record<string, readonly ScheduledRun[]>>, jobId: string): Record<string, readonly ScheduledRun[]> {
  if (!(jobId in runsByJob)) return { ...runsByJob }
  const next = { ...runsByJob }
  delete next[jobId]
  return next
}

const initialDisplay = {
  jobs: [] as readonly ScheduledJob[],
  clockOffset: 0,
  syncVersion: 0,
  timezone: '',
  status: 'idle' as CronStoreStatus,
  refreshing: false,
  errorMessage: undefined as string | undefined,
  filter: 'all' as CronJobFilter,
  togglingIds: [] as readonly string[],
  runningActionIds: [] as readonly string[],
  pendingStops: [] as CronState['pendingStops'],
  unknownRequests: {} as Readonly<Record<string, string>>,
  runsByJob: {} as Readonly<Record<string, readonly ScheduledRun[]>>,
  logPagesByRun: {} as Readonly<Record<string, CronRunLogsPage>>,
}

export const useCronStore = create<CronState>((set, get) => {
  const mutations = createRequestGuard()
  const runsGuard = createRequestGuard()
  const logsGuard = createRequestGuard()
  const runsSeqByJob = new Map<string, number>()
  // 保留最近请求的任务归属，历史列表翻页或裁剪后仍能回收日志。
  const logRequests = new Map<string, { jobId: string }>()
  let stopWatching: (() => void) | undefined
  let recheck: (() => void) | undefined
  let pendingLoad: { stale?: boolean; gateway: ElysianGateway; auth: number; promise: Promise<void> } | undefined

  function advanceRunsSequence(jobId: string) {
    const seq = (runsSeqByJob.get(jobId) ?? 0) + 1
    runsSeqByJob.set(jobId, seq)
    return seq
  }

  // 列表和详情都可能先看到终态，只结算一次。中止受理后仍可能自然完成。
  function settleStops(job: ScheduledJob, runs: readonly ScheduledRunSummary[]) {
    const pending = get().pendingStops
    if (!pending.length) return
    const completed = runs.filter(run => run.status !== 'running' && pending.some(stop => stop.runId === run.id))
    if (!completed.length) return
    set(state => ({ pendingStops: state.pendingStops.filter(stop => !completed.some(run => run.id === stop.runId)) }))
    for (const run of completed) {
      notify('定时任务「' + job.name + '」执行结果：' + cronRunStatusLabel(run) + '（' + run.id + '）',
        run.status === 'succeeded' || run.status === 'cancelled' ? 'success' : 'danger')
    }
  }

  let fallbackTimer: ReturnType<typeof setTimeout> | undefined

  function reconcile(gateway: ElysianGateway) {
    if (recheck) return recheck()
    if (fallbackTimer || document.visibilityState === 'hidden') return
    const current = mutations.capture()
    fallbackTimer = setTimeout(() => {
      fallbackTimer = undefined
      if (!current() || document.visibilityState === 'hidden') return
      if (recheck) recheck()
      else void get().load(gateway, { silent: true })
    }, 40)
  }

  function resultPending(jobId: string, runId?: string) {
    const job = get().jobs.find(item => item.id === jobId)
    if (job && !runId) return hasPendingCronResult(job)
    return (job && unsettledCronRuns(job).some(run => run.id === runId && run.resultPending))
      || get().runsByJob[jobId]?.some(run => run.id === runId && run.resultPending)
  }

  // 配置版本不代表执行顺序。请求发出后已读到新快照时，仅合并确定更新的配置。
  function commitConfiguration(gateway: ElysianGateway, updated: ScheduledJob, before?: ScheduledJob) {
    const latest = get().jobs.find(job => job.id === updated.id)
    if (!latest) return
    let merged = updated
    if (latest !== before) {
      reconcile(gateway)
      if (latest.updatedAt >= updated.updatedAt) return
      merged = { ...updated, lastRun: latest.lastRun, activeRuns: latest.activeRuns }
    }
    commitJobs(state => ({ jobs: state.jobs.map(job => job.id === updated.id ? merged : job) }))
  }

  // 写入回执生效后，之前的列表快照不能再提交或供后续刷新复用。
  function commitJobs(update: (state: CronState) => Partial<CronState>, changedHistory?: string) {
    if (pendingLoad) recheck?.()
    pendingLoad = undefined
    if (changedHistory) advanceRunsSequence(changedHistory)
    set((state) => ({ ...update(state), refreshing: false }))
  }

  function forgetRequest(jobId: string) {
    const requests = { ...get().unknownRequests }
    delete requests[jobId]
    return requests
  }

  function commitDeletion(jobId: string, fromList = false) {
    const logPagesByRun = { ...get().logPagesByRun }
    for (const [runId, request] of logRequests) {
      if (request.jobId !== jobId) continue
      logRequests.delete(runId)
      delete logPagesByRun[runId]
    }
    const update = (state: CronState) => ({
      jobs: state.jobs.filter((job) => job.id !== jobId),
      runsByJob: withoutJobRuns(state.runsByJob, jobId),
      unknownRequests: forgetRequest(jobId),
      pendingStops: state.pendingStops.filter(stop => stop.jobId !== jobId),
      logPagesByRun,
    })
    if (fromList) {
      advanceRunsSequence(jobId)
      set(update)
    } else commitJobs(update, jobId)
  }

  function freezeTargets(jobIds: readonly string[]): { id: string; name: string }[] {
    const jobs = get().jobs
    const seen = new Set<string>()
    const targets: { id: string; name: string }[] = []
    for (const id of jobIds) {
      if (seen.has(id)) continue
      seen.add(id)
      targets.push({ id, name: jobs.find((job) => job.id === id)?.name ?? id })
    }
    return targets
  }

  async function runBatch(
    action: CronBatchReceipt['action'],
    jobIds: readonly string[],
    busyKey: 'togglingIds' | 'runningActionIds',
    executeOne: (id: string) => Promise<() => void>,
    options?: { notify?: boolean },
  ): Promise<CronBatchReceipt> {
    const targets = freezeTargets(jobIds)
    const current = mutations.capture()
    const items: CronBatchItemResult[] = []
    let stoppedEarly = false

    for (let i = 0; i < targets.length; i += 1) {
      const target = targets[i]!
      if (!current()) {
        for (let j = i; j < targets.length; j += 1) {
          const rest = targets[j]!
          items.push({ jobId: rest.id, jobName: rest.name, status: 'pending', error: '会话已变更，未执行' })
        }
        stoppedEarly = true
        break
      }

      const nextBusy = withBusyId(get()[busyKey], target.id)
      if (!nextBusy) {
        items.push({ jobId: target.id, jobName: target.name, status: 'failed', error: '任务正在执行其他操作' })
        for (let j = i + 1; j < targets.length; j += 1) {
          const rest = targets[j]!
          items.push({ jobId: rest.id, jobName: rest.name, status: 'pending', error: '前序操作失败，未执行' })
        }
        stoppedEarly = true
        break
      }
      set({ [busyKey]: nextBusy } as Partial<CronState>)

      try {
        const commit = await executeOne(target.id)
        if (!current()) {
          for (let j = i; j < targets.length; j += 1) {
            const rest = targets[j]!
            items.push({ jobId: rest.id, jobName: rest.name, status: 'pending', error: '会话已变更，未执行' })
          }
          stoppedEarly = true
          break
        }
        commit()
        set((state) => ({ [busyKey]: withoutBusyId(state[busyKey], target.id) } as Partial<CronState>))
        items.push({ jobId: target.id, jobName: target.name, status: 'succeeded' })
      } catch (error) {
        if (!current()) {
          for (let j = i; j < targets.length; j += 1) {
            const rest = targets[j]!
            items.push({ jobId: rest.id, jobName: rest.name, status: 'pending', error: '会话已变更，未执行' })
          }
          stoppedEarly = true
          break
        }
        set((state) => ({ [busyKey]: withoutBusyId(state[busyKey], target.id) } as Partial<CronState>))
        items.push({
          jobId: target.id,
          jobName: target.name,
          status: 'failed',
          error: messageOf(error, `${batchActionLabel(action)}失败`),
        })
        for (let j = i + 1; j < targets.length; j += 1) {
          const rest = targets[j]!
          items.push({ jobId: rest.id, jobName: rest.name, status: 'pending', error: '前序操作失败，未执行' })
        }
        stoppedEarly = true
        break
      }
    }

    const receipt = buildReceipt(action, items, stoppedEarly)
    if (options?.notify !== false && current() && targets.length > 0) {
      notify(
        `${batchActionLabel(action)}：成功 ${receipt.succeededCount}、失败 ${receipt.failedCount}、未执行 ${receipt.pendingCount}`,
        receipt.failedCount > 0 ? 'danger' : 'success',
      )
    }
    return receipt
  }

  return {
    ...initialDisplay,

    watch(gateway) {
      stopWatching?.()
      const current = mutations.capture()
      let resumed = document.visibilityState === 'hidden'
      const unsubscribe = subscribeWhileVisible(() => {
        let live = true
        let timer: ReturnType<typeof setTimeout> | undefined
        // 读取期间再收到通知时，等本轮结束后补读，避免并发刷新覆盖事实。
        const schedule = () => {
          if (timer || !live || !current()) return
          timer = setTimeout(async () => {
            const pending = pendingLoad
            if (pending) await pending.promise
            timer = undefined
            if (!live || !current()) return
            if (pendingLoad) { schedule(); return }
            set(state => ({ syncVersion: state.syncVersion + 1 }))
            await get().load(gateway, { silent: true })
            if (live && current() && get().errorMessage && !timer) {
              timer = setTimeout(() => { timer = undefined; schedule() }, 5000)
            }
          }, 40)
        }
        recheck = schedule
        const leave = gateway.cron.subscribeChanges(id => {
          if (!live || !current()) return
          if (pendingLoad) pendingLoad.stale = true
          if (id) advanceRunsSequence(id)
          else for (const key of runsSeqByJob.keys()) advanceRunsSequence(key)
          schedule()
        })
        if (resumed) {
          set(state => ({ syncVersion: state.syncVersion + 1 }))
          if (pendingLoad) schedule()
          // 运行中的任务由页面两秒轮询在恢复时立即补读。
          else if (!get().pendingStops.length && !get().jobs.some(job => unsettledCronRuns(job).length)) {
            void get().load(gateway, { silent: true })
          }
        }
        resumed = true
        return () => {
          live = false
          clearTimeout(timer)
          leave()
          recheck = undefined
        }
      })
      const stop = () => {
        unsubscribe()
        if (stopWatching === stop) stopWatching = undefined
      }
      stopWatching = stop
      return stop
    },

    clearDisplay() {
      stopWatching?.()
      clearTimeout(fallbackTimer)
      fallbackTimer = undefined
      mutations.invalidate()
      runsGuard.invalidate()
      logsGuard.invalidate()
      runsSeqByJob.clear()
      logRequests.clear()
      pendingLoad = undefined
      set({ ...initialDisplay })
    },

    setFilter(filter) {
      set({ filter })
    },

    load(gateway, options) {
      const auth = captureAuthGeneration()
      if (pendingLoad?.gateway === gateway && pendingLoad.auth === auth) {
        if (!options?.silent) set({ refreshing: true })
        return pendingLoad.promise
      }
      const hadData = get().status === 'ready'
      const operation = { gateway, auth, promise: Promise.resolve(), stale: false }
      pendingLoad = operation
      const current = () => pendingLoad === operation && !operation.stale && auth === captureAuthGeneration()
      set({
        status: hadData ? 'ready' : 'loading',
        refreshing: !options?.silent,
        errorMessage: undefined,
      })

      operation.promise = (async () => {
        try {
          const report = await gateway.cron.listJobs()
          if (!current()) return
          const ids = new Set(report.jobs.map(job => job.id))
          for (const job of get().jobs) {
            if (!ids.has(job.id)) commitDeletion(job.id, true)
          }
          const followUp = new Map<string, string[]>()
          for (const { jobId, runId: id } of get().pendingStops) {
            const job = report.jobs.find(item => item.id === jobId)
            if (!job || unsettledCronRuns(job).some(run => run.id === id)) continue
            if (job.lastRun?.id === id) settleStops(job, [job.lastRun])
            else followUp.set(job.id, [...(followUp.get(job.id) ?? []), id])
          }
          const serverNow = Date.parse(report.serverNow ?? '')
          set({
            clockOffset: Number.isFinite(serverNow) ? serverNow - Date.now() : 0,
            jobs: report.jobs,
            timezone: report.timezone,
            status: 'ready',
            errorMessage: undefined,
          })
          // 最新记录可能是另一条执行或跳过记录。仅在目标退出活动集合时按任务补读。
          await Promise.all([...followUp].map(async ([jobId, ended]) => {
            const runs = await get().loadRuns(gateway, jobId, 50, { silent: true })
            if (!current() || !runs) return
            const missing = ended.filter(id => !runs.some(run => run.id === id))
            if (missing.length) {
              set(state => ({ pendingStops: state.pendingStops.filter(stop => !missing.includes(stop.runId)) }))
              notify('执行记录已超出保留范围，无法核实中止结果', 'danger')
            }
          }))
        } catch (error) {
          if (!current()) return
          const message = messageOf(error, '定时任务列表读取失败')
          set({
            status: hadData ? 'ready' : 'error',
            errorMessage: message,
          })
          if (hadData && !options?.silent) notify(message, 'danger')
        } finally {
          if (pendingLoad === operation) {
            pendingLoad = undefined
            if (auth === captureAuthGeneration()) set({ refreshing: false })
          }
        }
      })()
      return operation.promise
    },

    async createJob(gateway, input) {
      const current = mutations.capture()
      const created = await gateway.cron.createJob(input)
      if (!current()) return undefined
      commitJobs((state) => ({
        jobs: state.jobs.some((job) => job.id === created.id) ? state.jobs : [...state.jobs, created],
      }))
      notify(`定时任务「${created.name}」已创建`)
      return created
    },

    async updateJob(gateway, jobId, input) {
      const current = mutations.capture()
      const before = get().jobs.find(job => job.id === jobId)
      const updated = await gateway.cron.updateJob(jobId, input)
      if (!current()) return undefined
      commitConfiguration(gateway, updated, before)
      notify(`定时任务「${updated.name}」已更新`)
      return updated
    },

    async setEnabled(gateway, jobId, enabled) {
      const nextBusy = withBusyId(get().togglingIds, jobId)
      if (!nextBusy) return undefined
      const current = mutations.capture()
      set({ togglingIds: nextBusy })
      try {
        const before = get().jobs.find(job => job.id === jobId)
        const updated = await gateway.cron.setEnabled(jobId, enabled)
        if (!current()) return undefined
        commitConfiguration(gateway, updated, before)
        notify(`定时任务「${updated.name}」已${enabled ? '启用' : '停用'}`)
        return updated
      } catch (error) {
        if (current()) notify(messageOf(error, '切换任务状态失败'), 'danger')
        return undefined
      } finally {
        if (current()) set((state) => ({ togglingIds: withoutBusyId(state.togglingIds, jobId) }))
      }
    },

    async deleteJob(gateway, jobId) {
      if (resultPending(jobId)) return false
      const nextBusy = withBusyId(get().runningActionIds, jobId)
      if (!nextBusy) return false
      const current = mutations.capture()
      const label = get().jobs.find((job) => job.id === jobId)?.name ?? jobId
      set({ runningActionIds: nextBusy })
      try {
        await gateway.cron.deleteJob(jobId)
        if (!current()) return false
        commitDeletion(jobId)
        notify(`定时任务「${label}」已删除`)
        return true
      } catch (error) {
        if (current()) notify(messageOf(error, '删除定时任务失败'), 'danger')
        return false
      } finally {
        if (current()) set((state) => ({ runningActionIds: withoutBusyId(state.runningActionIds, jobId) }))
      }
    },

    dismissRequest(jobId) {
      set({ unknownRequests: forgetRequest(jobId) })
    },

    async verifyRun(gateway, jobId) {
      const id = get().unknownRequests[jobId]
      if (id) return get().runNow(gateway, jobId, id)
    },

    async runNow(gateway, jobId, requestId) {
      if (requestId === undefined && resultPending(jobId)) return
      const nextBusy = withBusyId(get().runningActionIds, jobId)
      if (!nextBusy || (requestId === undefined && get().unknownRequests[jobId])) return undefined
      const current = mutations.capture()
      const before = get().jobs.find(job => job.id === jobId)
      const label = before?.name ?? jobId
      const key = requestId === undefined ? randomId() : requestId
      set({ runningActionIds: nextBusy })
      try {
        if (requestId !== undefined) {
          const run = await gateway.cron.lookupRun(jobId, requestId)
          if (!current() || (before && !get().jobs.some(job => job.id === jobId))) return
          if (!run) {
            notify('暂时无法确认原请求，可能尚未受理或已超过 24 小时核实期限', 'danger')
            return
          }
          set({ unknownRequests: forgetRequest(jobId) })
          notify(`已核实定时任务「${label}」的原执行结果：${cronRunStatusLabel(run)}（${run.id}）`)
          reconcile(gateway)
          return run
        }
        const run = await gateway.cron.runNow(jobId, key)
        if (!current()) return
        const job = get().jobs.find(job => job.id === jobId)
        if (before && !job) return
        const history = get().runsByJob[jobId] ?? []
        const known = history.find(item => item.id === run.id)
        const latest = job?.lastRun
        if (resultPending(jobId, run.id) || (known && known.status !== 'running') || (latest && (latest.id === run.id
          ? latest.status !== 'running' : Date.parse(latest.startedAt) >= Date.parse(run.startedAt)))) {
          recheck?.()
          return known
        }
        commitJobs(state => ({
          runsByJob: { ...state.runsByJob, [jobId]: [run, ...history.filter(item => item.id !== run.id)].slice(0, 50) },
          jobs: state.jobs.map(item => item.id === jobId ? {
            ...item, lastRun: toRunSummary(run),
            activeRuns: [run, ...(item.activeRuns ?? []).filter(r => r.id !== run.id)].filter(r => r.status === 'running'),
          } : item),
        }), jobId)
        notify(run.resultPending ? `定时任务「${label}」执行已结束，结果待保存` : `定时任务「${label}」已触发执行`)
        return run
      } catch (error) {
        if (!current() || (before && !get().jobs.some(job => job.id === jobId))) return
        if (requestId === undefined && error instanceof Error && 'uncertain' in error && error.uncertain) {
          set(state => ({ unknownRequests: { ...state.unknownRequests, [jobId]: key } }))
        }
        notify(messageOf(error, requestId === undefined ? '触发定时任务失败' : '核实原请求失败'), 'danger')
      } finally {
        if (current()) set(state => ({ runningActionIds: withoutBusyId(state.runningActionIds, jobId) }))
      }
    },

    async cancelRun(gateway, jobId, runId) {
      if (resultPending(jobId, runId)) return
      if (get().pendingStops.some(stop => stop.runId === runId)) return
      const nextBusy = withBusyId(get().runningActionIds, jobId)
      if (!nextBusy) return undefined
      const current = mutations.capture()
      set({ runningActionIds: nextBusy })
      try {
        const run = await gateway.cron.cancelRun(jobId, runId)
        if (!current()) return undefined
        const job = get().jobs.find(item => item.id === jobId)
        const known = get().runsByJob[jobId]?.find(item => item.id === runId)
        if (run.resultPending || resultPending(jobId, runId)) {
          reconcile(gateway)
          return
        }
        if (run.status === 'running') {
          if (!job || (known && known.status !== 'running')) return
          if (job.activeRuns !== undefined || !known) {
            if (!activeCronRuns(job).some(item => item.id === runId)) return
          }
          set(state => ({ pendingStops: [...state.pendingStops, { jobId, runId }] }))
          notify('已请求中止')
          recheck?.()
          return run
        }
        commitJobs((state) => {
          const prevRuns = state.runsByJob[jobId]
          const nextRunsByJob = prevRuns
            ? { ...state.runsByJob, [jobId]: prevRuns.map((item) => (item.id === run.id ? run : item)) }
            : state.runsByJob
          return {
            runsByJob: nextRunsByJob,
            jobs: state.jobs.map((job) =>
              job.id === jobId
                ? { ...job, lastRun: job.lastRun?.id === run.id ? toRunSummary(run) : job.lastRun,
                    activeRuns: job.activeRuns?.filter(item => item.id !== run.id) }
                : job,
            ),
          }
        }, jobId)
        notify(`执行结果：${cronRunStatusLabel(run)}`)
        return run
      } catch (error) {
        if (current()) {
          notify(messageOf(error, '中止定时任务失败'), 'danger')
          recheck?.()
        }
        return undefined
      } finally {
        if (current()) set((state) => ({ runningActionIds: withoutBusyId(state.runningActionIds, jobId) }))
      }
    },

    async loadRuns(gateway, jobId, limit, options) {
      const seq = advanceRunsSequence(jobId)
      const isActive = runsGuard.capture()
      try {
        const runs = await gateway.cron.listRuns(jobId, limit)
        if (!isActive() || runsSeqByJob.get(jobId) !== seq) return undefined
        set((state) => ({
          runsByJob: { ...state.runsByJob, [jobId]: runs },
        }))
        const job = get().jobs.find(item => item.id === jobId)
        if (job) settleStops(job, runs)
        return runs
      } catch (error) {
        if (!isActive() || runsSeqByJob.get(jobId) !== seq) return
        if (options?.throwOnError) throw error
        if (!options?.silent) {
          notify(messageOf(error, '读取执行历史失败'), 'danger')
        }
        return undefined
      }
    },

    async loadRunLogs(gateway, jobId, runId, offset = 0, options) {
      const request = { jobId }
      logRequests.set(runId, request)
      const isActive = logsGuard.capture()
      const current = () => isActive() && logRequests.get(runId) === request
      try {
        const page = await gateway.cron.readRunLogs(jobId, runId, offset)
        if (!current()) return undefined
        set((state) => {
          const prev = state.logPagesByRun[runId]
          const merged: CronRunLogsPage =
            offset > 0 && prev && prev.next === offset
              ? { ...page, lines: [...prev.lines, ...page.lines] }
              : page
          return {
            logPagesByRun: { ...state.logPagesByRun, [runId]: merged },
          }
        })
        return page
      } catch (error) {
        if (!current()) return
        if (options?.throwOnError) throw error
        if (!options?.silent) {
          notify(messageOf(error, '读取执行日志失败'), 'danger')
        }
        return undefined
      }
    },

    batchSetEnabled(gateway, jobIds, enabled, options) {
      return runBatch(enabled ? 'enable' : 'disable', jobIds, 'togglingIds', async (id) => {
        const before = get().jobs.find(job => job.id === id)
        const updated = await gateway.cron.setEnabled(id, enabled)
        return () => commitConfiguration(gateway, updated, before)
      }, options)
    },

    batchDelete(gateway, jobIds, options) {
      return runBatch('delete', jobIds, 'runningActionIds', async (id) => {
        if (resultPending(id)) throw new Error('执行结果待保存，暂时不能删除')
        await gateway.cron.deleteJob(id)
        return () => commitDeletion(id)
      }, options)
    },
  }
})

registerSessionCleanup({ id: 'cron', clear: () => useCronStore.getState().clearDisplay() })
