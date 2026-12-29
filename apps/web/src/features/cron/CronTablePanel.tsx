import { type ReactNode, useMemo, useState } from 'react'
import {
  activeCronRuns,
  cronRunStatusLabel,
  hasPendingCronResult,
  CRON_RUNTIME_LABELS,
  type CronRunStatus,
  type ScheduledJob,
} from '@elysian/contracts'
import { Button } from '../../components/Button'
import { DataTable, type Id } from '../../components/DataTable'
import { IconButton } from '../../components/IconButton'
import { RefreshButton } from '../../components/RefreshState'
import { StatusTag, type StatusTone } from '../../components/StatusTag'
import { TableBatchActions, type TableBatchOutcome } from '../../components/TableBatchActions'
import { TableCreateButton } from '../../components/TableCreateButton'
import { ToggleSwitch } from '../../components/ToggleSwitch'
import { Badge } from '../../components/easyui/Badge'
import { PillNavigation, type PillNavigationItem } from '../../components/easyui/PillNavigation'
import { cronTimezoneLabel, formatCronTime } from '../../utils/cronTime'
import { Pencil, Play, ScrollText, Square, Trash2 } from '../../components/icons'
import type { CronBatchReceipt, CronJobFilter } from '../../stores/cronStore'
import './cron-toolbar.css'

export const CRON_RUN_STATUS_TONES: Record<CronRunStatus, StatusTone> = {
  running: 'info',
  succeeded: 'success',
  failed: 'danger',
  timed_out: 'danger',
  cancelled: 'neutral',
  skipped: 'warning',
  interrupted: 'warning',
}

export function formatCronDuration(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms)) return '—'
  if (ms < 1000) return `${Math.round(ms)} ms`
  const tenths = Math.round(ms / 100)
  if (tenths < 600) return `${(tenths / 10).toFixed(1)} 秒`
  const totalSeconds = Math.round(ms / 1000)
  const minutes = Math.floor(totalSeconds / 60)
  const seconds = totalSeconds % 60
  return seconds > 0 ? `${minutes} 分 ${seconds} 秒` : `${minutes} 分`
}

function payloadSummary(job: ScheduledJob): string {
  if (job.payload.mode === 'inline') {
    const runtime = job.payload.runtime ? CRON_RUNTIME_LABELS[job.payload.runtime] : '内联脚本'
    return `${runtime} · 内联`
  }
  return '宿主机文件'
}

function toBatchOutcome(receipt: CronBatchReceipt): TableBatchOutcome {
  const first = receipt.items[0]
  if (!first || first.status === 'succeeded') return { status: 'succeeded' }
  return { status: 'failed', error: first.error ?? '操作失败' }
}

const FILTER_ITEMS: PillNavigationItem[] = [
  { id: 'all', label: '全部' },
  { id: 'enabled', label: '已启用' },
  { id: 'disabled', label: '已停用' },
]

export interface CronTablePanelProps {
  afterToolbar: ReactNode
  jobs: readonly ScheduledJob[]
  timezone: string
  filter: CronJobFilter
  onFilterChange: (filter: CronJobFilter) => void
  refreshing: boolean
  togglingIds: readonly string[]
  runningActionIds: readonly string[]
  cancellingIds?: readonly string[]
  unknownRequests?: Readonly<Record<string, string>>
  onRefresh: () => void
  onCreate: () => void
  onEdit: (job: ScheduledJob) => void
  onViewDetail: (job: ScheduledJob) => void
  onToggleEnabled: (job: ScheduledJob, enabled: boolean) => void
  onRunNow: (job: ScheduledJob) => void
  onCancelRun: (job: ScheduledJob, runId: string) => void
  onDelete: (job: ScheduledJob) => void
  onBatchSetEnabled: (jobIds: readonly string[], enabled: boolean) => Promise<CronBatchReceipt>
  onBatchDelete: (jobIds: readonly string[]) => Promise<CronBatchReceipt>
}

export function CronTablePanel({
  afterToolbar,
  jobs,
  timezone,
  filter,
  onFilterChange,
  refreshing,
  togglingIds,
  runningActionIds,
  cancellingIds = [],
  unknownRequests = {},
  onRefresh,
  onCreate,
  onEdit,
  onViewDetail,
  onToggleEnabled,
  onRunNow,
  onCancelRun,
  onDelete,
  onBatchSetEnabled,
  onBatchDelete,
}: CronTablePanelProps) {
  const [query, setQuery] = useState('')
  const [selected, setSelected] = useState<Id[]>([])

  const filteredByStatus = useMemo(() => {
    if (filter === 'enabled') return jobs.filter((job) => job.enabled)
    if (filter === 'disabled') return jobs.filter((job) => !job.enabled)
    return jobs
  }, [jobs, filter])

  const toolbarNavigation = (
    <PillNavigation
      ariaLabel="任务状态筛选"
      items={FILTER_ITEMS}
      value={filter}
      onChange={(id) => onFilterChange(id as CronJobFilter)}
    />
  )

  const toolbar = (
    <div role="group" aria-label="任务操作" className="flex shrink-0 items-center gap-2">
      <TableCreateButton label="新建任务" onPress={onCreate} />
      <RefreshButton
        className="dt-toolbar-control-icon"
        onPress={onRefresh}
        busy={refreshing}
        label={refreshing ? '正在刷新定时任务' : '刷新定时任务'}
      />
    </div>
  )

  const emptyState = query.trim() ? (
    <>
      <p className="text-sm font-medium text-fg">没有匹配的定时任务</p>
      <Button type="button" size="sm" variant="outline" onClick={() => setQuery('')}>清除搜索</Button>
    </>
  ) : filter !== 'all' ? (
    <>
      <p className="text-sm font-medium text-fg">
        暂无{filter === 'enabled' ? '已启用' : '已停用'}任务
      </p>
      <Button type="button" size="sm" variant="outline" onClick={() => onFilterChange('all')}>查看全部</Button>
    </>
  ) : (
    <>
      <p className="text-sm font-medium text-fg">暂无定时任务</p>
      <p className="text-xs text-fg-muted">可按 5 段 Cron 规则周期执行命令、脚本或宿主机文件。</p>
      <Button type="button" size="sm" variant="primary" onClick={onCreate}>新建任务</Button>
    </>
  )

  return (
    <DataTable
      className="cron-data-table"
      toolbarWrapper={(controls) => (
        <>
          {controls}
          <div className="mb-4 space-y-4 empty:hidden">{afterToolbar}</div>
        </>
      )}
      rows={filteredByStatus}
      ariaLabel="定时任务表"
      query={query}
      onQueryChange={setQuery}
      searchable
      searchPlaceholder="搜索名称、备注、Cron、脚本或账号"
      searchText={(job) =>
        [
          job.name,
          job.description,
          job.schedule,
          job.payload.runtime ?? '',
          job.payload.content ?? '',
          job.payload.filePath ?? '',
          job.runAs,
          ...job.env.map((item) => item.key),
        ].join(' ')
      }
      toolbarNavigation={toolbarNavigation}
      toolbar={toolbar}
      selectionKey={filter}
      selected={selected}
      onSelectionChange={setSelected}
      getRowId={(job) => job.id}
      getRowLabel={(job) => job.name}
      minWidth={820}
      pageSize={20}
      busy={refreshing}
      emptyState={emptyState}
      columns={[
        {
          key: 'name',
          header: '任务名称',
          primary: true,
          accessor: (job) => job.name,
          width: 'minmax(180px, 1.8fr)',
          cell: (job) => (
            <div className="flex min-w-0 flex-col items-start gap-0.5">
              <Button
                unstyled
                type="button"
                onClick={() => onViewDetail(job)}
                className="max-w-full truncate text-left font-medium text-fg outline-none hover:underline focus-visible:rounded-sm focus-visible:ring-2 focus-visible:ring-focus/70"
              >
                {job.name}
              </Button>
              <span className="flex max-w-full items-center gap-1.5 text-xs font-normal text-fg-muted">
                <Badge animateChanges={false} title={job.payload.filePath}>{payloadSummary(job)}</Badge>
                <span className="min-w-0 truncate font-mono" title={job.runAs}>{job.runAs}</span>
              </span>
              {job.description && (
                <span className="max-w-full truncate text-xs font-normal text-fg-muted" title={job.description}>
                  {job.description}
                </span>
              )}
            </div>
          ),
        },
        {
          key: 'schedule',
          header: '定时规则 / 下次执行',
          accessor: (job) => (job.enabled ? job.nextRunAt ?? job.schedule : `~${job.schedule}`),
          width: 'minmax(180px, 1.4fr)',
          cell: (job) => (
            <div className="flex min-w-0 flex-col gap-0.5">
              <code className="font-mono text-xs text-fg">{job.schedule}</code>
              <span
                className="max-w-full whitespace-normal text-xs tabular-nums text-fg-muted"
                title={timezone ? `时区：${cronTimezoneLabel(timezone)}` : undefined}
              >
                {job.enabled
                  ? job.nextRunAt
                    ? `下次：${formatCronTime(job.nextRunAt, timezone)}`
                    : '下次：待计算'
                  : '已停用'}
              </span>
            </div>
          ),
        },
        {
          key: 'lastRun',
          header: '最近执行',
          accessor: (job) => job.lastRun?.startedAt ?? '',
          width: 'minmax(150px, 1.2fr)',
          cell: (job) => {
            const activeCount = activeCronRuns(job).length
            if (!job.lastRun) return <span className="text-xs text-fg-subtle">尚未执行</span>
            return (
              <div className="flex min-w-0 flex-col items-start gap-1">
                <StatusTag
                  label={cronRunStatusLabel(job.lastRun)}
                  tone={job.lastRun.resultPending ? 'warning' : CRON_RUN_STATUS_TONES[job.lastRun.status]}
                />
                {hasPendingCronResult(job) && !job.lastRun.resultPending && (
                  <StatusTag label="结果待保存" tone="warning" />
                )}
                {activeCount > 0 && (job.lastRun.resultPending || job.lastRun.status !== 'running' || activeCount > 1) && (
                  <span className="text-xs text-fg-muted">运行中 {activeCount} 次</span>
                )}
                <span className="max-w-full whitespace-normal text-xs tabular-nums text-fg-muted">
                  {formatCronTime(job.lastRun.startedAt, timezone)}
                </span>
                {job.lastRun.durationMs != null && (
                  <span className="text-xs tabular-nums text-fg-muted">耗时：{formatCronDuration(job.lastRun.durationMs)}</span>
                )}
              </div>
            )
          },
        },
        {
          key: 'enabled',
          header: '启用状态',
          accessor: (job) => job.enabled,
          width: 'minmax(104px, 0.8fr)',
          cell: (job) => {
            const toggling = togglingIds.includes(job.id)
            return (
              <div className="flex items-center gap-2">
                <ToggleSwitch
                  compact
                  label={`启用任务 ${job.name}`}
                  checked={job.enabled}
                  busy={toggling}
                  onCheckedChange={(checked) => onToggleEnabled(job, checked)}
                />
                <span className="whitespace-nowrap text-xs text-fg-muted">
                  {job.enabled ? '已启用' : '已停用'}
                </span>
              </div>
            )
          },
        },
        {
          key: 'actions',
          header: '操作',
          sortable: false,
          width: 'minmax(148px, 0.9fr)',
          cell: (job) => {
            const actionBusy = runningActionIds.includes(job.id)
            const active = activeCronRuns(job)
            const runningRun = active[0]
            const multiple = active.length > 1
            const stopping = !multiple && runningRun && cancellingIds.includes(runningRun.id)
            return (
              <div className="flex items-center gap-1">
                {runningRun ? (
                  <IconButton
                    label={`${multiple ? '选择要停止的执行' : stopping ? '已请求中止' : '停止运行'} ${job.name}`}
                    variant="ghost"
                    tone="danger-hover"
                    disabled={actionBusy || Boolean(stopping)}
                    busy={actionBusy}
                    onPress={() => multiple ? onViewDetail(job) : onCancelRun(job, runningRun.id)}
                  >
                    <Square aria-hidden size={14} />
                  </IconButton>
                ) : (
                  <IconButton
                    label={`立即执行 ${job.name}`}
                    variant="ghost"
                    disabled={actionBusy || hasPendingCronResult(job) || Boolean(unknownRequests[job.id])}
                    busy={actionBusy}
                    onPress={() => onRunNow(job)}
                  >
                    <Play aria-hidden size={14} />
                  </IconButton>
                )}
                <IconButton
                  label={`查看详情与日志 ${job.name}`}
                  variant="ghost"
                  onPress={() => onViewDetail(job)}
                >
                  <ScrollText aria-hidden size={14} />
                </IconButton>
                <IconButton
                  label={`编辑 ${job.name}`}
                  variant="ghost"
                  disabled={actionBusy}
                  onPress={() => onEdit(job)}
                >
                  <Pencil aria-hidden size={14} />
                </IconButton>
                <IconButton
                  label={`删除 ${job.name}`}
                  variant="ghost"
                  tone="danger-hover"
                  disabled={actionBusy || hasPendingCronResult(job)}
                  onPress={() => onDelete(job)}
                >
                  <Trash2 aria-hidden size={14} />
                </IconButton>
              </div>
            )
          },
        },
      ]}
      bulkActions={(ids) => (
        <TableBatchActions
          selectedRows={filteredByStatus.filter((job) => ids.includes(job.id))}
          getRowId={(job) => job.id}
          getRowLabel={(job) => job.name}
          disabled={refreshing}
          onSucceeded={(doneIds) => setSelected((current) => current.filter((id) => !doneIds.includes(id)))}
          actions={[
            {
              key: 'enable',
              label: '批量启用',
              description: '依次启用所选定时任务；遇到首个失败项时将停止后续执行。',
              execute: async (rows) => toBatchOutcome(await onBatchSetEnabled([rows[0]!.id], true)),
            },
            {
              key: 'disable',
              label: '批量停用',
              description: '依次停用所选定时任务，不会中止已启动的运行实例；遇到首个失败项时将停止后续执行。',
              execute: async (rows) => toBatchOutcome(await onBatchSetEnabled([rows[0]!.id], false)),
            },
            {
              key: 'delete',
              label: '批量删除',
              eligible: job => hasPendingCronResult(job) ? '执行结果待保存，暂时不能删除' : undefined,
              showSkippedResult: true,
              danger: true,
              description: '依次删除所选定时任务及其历史记录；若某项正在运行或失败，将立即停止后续项并保留待处理任务。',
              execute: async (rows) => toBatchOutcome(await onBatchDelete([rows[0]!.id])),
            },
          ]}
        />
      )}
    />
  )
}
