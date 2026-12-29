import { useEffect, useRef, useState } from 'react'
import { unsettledCronRuns, type ScheduledJob } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { subscribeWhileVisible } from '../../adapters/subscribeWhileVisible'
import { ConfirmDialog } from '../../components/ConfirmDialog'
import { DemoBadge } from '../../components/DemoBadge'
import { deferredView } from '../../components/deferredView'
import { ErrorState, LoadingState } from '../../components/states/StateViews'
import { StaleDataBanner } from '../../components/states/StaleDataBanner'
import { useSilentPolling } from '../../components/useSilentPolling'
import { CronRequestNotice } from './CronRequestNotice'
import { useCronStore } from '../../stores/cronStore'
import { cronTimezoneLabel } from '../../utils/cronTime'
import { isDockerRuntime } from '../../utils/isDockerRuntime'
import { CronTablePanel } from './CronTablePanel'

const CronJobDialog = deferredView(() => import('./CronJobDialog').then((m) => m.CronJobDialog))
const CronDetailSheet = deferredView(() => import('./CronDetailSheet').then((m) => m.CronDetailSheet))

/**
 * 定时任务管理页：组合四态、局部刷新、运行中可见轮询（每 2 秒静默刷新）、
 * 演示状态徽标，并按需加载新建/编辑弹窗与详情日志抽屉。
 */
export function CronPage() {
  const gateway = useGateway()
  const clockOffset = useCronStore(s => s.clockOffset)
  const watch = useCronStore(s => s.watch)
  const status = useCronStore((s) => s.status)
  const jobs = useCronStore((s) => s.jobs)
  const timezone = useCronStore((s) => s.timezone)
  const refreshing = useCronStore((s) => s.refreshing)
  const errorMessage = useCronStore((s) => s.errorMessage)
  const filter = useCronStore((s) => s.filter)
  const togglingIds = useCronStore((s) => s.togglingIds)
  const pendingStops = useCronStore(s => s.pendingStops)
  const unknownRequests = useCronStore(s => s.unknownRequests)
  const runningActionIds = useCronStore((s) => s.runningActionIds)

  const load = useCronStore((s) => s.load)
  const setFilter = useCronStore((s) => s.setFilter)
  const setEnabled = useCronStore((s) => s.setEnabled)
  const deleteJob = useCronStore((s) => s.deleteJob)
  const runNow = useCronStore((s) => s.runNow)
  const cancelRun = useCronStore((s) => s.cancelRun)
  const batchSetEnabled = useCronStore((s) => s.batchSetEnabled)
  const batchDelete = useCronStore((s) => s.batchDelete)

  const [dialogTarget, setDialogTarget] = useState<ScheduledJob | null | undefined>(undefined)
  const [detailJobId, setDetailJobId] = useState<string | null>(null)
  const [hasOpenedDetail, setHasOpenedDetail] = useState(false)
  const [deleteTarget, setDeleteTarget] = useState<ScheduledJob | null>(null)

  useEffect(() => {
    void load(gateway, { silent: true })
  }, [gateway, load])

  useEffect(() => watch(gateway), [gateway, watch])

  const hasRunning = pendingStops.length > 0 || jobs.some(job => unsettledCronRuns(job).length > 0)
  const deadlines = useRef(new Map<string, { at: number; version: string; retryAt?: number }>())
  useEffect(() => {
    const previous = deadlines.current
    deadlines.current = new Map()
    if (status !== 'ready') return

    const now = Date.now() + clockOffset
    let wakeAt = Infinity
    for (const job of jobs) {
      if (!job.enabled || !job.nextRunAt) continue
      const next = Date.parse(job.nextRunAt)
      if (!Number.isFinite(next)) continue
      const prior = previous.get(job.id)
      const version = job.updatedAt
      const due = prior?.version === version && prior.at <= now ? prior : { at: next, version }
      const confirmed = job.lastRun?.trigger === 'scheduled' && Date.parse(job.lastRun.startedAt) >= due.at
      // 下次时间可能先推进。复核时刻固定，途中的刷新既不推迟也不取消它。
      if (due.at <= now && !confirmed) {
        const retryAt = due.retryAt ?? now + 2000
        if (retryAt > now || next === due.at) {
          deadlines.current.set(job.id, { ...due, retryAt })
          if (retryAt > now) wakeAt = Math.min(wakeAt, retryAt)
          continue
        }
      }
      if (next > now) {
        deadlines.current.set(job.id, { at: next, version })
        wakeAt = Math.min(wakeAt, next)
      }
    }
    if (hasRunning) return

    return subscribeWhileVisible(() => {
      let timer: ReturnType<typeof setTimeout>
      let active = true
      const read = async () => {
        await load(gateway, { silent: true })
        if (active && useCronStore.getState().errorMessage) {
          timer = setTimeout(read, 60_000)
        }
      }
      const arm = () => {
        const delay = wakeAt - Date.now() - clockOffset
        timer = delay > 2_147_483_647
          ? setTimeout(arm, 2_147_483_647)
          : setTimeout(read, Math.max(0, delay))
      }
      if (Number.isFinite(wakeAt)) arm()
      return () => {
        active = false
        clearTimeout(timer)
      }
    })
  }, [clockOffset, gateway, hasRunning, jobs, load, status])

  useSilentPolling(
    async () => {
      await load(gateway, { silent: true })
      const err = useCronStore.getState().errorMessage
      if (err) throw new Error(err)
    },
    {
      intervalMs: 2000,
      enabled: status === 'ready' && hasRunning,
      pauseOnHidden: true,
      scope: gateway,
    },
  )

  const detailJob = detailJobId ? jobs.find((job) => job.id === detailJobId) ?? null : null
  const deleting = deleteTarget ? runningActionIds.includes(deleteTarget.id) : false

  if (status === 'loading' || status === 'idle') {
    return <LoadingState label="正在加载定时任务…" />
  }

  if (status === 'error') {
    return (
      <ErrorState
        title="定时任务加载失败"
        description={errorMessage}
        onRetry={() => void load(gateway)}
      />
    )
  }

  return (
    <div className="-mt-4 md:-mt-6">
      <CronTablePanel
        afterToolbar={
          <>
            {jobs.filter(job => unknownRequests[job.id]).map(job => <CronRequestNotice key={job.id} job={job} />)}
            {errorMessage ? (
              <StaleDataBanner error={errorMessage} onRetry={() => void load(gateway)} />
            ) : null}
            {!isDockerRuntime() ? (
              <div className="flex flex-wrap items-center justify-between gap-2 panel-surface px-4 py-3">
                <DemoBadge />
                {timezone ? <span className="text-xs text-fg-muted">时区：{cronTimezoneLabel(timezone)}</span> : null}
              </div>
            ) : timezone ? (
              <p className="text-xs text-fg-muted">调度时区：{cronTimezoneLabel(timezone)}</p>
            ) : null}
          </>
        }
        jobs={jobs}
        timezone={timezone}
        filter={filter}
        onFilterChange={setFilter}
        refreshing={refreshing}
        togglingIds={togglingIds}
        runningActionIds={runningActionIds}
        cancellingIds={pendingStops.map(stop => stop.runId)}
        unknownRequests={unknownRequests}
        onRefresh={() => void load(gateway)}
        onCreate={() => setDialogTarget(null)}
        onEdit={(job) => {
          setDetailJobId(null)
          setDialogTarget(job)
        }}
        onViewDetail={(job) => {
          setHasOpenedDetail(true)
          setDetailJobId(job.id)
        }}
        onToggleEnabled={(job, next) => void setEnabled(gateway, job.id, next)}
        onRunNow={(job) => void runNow(gateway, job.id)}
        onCancelRun={(job, runId) => void cancelRun(gateway, job.id, runId)}
        onDelete={(job) => setDeleteTarget(job)}
        onBatchSetEnabled={(ids, next) => batchSetEnabled(gateway, ids, next, { notify: false })}
        onBatchDelete={(ids) => batchDelete(gateway, ids, { notify: false })}
      />

      {dialogTarget !== undefined ? (
        <CronJobDialog
          job={dialogTarget}
          closeLoading={() => setDialogTarget(undefined)}
          onClose={() => setDialogTarget(undefined)}
        />
      ) : null}

      {hasOpenedDetail ? (
        <CronDetailSheet
          job={detailJob}
          timezone={timezone}
          closeLoading={() => {
            setDetailJobId(null)
            setHasOpenedDetail(false)
          }}
          onClose={() => setDetailJobId(null)}
          onEdit={(job) => {
            setDetailJobId(null)
            setDialogTarget(job)
          }}
          onDelete={(job) => setDeleteTarget(job)}
        />
      ) : null}

      {deleteTarget ? (
        <ConfirmDialog
          title={`删除定时任务「${deleteTarget.name}」？`}
          description={<p className="mt-2 text-xs text-fg-muted">删除后将移除该任务及其执行历史与日志，且无法恢复。</p>}
          confirmLabel="确认删除"
          danger
          busy={deleting}
          blockCloseWhileBusy
          onClose={() => setDeleteTarget(null)}
          onConfirm={() => {
            const targetId = deleteTarget.id
            void deleteJob(gateway, targetId).then((removed) => {
              if (removed) {
                setDeleteTarget(null)
                setDetailJobId((current) => (current === targetId ? null : current))
              }
            })
          }}
        />
      ) : null}
    </div>
  )
}
