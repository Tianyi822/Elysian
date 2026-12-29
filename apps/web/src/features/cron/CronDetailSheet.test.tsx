import * as Tooltip from '@radix-ui/react-tooltip'
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import type { ScheduledJob, ScheduledRun } from '@elysian/contracts'
import { GatewayProvider } from '../../adapters/GatewayProvider'
import { createMockGateway } from '../../adapters/mock/gateway'
import type { ElysianGateway } from '../../contracts/adapters'
import { useCronStore } from '../../stores/cronStore'
import { useMessageStore } from '../../stores/messageStore'
import { clearPrivateDisplays } from '../../stores/sessionCleanup'
import { CronDetailSheet } from './CronDetailSheet'

function makeJob(overrides: Partial<ScheduledJob> = {}): ScheduledJob {
  return {
    id: 'job-detail-1',
    name: '日志巡检任务',
    description: '每天检查应用日志与磁盘告警',
    enabled: true,
    schedule: '0 3 * * *',
    payload: { mode: 'inline', runtime: 'bash', content: 'echo "check ok"' },
    runAs: 'root',
    workingDir: '/opt/elysian',
    timeoutSeconds: 300,
    overlapPolicy: 'skip',
    env: [
      { key: 'LOG_LEVEL', value: 'info', secret: false, hasValue: true },
      { key: 'API_KEY', value: null, secret: true, hasValue: true },
    ],
    nextRunAt: '2026-12-29T03:00:00+08:00',
    lastRun: {
      id: 'run-1',
      trigger: 'manual',
      status: 'running',
      startedAt: '2026-12-28T05:00:00.000Z',
      finishedAt: null,
      durationMs: null,
      exitCode: null,
      errorSummary: null,
    },
    createdAt: '2026-12-27T00:00:00.000Z',
    updatedAt: '2026-12-28T05:00:00.000Z',
    ...overrides,
  }
}

function makeRun(overrides: Partial<ScheduledRun> = {}): ScheduledRun {
  return {
    id: 'run-1',
    jobId: 'job-detail-1',
    trigger: 'manual',
    status: 'running',
    startedAt: '2026-12-28T05:00:00.000Z',
    finishedAt: null,
    durationMs: null,
    exitCode: null,
    errorSummary: null,
    logBytes: 24,
    logTruncated: false,
    ...overrides,
  }
}

function renderSheet(job: ScheduledJob | null, overrides: Partial<ElysianGateway['cron']> = {}) {
  const base = createMockGateway({ eventStream: 'memory', eventIntervalMs: 60_000 })
  Object.assign(base.cron, overrides)
  const gateway: ElysianGateway = base
  const onClose = vi.fn()
  const onEdit = vi.fn()
  const onDelete = vi.fn()
  const sheet = (item: ScheduledJob | null) => (
    <Tooltip.Provider delayDuration={0}>
      <GatewayProvider gateway={gateway}>
        <CronDetailSheet job={item} timezone="America/New_York" onClose={onClose} onEdit={onEdit} onDelete={onDelete} />
      </GatewayProvider>
    </Tooltip.Provider>
  )
  const view = render(sheet(job))
  return { ...view, gateway, onClose, onEdit, onDelete, update: (item: ScheduledJob) => view.rerender(sheet(item)) }
}

function setVisibility(state: DocumentVisibilityState) {
  Object.defineProperty(document, 'visibilityState', { configurable: true, value: state })
  Object.defineProperty(document, 'hidden', { configurable: true, value: state === 'hidden' })
  document.dispatchEvent(new Event('visibilitychange'))
}

beforeEach(() => {
  clearPrivateDisplays()
  useMessageStore.setState(useMessageStore.getInitialState())
  Object.defineProperty(document, 'visibilityState', { configurable: true, value: 'visible' })
  Object.defineProperty(document, 'hidden', { configurable: true, value: false })
})

describe('定时任务详情抽屉', () => {
  it('跨页半行直接拼接，保留原始换行、空行及无换行的末行', async () => {
    const run = makeRun({ status: 'succeeded', logBytes: 10 })
    const readRunLogs = vi.fn<ElysianGateway['cron']['readRunLogs']>()
      .mockResolvedValueOnce({ lines: ['a\r\n', '\n', 'b'], next: 5, total: 10, truncated: false, status: 'succeeded' })
      .mockResolvedValueOnce({ lines: ['c\n', 'end'], next: 10, total: 10, truncated: false, status: 'succeeded' })
    renderSheet(makeJob({ lastRun: run }), { listRuns: async () => [run], readRunLogs })
    fireEvent.click(await screen.findByRole('button', { name: '加载更多' }))
    const log = screen.getByLabelText('执行输出日志')
    await waitFor(() => expect(log.textContent).toContain('end'))
    expect(log.textContent).toBe('a\r\n\nbc\nend')
  })

  it('自动执行刷新历史及下次时间，保留选中的旧记录和日志，回读失败也不跳转', async () => {
    const older = makeRun({ id: 'older', status: 'failed' })
    const recent = makeRun({ id: 'recent', status: 'succeeded' })
    const scheduled = makeRun({ id: 'auto', status: 'skipped', trigger: 'scheduled' })
    const listRuns = vi.fn<ElysianGateway['cron']['listRuns']>()
      .mockResolvedValueOnce([recent, older]).mockResolvedValueOnce([scheduled, recent, older])
      .mockRejectedValueOnce(new Error('历史暂不可用'))
    const readRunLogs = vi.fn<ElysianGateway['cron']['readRunLogs']>(async (_, id) => ({
      lines: [`选中日志 ${id}`], next: 17, total: 17, truncated: false, status: 'succeeded',
    }))
    const { update } = renderSheet(makeJob({ lastRun: recent }), { listRuns, readRunLogs })
    fireEvent.click(await screen.findByRole('button', { name: /失败/ }))
    expect(await screen.findByText('选中日志 older')).toBeVisible()
    update(makeJob({ lastRun: scheduled, nextRunAt: '2026-12-30T03:00:00Z' }))
    expect(await screen.findByRole('button', { name: /已跳过/ })).toBeVisible()
    expect(screen.getByText(/2026-12-29 22:00/)).toBeVisible()
    await act(async () => update(makeJob({ lastRun: { ...scheduled, id: 'auto2' } })))
    expect(screen.getByRole('button', { name: /失败/ })).toHaveAttribute('aria-pressed', 'true')
    expect(screen.getByLabelText('执行输出日志')).toHaveTextContent('选中日志 older')
    expect(readRunLogs).toHaveBeenCalledTimes(2)
  })

  it('使用 EasyUI Sheet 展示配置摘要、立即执行/停止运行、执行历史与等宽日志（不回显密文）', async () => {
    const user = userEvent.setup()
    const runningRun = makeRun({ id: 'run-1', status: 'running' })
    const cancelRun = vi.fn<ElysianGateway['cron']['cancelRun']>(async () =>
      makeRun({ id: 'run-1', status: 'cancelled', finishedAt: '2026-12-28T05:01:00.000Z', durationMs: 60_000 }),
    )
    const listRuns = vi.fn(async () => [runningRun])
    const readRunLogs = vi.fn(async () => ({
      lines: ['[05:00:00] start job', '[05:00:01] scanning...'],
      next: 42,
      total: 42,
      truncated: false,
      status: 'running' as const,
    }))

    renderSheet(makeJob(), { listRuns, readRunLogs, cancelRun })
    const dialog = await screen.findByRole('dialog', { name: /日志巡检任务/ })
    expect(dialog).toHaveAttribute('data-easyui', 'sheet')
    expect(within(dialog).getByText('0 3 * * *')).toBeInTheDocument()
    expect(within(dialog).getByText(/America\/New_York/)).toBeInTheDocument()
    expect(within(dialog).getByText(/2026-12-28 00:00/)).toBeInTheDocument()
    expect(within(dialog).getByText(/API_KEY/)).toBeInTheDocument()
    expect(within(dialog).getByText('已隐藏')).toBeInTheDocument()
    expect(within(dialog).getByText(/\[05:00:00\] start job/)).toBeInTheDocument()

    const stopBtn = within(dialog).getByRole('button', { name: '停止运行' })
    await user.click(stopBtn)
    await waitFor(() => expect(cancelRun).toHaveBeenCalledWith('job-detail-1', 'run-1'))
  })

  it('日志分页「加载更多」按 next 偏移追加输出', async () => {
    const user = userEvent.setup()
    const finishedRun = makeRun({
      id: 'run-paged',
      status: 'succeeded',
      finishedAt: '2026-12-28T05:01:00.000Z',
      exitCode: 0,
      logBytes: 40,
    })
    const readRunLogs = vi.fn<ElysianGateway['cron']['readRunLogs']>()
      .mockResolvedValueOnce({ lines: ['first chunk line'], next: 17, total: 40, truncated: false, status: 'succeeded' })
      .mockResolvedValueOnce({ lines: ['second chunk line'], next: 40, total: 40, truncated: false, status: 'succeeded' })

    renderSheet(makeJob({ lastRun: { ...finishedRun } }), {
      listRuns: vi.fn(async () => [finishedRun]),
      readRunLogs,
    })

    const dialog = await screen.findByRole('dialog', { name: /日志巡检任务/ })
    expect(await within(dialog).findByText('first chunk line')).toBeInTheDocument()
    const loadMore = within(dialog).getByRole('button', { name: '加载更多' })
    await user.click(loadMore)

    await waitFor(() => expect(readRunLogs).toHaveBeenNthCalledWith(2, 'job-detail-1', 'run-paged', 17))
    const logRegion = within(dialog).getByLabelText('执行输出日志')
    await waitFor(() => expect(logRegion).toHaveTextContent('second chunk line'))
    expect(logRegion).toHaveTextContent('first chunk line')
    expect(within(dialog).queryByRole('button', { name: '加载更多' })).not.toBeInTheDocument()
  })

  it('运行中日志随可见轮询按原偏移续读且不重置滚动位置', async () => {
    vi.useFakeTimers()
    try {
      const runningRun = makeRun({ id: 'run-live', status: 'running' })
      const finishedRun = makeRun({
        id: 'run-live',
        status: 'succeeded',
        finishedAt: '2026-12-28T05:00:04.000Z',
        exitCode: 0,
      })
      const listRuns = vi.fn<ElysianGateway['cron']['listRuns']>()
        .mockResolvedValueOnce([runningRun])
        .mockResolvedValueOnce([runningRun])
        .mockResolvedValueOnce([finishedRun])
      const readRunLogs = vi.fn<ElysianGateway['cron']['readRunLogs']>()
        .mockResolvedValueOnce({ lines: ['line-1\n'], next: 7, total: 7, truncated: false, status: 'running' })
        .mockResolvedValueOnce({ lines: ['line-2\n'], next: 14, total: 14, truncated: false, status: 'running' })
        .mockResolvedValueOnce({ lines: ['line-3\n'], next: 21, total: 21, truncated: false, status: 'succeeded' })

      renderSheet(makeJob({ lastRun: { ...runningRun } }), { listRuns, readRunLogs })
      await act(async () => { await Promise.resolve(); await Promise.resolve(); await Promise.resolve() })

      const logRegion = screen.getByLabelText('执行输出日志')
      expect(logRegion).toHaveTextContent('line-1')
      logRegion.scrollTop = 128

      await act(async () => { await vi.advanceTimersByTimeAsync(2000) })
      expect(readRunLogs).toHaveBeenNthCalledWith(2, 'job-detail-1', 'run-live', 7)
      expect(logRegion).toHaveTextContent('line-1')
      expect(logRegion).toHaveTextContent('line-2')
      expect(logRegion.scrollTop).toBe(128)

      // 隐藏页面暂停轮询
      act(() => { setVisibility('hidden') })
      await act(async () => { await vi.advanceTimersByTimeAsync(6000) })
      expect(readRunLogs).toHaveBeenCalledTimes(2)

      // 恢复可见后补读
      act(() => { setVisibility('visible') })
      await act(async () => { await vi.advanceTimersByTimeAsync(0) })
      expect(readRunLogs).toHaveBeenNthCalledWith(3, 'job-detail-1', 'run-live', 14)
      expect(logRegion).toHaveTextContent('line-3')
      expect(logRegion.textContent).toBe('line-1\nline-2\nline-3\n')
      expect(logRegion.scrollTop).toBe(128)
    } finally {
      vi.useRealTimers()
    }
  })

  it('运行在 runs 中已达终态时不再回退到过期 job.lastRun，停止轮询并移除停止运行按钮', async () => {
    vi.useFakeTimers()
    try {
      const staleSummary = makeRun({ id: 'run-stale', status: 'running' })
      const finishedRun = makeRun({
        id: 'run-stale',
        status: 'succeeded',
        finishedAt: '2026-12-28T05:00:05.000Z',
        durationMs: 5000,
        exitCode: 0,
      })
      const listRuns = vi.fn(async () => [finishedRun])
      const readRunLogs = vi.fn(async () => ({
        lines: ['completed'],
        next: 10,
        total: 10,
        truncated: false,
        status: 'succeeded' as const,
      }))

      renderSheet(makeJob({ lastRun: { ...staleSummary } }), { listRuns, readRunLogs })
      await act(async () => { await Promise.resolve(); await Promise.resolve(); await Promise.resolve() })

      expect(screen.queryByRole('button', { name: '停止运行' })).not.toBeInTheDocument()
      expect(listRuns).toHaveBeenCalledTimes(1)
      expect(readRunLogs).toHaveBeenCalledTimes(1)

      await act(async () => { await vi.advanceTimersByTimeAsync(6000) })
      expect(listRuns).toHaveBeenCalledTimes(1)
      expect(readRunLogs).toHaveBeenCalledTimes(1)
    } finally {
      vi.useRealTimers()
    }
  })

  it('存在其他运行中实例时，切换查看历史已完成记录不会每 2 秒续读其日志', async () => {
    vi.useFakeTimers()
    try {
      const runningRun = makeRun({ id: 'run-active', status: 'running', startedAt: '2026-12-28T05:05:00.000Z' })
      const doneRun = makeRun({
        id: 'run-done',
        status: 'succeeded',
        startedAt: '2026-12-28T04:00:00.000Z',
        finishedAt: '2026-12-28T04:00:10.000Z',
        durationMs: 10_000,
        exitCode: 0,
      })
      const listRuns = vi.fn(async () => [runningRun, doneRun])
      const readRunLogs = vi.fn<ElysianGateway['cron']['readRunLogs']>(async (_jobId, runId) => ({
        lines: [`log for ${runId}`],
        next: 16,
        total: 16,
        truncated: false,
        status: runId === 'run-active' ? 'running' : 'succeeded',
      }))

      renderSheet(makeJob({ lastRun: { ...runningRun } }), { listRuns, readRunLogs })
      await act(async () => { await Promise.resolve(); await Promise.resolve(); await Promise.resolve() })

      expect(readRunLogs).toHaveBeenCalledTimes(1)
      expect(readRunLogs).toHaveBeenLastCalledWith('job-detail-1', 'run-active', 0)

      // 切换查看已完成的 run-done，首次只读取一次 offset=0
      fireEvent.click(screen.getByRole('button', { name: /成功/ }))
      await act(async () => { await Promise.resolve(); await Promise.resolve(); await Promise.resolve() })

      expect(readRunLogs).toHaveBeenCalledTimes(2)
      expect(readRunLogs).toHaveBeenLastCalledWith('job-detail-1', 'run-done', 0)

      // 推进 6 秒：runs 仍继续刷新以跟踪 run-active，但 run-done 的日志不再被轮询
      await act(async () => { await vi.advanceTimersByTimeAsync(6000) })
      expect(listRuns.mock.calls.length).toBeGreaterThan(1)
      expect(readRunLogs).toHaveBeenCalledTimes(2)
    } finally {
      vi.useRealTimers()
    }
  })

  it('截断日志准确提示保留前部内容并停止记录后续输出', async () => {
    const finishedRun = makeRun({
      id: 'run-trunc',
      status: 'succeeded',
      finishedAt: '2026-12-28T05:01:00.000Z',
      exitCode: 0,
      logTruncated: true,
    })
    renderSheet(makeJob({ lastRun: { ...finishedRun } }), {
      listRuns: vi.fn(async () => [finishedRun]),
      readRunLogs: vi.fn(async () => ({
        lines: ['head line'],
        next: 10,
        total: 10,
        truncated: true,
        status: 'succeeded' as const,
      })),
    })

    const dialog = await screen.findByRole('dialog', { name: /日志巡检任务/ })
    expect(within(dialog).getByText('日志超过单次上限（2 MiB），已保留前部内容并停止记录后续输出。')).toBeInTheDocument()
    expect(within(dialog).queryByText(/仅保留尾部内容/)).not.toBeInTheDocument()
  })
})

it('两次执行并发时只中止用户选中且仍在运行的那次', async () => {
  const a = makeRun({ id: 'older', trigger: 'manual', status: 'running' })
  const b = makeRun({ id: 'newer', trigger: 'scheduled', status: 'running' })
  const cancelRun = vi.fn(async () => a)
  const listRuns = vi.fn(async () => [b,a])
  renderSheet(makeJob({ lastRun: b, activeRuns: [b,a], overlapPolicy: 'allow' }), {
    listRuns, cancelRun,
    readRunLogs: async (_,id) => ({ lines: [id], status: 'running', next: 5, total: 5, truncated: false }),
  })
  fireEvent.click(await screen.findByRole('button', { name: /手动/ }))
  expect(await screen.findByText('older')).toBeVisible()
  fireEvent.click(screen.getByRole('button', { name: '停止运行' }))
  await waitFor(() => expect(cancelRun).toHaveBeenCalledWith('job-detail-1','older'))
  expect(listRuns).toHaveBeenCalledWith('job-detail-1', 50)
})

it('待保存时禁止新增、删除和中止该次，仍能选择同任务的其他运行', async () => {
  const pending = makeRun({ resultPending: true, trigger: 'agent', startedAt: '2026-12-28T05:01:00Z' })
  const live = makeRun({ id: 'live' })
  const job = makeJob({ lastRun: pending, activeRuns: [pending, live], overlapPolicy: 'allow' })
  const cancelRun = vi.fn(async () => live)
  renderSheet(job, {
    listRuns: async () => [live], cancelRun,
    readRunLogs: async (_, id) => ({ lines: [id], next: 0, total: 0, truncated: false, status: 'running', resultPending: id === pending.id }),
  })
  const first = await screen.findByRole('button', { name: /结果待保存/ })
  const second = screen.getByRole('button', { name: /手动/ })
  expect(first.compareDocumentPosition(second) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
  expect(screen.getByRole('button', { name: '立即执行' })).toBeDisabled()
  expect(screen.getByRole('button', { name: '删除' })).toBeDisabled()
  fireEvent.click(first)
  expect(screen.queryByRole('button', { name: '停止运行' })).toBeNull()
  fireEvent.click(second)
  fireEvent.click(await screen.findByRole('button', { name: '停止运行' }))
  await waitFor(() => expect(cancelRun).toHaveBeenCalledWith(job.id, live.id))
})

it('轮询被新历史读取取代时不告警，下一轮真实失败才显示重试提示', async () => {
  vi.useFakeTimers()
  try {
    const run = makeRun()
    let reject!: (error: Error) => void
    const listRuns = vi.fn<ElysianGateway['cron']['listRuns']>()
      .mockResolvedValueOnce([run])
      .mockImplementationOnce(() => new Promise((_, fail) => { reject = fail }))
      .mockResolvedValueOnce([run])
      .mockRejectedValueOnce(new Error('网络错误'))
    const { gateway } = renderSheet(makeJob(), { listRuns, readRunLogs: async () => ({
      lines: ['日志'], next: 6, total: 6, truncated: false, status: 'running',
    }) })
    await act(async () => { await vi.advanceTimersByTimeAsync(2000) })
    await act(async () => {
      await useCronStore.getState().loadRuns(gateway, run.jobId, 50)
      reject(new Error('已失效'))
    })
    expect(screen.queryByRole('alert')).toBeNull()
    await act(async () => { await vi.advanceTimersByTimeAsync(2000) })
    expect(screen.getByRole('alert')).toHaveTextContent('执行状态同步失败')
  } finally { vi.useRealTimers() }
})
