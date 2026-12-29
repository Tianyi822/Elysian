import { useEffect, useRef, useState } from 'react'
import {
  activeCronRuns,
  cronRunStatusLabel,
  hasPendingCronResult,
  CRON_OVERLAP_POLICY_LABELS,
  CRON_RUN_STATUS_LABELS,
  CRON_RUN_TRIGGER_LABELS,
  CRON_RUNTIME_LABELS,
  type ScheduledJob,
} from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { Button } from '../../components/Button'
import { IconButton } from '../../components/IconButton'
import { RefreshButton } from '../../components/RefreshState'
import { ScrollArea } from '../../components/ScrollArea'
import { StatusTag } from '../../components/StatusTag'
import { Sheet, SheetContent, SheetHeader, SheetTitle } from '../../components/easyui/Sheet'
import { Pencil, Play, Square, Trash2, X } from '../../components/icons'
import { useSilentPolling } from '../../components/useSilentPolling'
import { CronRequestNotice } from './CronRequestNotice'
import { useCronStore } from '../../stores/cronStore'
import { cronTimezoneLabel, formatCronTime } from '../../utils/cronTime'
import { CRON_RUN_STATUS_TONES, formatCronDuration } from './CronTablePanel'

const EMPTY_RUNS: readonly [] = []

export interface CronDetailSheetProps {
  job: ScheduledJob | null
  timezone: string
  onClose: () => void
  onEdit: (job: ScheduledJob) => void
  onDelete: (job: ScheduledJob) => void
}

function CronDetailContent({
  job,
  open,
  timezone,
  onClose,
  onEdit,
  onDelete,
}: {
  job: ScheduledJob
  open: boolean
  timezone: string
  onClose: () => void
  onEdit: (job: ScheduledJob) => void
  onDelete: (job: ScheduledJob) => void
}) {
  const gateway = useGateway()
  const history = useCronStore(s => s.runsByJob[job.id] ?? EMPTY_RUNS)
  const byId = new Map(history.map(run => [run.id, run]))
  for (const run of job.activeRuns ?? []) {
    const known = byId.get(run.id)
    if (!known || (known.status === 'running' && run.resultPending)) byId.set(run.id, run)
  }
  const runs = [...byId.values()].sort((a, b) =>
    Date.parse(b.startedAt) - Date.parse(a.startedAt) || b.id.localeCompare(a.id))
  const active = activeCronRuns(job)
  const multiple = active.length > 1
  const pending = hasPendingCronResult(job) || runs.some(run => run.resultPending)
  const pendingStops = useCronStore(s => s.pendingStops)
  const unknownRequests = useCronStore(s => s.unknownRequests)
  const runningActionIds = useCronStore((s) => s.runningActionIds)
  const syncVersion = useCronStore(s => s.syncVersion)
  const loadRuns = useCronStore((s) => s.loadRuns)
  const loadRunLogs = useCronStore((s) => s.loadRunLogs)
  const runNow = useCronStore((s) => s.runNow)
  const cancelRun = useCronStore((s) => s.cancelRun)

  const [selectedRunId, setSelectedRunId] = useState<string | null>(multiple ? null : active[0]?.id ?? job.activeRuns?.[0]?.id ?? job.lastRun?.id ?? null)
  // 仅在打开时尚无任何记录的情况下允许首次自动选中。
  const initialSelection = useRef(!multiple && !selectedRunId)
  const [runsLoading, setRunsLoading] = useState(false)
  const [logsLoading, setLogsLoading] = useState(false)
  const [loadingMore, setLoadingMore] = useState(false)
  const [pollError, setPollError] = useState<string | undefined>(undefined)

  const logViewportRef = useRef<HTMLPreElement>(null)
  const busy = runningActionIds.includes(job.id)
  const logPage = useCronStore((s) => (selectedRunId ? s.logPagesByRun[selectedRunId] : undefined))

  const selectedRun = runs.find((run) => run.id === selectedRunId) ?? null
  const canStop = selectedRun?.status === 'running' && !selectedRun.resultPending && !logPage?.resultPending &&
    (!job.activeRuns || active.some(run => run.id === selectedRunId))
  const stopping = pendingStops.some(stop => stop.runId === selectedRunId)
  const activeRunningRun =
    runs.find((run) => run.status === 'running' && !run.resultPending && (!job.activeRuns || active.some(item => item.id === run.id))) ??
    (job.lastRun?.status === 'running' && !job.lastRun.resultPending && !runs.some((run) => run.id === job.lastRun?.id)
      ? job.lastRun
      : null)

  // 打开抽屉或切换任务时加载执行历史与最新记录日志
  useEffect(() => {
    if (!open) return
    let active = true
    setRunsLoading(true)
    setPollError(undefined)
    void loadRuns(gateway, job.id, 50).then((loaded) => {
      if (!active) return
      setRunsLoading(false)
      if (!loaded) return
      const canSelectFirst = initialSelection.current && !multiple && loaded.filter(run => run.status === 'running' && !run.resultPending).length <= 1
      initialSelection.current = false
      setSelectedRunId((current) => {
        if (current) {
          // 原目标已被裁剪时清空选择，后续刷新也不能改停另一条记录。
          return loaded.some(run => run.id === current) || job.activeRuns?.some(run => run.id === current) ? current : null
        }
        return canSelectFirst ? loaded[0]?.id ?? null : null
      })
    })
    return () => { active = false }
  }, [gateway, job.id, job.lastRun?.id, job.lastRun?.status, job.lastRun?.resultPending, loadRuns, open, syncVersion])

  // 选中运行记录变化时从头读取输出日志
  useEffect(() => {
    if (!open || !selectedRunId) return
    let active = true
    setLogsLoading(true)
    void loadRunLogs(gateway, job.id, selectedRunId, 0).then(() => {
      if (active) setLogsLoading(false)
    })
    return () => { active = false }
  }, [gateway, job.id, loadRunLogs, open, selectedRunId])

  const shouldPollLogs = Boolean(
    selectedRunId && (
      selectedRun?.status === 'running' ||
      logPage?.status === 'running' ||
      (!selectedRun && activeRunningRun?.id === selectedRunId)
    ),
  )
  const shouldPoll = Boolean(activeRunningRun || pending || shouldPollLogs)

  useSilentPolling(
    async () => {
      const options = { silent: true, throwOnError: true }
      let failure = '执行状态同步失败'
      try {
        // 被通知或新请求取代时没有结果，也无需退避。
        const updatedRuns = await loadRuns(gateway, job.id, 50, options)
        if (!updatedRuns) return
        if (selectedRunId && shouldPollLogs) {
          failure = '输出日志续读失败'
          const currentOffset = useCronStore.getState().logPagesByRun[selectedRunId]?.next ?? 0
          const page = await loadRunLogs(gateway, job.id, selectedRunId, currentOffset, options)
          if (!page) return
        }
        setPollError(undefined)
      } catch (error) {
        setPollError(failure + '，将自动重试')
        throw error
      }
    },
    {
      intervalMs: 2000,
      enabled: open && shouldPoll,
      pauseOnHidden: true,
      scope: `${job.id}:${selectedRunId ?? ''}`,
    },
  )

  const handleManualRefresh = () => {
    setRunsLoading(true)
    setPollError(undefined)
    void loadRuns(gateway, job.id, 50).then(() => setRunsLoading(false))
    if (selectedRunId) {
      setLogsLoading(true)
      void loadRunLogs(gateway, job.id, selectedRunId, 0).then(() => setLogsLoading(false))
    }
  }

  const handleRunNow = async () => {
    const started = await runNow(gateway, job.id)
    if (started) setSelectedRunId(started.id)
  }

  const handleCancel = async () => {
    if (!canStop || stopping) return
    await cancelRun(gateway, job.id, selectedRun.id)
  }

  const handleLoadMore = async () => {
    if (!selectedRunId || !logPage || logPage.next >= logPage.total || loadingMore) return
    setLoadingMore(true)
    try {
      await loadRunLogs(gateway, job.id, selectedRunId, logPage.next)
    } finally {
      setLoadingMore(false)
    }
  }

  const payloadLabel =
    job.payload.mode === 'inline'
      ? `内联脚本（${job.payload.runtime ? CRON_RUNTIME_LABELS[job.payload.runtime] : '未知'}）`
      : '宿主机文件'

  return (
    <>
      <SheetHeader>
        <div className="flex min-w-0 items-start gap-3">
          <div className="min-w-0 flex-1">
            <div className="flex min-w-0 flex-wrap items-center gap-2">
              <SheetTitle className="min-w-0 text-base font-semibold [overflow-wrap:anywhere]">
                {job.name}
              </SheetTitle>
              <StatusTag
                label={job.enabled ? '已启用' : '已停用'}
                tone={job.enabled ? 'success' : 'neutral'}
              />
              {activeRunningRun && (
                <StatusTag label={CRON_RUN_STATUS_LABELS.running} tone={CRON_RUN_STATUS_TONES.running} />
              )}
            </div>
            {job.description && (
              <p className="mt-1 text-xs text-fg-muted [overflow-wrap:anywhere]">{job.description}</p>
            )}
          </div>
          <IconButton label="关闭详情" variant="ghost" tooltip={false} onPress={onClose}>
            <X aria-hidden size={16} />
          </IconButton>
        </div>
      </SheetHeader>

      <ScrollArea label="定时任务详情正文" className="min-h-0 flex-1">
        <div className="space-y-5 px-4 py-4 sm:px-5">
          {unknownRequests[job.id] && <CronRequestNotice job={job} />}
          {pending && <p className="text-sm text-warning">执行已结束，结果待保存。保存成功后可再次执行或删除任务。</p>}
          {activeRunningRun && !canStop && (
            <p className="text-sm text-fg-muted">请在执行历史中选择要停止的运行记录。</p>
          )}
          <div className="flex flex-wrap items-center gap-2">
            {canStop ? (
              <Button
                type="button"
                variant="destructive"
                size="sm"
                disabled={busy || stopping}
                isLoading={busy}
                loadingText="停止中…"
                leftIcon={<Square aria-hidden size={13} />}
                onClick={() => void handleCancel()}
              >
                {stopping ? '已请求中止' : '停止运行'}
              </Button>
            ) : null}
            <Button
              type="button"
              variant="primary"
              size="sm"
              disabled={busy || pending || Boolean(unknownRequests[job.id]) || Boolean(activeRunningRun && job.overlapPolicy === 'skip')}
              leftIcon={<Play aria-hidden size={13} />}
              onClick={() => void handleRunNow()}
            >
              立即执行
            </Button>
            <RefreshButton
              className="ml-auto"
              onPress={handleManualRefresh}
              busy={runsLoading || logsLoading}
              label="刷新执行记录与日志"
            />
          </div>

          {pollError && (
            <p role="alert" className="text-xs text-danger">{pollError}</p>
          )}

          <section aria-label="配置摘要" className="space-y-2 rounded-xl border border-line p-4">
            <h3 className="text-sm font-medium text-fg">配置摘要</h3>
            <dl className="divide-y divide-line text-xs">
              <div className="grid grid-cols-[6rem_minmax(0,1fr)] gap-3 py-1.5">
                <dt className="text-fg-muted">定时规则</dt>
                <dd className="min-w-0 [overflow-wrap:anywhere]">
                  <code className="font-mono text-fg">{job.schedule}</code>
                  {timezone && <span className="ml-2 text-fg-muted">{cronTimezoneLabel(timezone)}</span>}
                </dd>
              </div>
              <div className="grid grid-cols-[6rem_minmax(0,1fr)] gap-3 py-1.5">
                <dt className="text-fg-muted">下次执行</dt>
                <dd className="tabular-nums text-fg">
                  {job.enabled ? formatCronTime(job.nextRunAt, timezone) : '已停用'}
                </dd>
              </div>
              <div className="grid grid-cols-[6rem_minmax(0,1fr)] gap-3 py-1.5">
                <dt className="text-fg-muted">执行方式</dt>
                <dd className="min-w-0 text-fg">{payloadLabel}</dd>
              </div>
              {job.payload.mode === 'file' && (
                <>
                  <div className="grid grid-cols-[6rem_minmax(0,1fr)] gap-3 py-1.5">
                    <dt className="text-fg-muted">文件路径</dt>
                    <dd className="min-w-0 font-mono text-fg [overflow-wrap:anywhere]">
                      {job.payload.filePath}
                    </dd>
                  </div>
                  {job.payload.interpreter && (
                    <div className="grid grid-cols-[6rem_minmax(0,1fr)] gap-3 py-1.5">
                      <dt className="text-fg-muted">解释器</dt>
                      <dd className="text-fg">{CRON_RUNTIME_LABELS[job.payload.interpreter]}</dd>
                    </div>
                  )}
                  {job.payload.args && job.payload.args.length > 0 && (
                    <div className="grid grid-cols-[6rem_minmax(0,1fr)] gap-3 py-1.5">
                      <dt className="text-fg-muted">启动参数</dt>
                      <dd className="font-mono text-fg [overflow-wrap:anywhere]">
                        {JSON.stringify(job.payload.args)}
                      </dd>
                    </div>
                  )}
                </>
              )}
              <div className="grid grid-cols-[6rem_minmax(0,1fr)] gap-3 py-1.5">
                <dt className="text-fg-muted">执行账号</dt>
                <dd className="font-mono text-fg">{job.runAs}</dd>
              </div>
              <div className="grid grid-cols-[6rem_minmax(0,1fr)] gap-3 py-1.5">
                <dt className="text-fg-muted">工作目录</dt>
                <dd className="font-mono text-fg [overflow-wrap:anywhere]">{job.workingDir || '默认'}</dd>
              </div>
              <div className="grid grid-cols-[6rem_minmax(0,1fr)] gap-3 py-1.5">
                <dt className="text-fg-muted">超时 / 并发</dt>
                <dd className="tabular-nums text-fg">
                  {job.timeoutSeconds} 秒 · {CRON_OVERLAP_POLICY_LABELS[job.overlapPolicy]}
                </dd>
              </div>
              <div className="grid grid-cols-[6rem_minmax(0,1fr)] gap-3 py-1.5">
                <dt className="text-fg-muted">环境变量</dt>
                <dd className="min-w-0">
                  {job.env.length === 0 ? (
                    <span className="text-fg-subtle">无</span>
                  ) : (
                    <ul className="space-y-1">
                      {job.env.map((item) => (
                        <li key={item.key} className="font-mono [overflow-wrap:anywhere]">
                          <span className="text-fg">{item.key}</span>
                          <span className="text-fg-muted"> = </span>
                          {item.secret ? (
                            <span className="text-fg-muted">已隐藏</span>
                          ) : (
                            <span className="text-fg">{item.value ?? ''}</span>
                          )}
                        </li>
                      ))}
                    </ul>
                  )}
                </dd>
              </div>
            </dl>
            {job.payload.mode === 'inline' && job.payload.content && (
              <div className="pt-2">
                <p className="mb-1 text-xs text-fg-muted">脚本内容</p>
                <pre className="table-scrollbar max-h-40 overflow-auto rounded-lg border border-line bg-surface-raised p-2.5 font-mono text-xs leading-5 text-fg whitespace-pre-wrap break-all">
                  {job.payload.content}
                </pre>
              </div>
            )}
          </section>

          <section aria-label="执行历史" className="space-y-2.5">
            <h3 className="text-sm font-medium text-fg">执行历史</h3>
            {runsLoading && runs.length === 0 ? (
              <p className="text-xs text-fg-muted">正在加载执行历史…</p>
            ) : runs.length === 0 ? (
              <p className="text-xs text-fg-subtle">暂无执行记录。</p>
            ) : (
              <ul className="divide-y divide-line overflow-hidden rounded-xl border border-line">
                {runs.map((run) => {
                  const selected = run.id === selectedRunId
                  return (
                    <li key={run.id}>
                      <Button
                        unstyled
                        type="button"
                        aria-pressed={selected}
                        onClick={() => setSelectedRunId(run.id)}
                        className={`flex w-full flex-col gap-1 px-3 py-2.5 text-left text-xs transition-colors focus-visible:outline-2 focus-visible:outline-focus ${
                          selected ? 'bg-surface-raised' : 'hover:bg-surface-raised/60'
                        }`}
                      >
                        <div className="flex flex-wrap items-center gap-2">
                          <StatusTag
                            label={cronRunStatusLabel(run)}
                            tone={run.resultPending ? 'warning' : CRON_RUN_STATUS_TONES[run.status]}
                          />
                          <span className="text-fg-muted">{CRON_RUN_TRIGGER_LABELS[run.trigger]}</span>
                          {!run.resultPending && pendingStops.some(stop => stop.runId === run.id) && <span>已请求中止</span>}
                          {multiple && !run.resultPending && run.status === 'running' && <code className="break-all">{run.id}</code>}
                          <span className="ml-auto tabular-nums text-fg-muted">
                            {formatCronTime(run.startedAt, timezone)}
                          </span>
                        </div>
                        <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-fg-muted tabular-nums">
                          <span>耗时：{formatCronDuration(run.durationMs)}</span>
                          {run.exitCode !== null && <span>退出码：{run.exitCode}</span>}
                          {run.errorSummary && (
                            <span className="text-danger [overflow-wrap:anywhere]">{run.errorSummary}</span>
                          )}
                        </div>
                      </Button>
                    </li>
                  )
                })}
              </ul>
            )}
          </section>

          <section aria-label="输出日志" className="space-y-2.5">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h3 className="text-sm font-medium text-fg">输出日志</h3>
              {logPage && (
                <span className="text-xs tabular-nums text-fg-muted">
                  已加载 {logPage.next} / {logPage.total} 字节
                </span>
              )}
            </div>
            {logPage?.truncated && (
              <p className="text-xs text-warning">日志超过单次上限（2 MiB），已保留前部内容并停止记录后续输出。</p>
            )}
            <pre
              ref={logViewportRef}
              role="region"
              aria-label="执行输出日志"
              tabIndex={0}
              className="table-scrollbar max-h-80 min-h-28 overflow-auto rounded-xl border border-line bg-surface-raised p-3 font-mono text-xs leading-5 text-fg whitespace-pre-wrap break-all"
            >
              {!selectedRunId
                ? '选择一条执行记录以查看输出日志。'
                : logsLoading && !logPage
                  ? '正在加载日志…'
                  : logPage && logPage.lines.length > 0
                    ? logPage.lines.join('')
                    : '暂无输出日志。'}
            </pre>
            {logPage && logPage.next < logPage.total && (
              <div className="flex justify-center">
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  isLoading={loadingMore}
                  loadingText="加载中…"
                  onClick={() => void handleLoadMore()}
                >
                  加载更多
                </Button>
              </div>
            )}
          </section>
        </div>
      </ScrollArea>

      <footer className="flex shrink-0 flex-wrap justify-end gap-2 border-t border-line px-4 py-3 sm:px-5">
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={busy}
          leftIcon={<Pencil aria-hidden size={13} />}
          onClick={() => onEdit(job)}
        >
          编辑
        </Button>
        <Button
          type="button"
          variant="destructive"
          size="sm"
          disabled={busy || pending}
          leftIcon={<Trash2 aria-hidden size={13} />}
          onClick={() => onDelete(job)}
        >
          删除
        </Button>
      </footer>
    </>
  )
}

export function CronDetailSheet({ job, timezone, onClose, onEdit, onDelete }: CronDetailSheetProps) {
  const lastRef = useRef<ScheduledJob | null>(job)
  if (job) lastRef.current = job
  const current = job ?? lastRef.current
  if (!current) return null

  return (
    <Sheet open={Boolean(job)} onOpenChange={(open) => { if (!open) onClose() }}>
      <SheetContent onDismiss={onClose}>
        <CronDetailContent
          key={current.id}
          job={current}
          open={Boolean(job)}
          timezone={timezone}
          onClose={onClose}
          onEdit={onEdit}
          onDelete={onDelete}
        />
      </SheetContent>
    </Sheet>
  )
}
