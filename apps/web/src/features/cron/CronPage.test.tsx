import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import type { ScheduledJob, ScheduledJobListReport } from '@elysian/contracts'
import { createMockGateway } from '../../adapters/mock/gateway'
import type { ElysianGateway } from '../../contracts/adapters'
import { useCronStore } from '../../stores/cronStore'
import { useMessageStore } from '../../stores/messageStore'
import { clearPrivateDisplays } from '../../stores/sessionCleanup'
import { renderApp } from '../../test/renderApp'

function makeJob(overrides: Partial<ScheduledJob> & Pick<ScheduledJob, 'id' | 'name'>): ScheduledJob {
  return {
    description: '测试任务说明',
    enabled: true,
    schedule: '0 3 * * *',
    payload: { mode: 'inline', runtime: 'bash', content: 'echo ok' },
    runAs: 'root',
    workingDir: '/tmp',
    timeoutSeconds: 300,
    overlapPolicy: 'skip',
    env: [],
    nextRunAt: '2026-12-29T03:00:00+08:00',
    lastRun: null,
    createdAt: '2026-12-28T00:00:00.000Z',
    updatedAt: '2026-12-28T00:00:00.000Z',
    ...overrides,
  }
}

function gatewayWithCron(overrides: Partial<ElysianGateway['cron']> = {}): ElysianGateway {
  const base = createMockGateway({ eventStream: 'memory', eventIntervalMs: 60_000 })
  Object.assign(base.cron, overrides)
  return base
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

describe('定时任务页面', () => {
  it.each(['running', 'succeeded', '编辑后'] as const)('列表先读到新任务，创建回执保留 %s 快照和选择', async (status) => {
    const created = makeJob({ id: 'new', name: '新任务' })
    const latest = status === '编辑后'
      ? { ...created, name: '已改期', schedule: '0 4 * * *', updatedAt: '2026-12-28T06:00:00Z', nextRunAt: '2026-12-29T04:00:00+08:00' }
      : { ...created, lastRun: {
        id: 'recent', trigger: 'scheduled' as const, status, startedAt: '2026-12-28T06:00:00Z',
        finishedAt: null, durationMs: null, exitCode: null, errorSummary: null,
      } }
    let confirm!: (job: ScheduledJob) => void
    const pending = new Promise<ScheduledJob>((resolve) => { confirm = resolve })
    const listJobs = vi.fn().mockResolvedValueOnce({ jobs: [], timezone: 'UTC' })
      .mockResolvedValue({ jobs: [latest], timezone: 'UTC' })
    const gateway = gatewayWithCron({ listJobs, createJob: () => pending })
    renderApp('/cron', { gateway })
    await waitFor(() => expect(useCronStore.getState().status).toBe('ready'))
    const store = useCronStore.getState()
    const post = store.createJob(gateway, { ...created, env: [] })
    await act(async () => { await store.load(gateway, { silent: true }) })
    const selection = { name: '选择 ' + latest.name }
    fireEvent.click(screen.getByRole('checkbox', selection))
    await act(async () => { confirm(created); await post })
    expect(useCronStore.getState().jobs).toEqual([latest])
    expect(screen.getByRole('checkbox', selection)).toBeChecked()
    expect(useMessageStore.getState().messages.filter(item => item.message.includes('已创建'))).toHaveLength(1)
    await act(async () => { await store.load(gateway) })
    expect(useCronStore.getState().refreshing).toBe(false)
    expect(screen.getByRole('checkbox', selection)).toBeChecked()
  })

  it('侧边栏包含「定时任务」，/cron 渲染 EasyUI DataTable 与演示数据标识', async () => {
    renderApp('/cron')
    const nav = await screen.findByRole('navigation', { name: '主导航' })
    const cronLink = within(nav).getByRole('link', { name: '定时任务' })
    expect(cronLink).toHaveAttribute('href', '/cron')
    expect(cronLink).toHaveAttribute('aria-current', 'page')

    const tableRegion = await screen.findByRole('region', { name: '定时任务表' })
    expect(tableRegion).toHaveClass('easyui-data-table')
    const demo = within(tableRegion).getByText('演示数据')
    expect(demo).toHaveAttribute('role', 'status')
    const refresh = within(tableRegion).getByRole('button', { name: '刷新定时任务' })
    expect(refresh.compareDocumentPosition(demo) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
    expect(demo.compareDocumentPosition(within(tableRegion).getByText('日志与临时文件清理')) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
    expect(screen.getByRole('button', { name: '消息' })).toBeInTheDocument()
    expect(within(tableRegion).getByRole('searchbox', { name: /搜索名称/ })).toBeInTheDocument()
    expect(within(tableRegion).getByRole('group', { name: '任务状态筛选' })).toBeInTheDocument()
    expect(within(tableRegion).getByRole('button', { name: '新建任务' })).toBeInTheDocument()
    expect(within(tableRegion).getByText('日志与临时文件清理')).toBeInTheDocument()
    expect(within(tableRegion).getByRole('switch', { name: '启用任务 日志与临时文件清理' })).toBeChecked()
  })

  it('并行运行时列表只打开详情；选中目标先结束后不改停另一条记录', async () => {
    const a = {
      id: 'run-A', jobId: 'two', status: 'running' as const, trigger: 'manual' as const,
      startedAt: '2026-12-28T00:00:00Z', finishedAt: null, durationMs: null,
      errorSummary: null, exitCode: null, logBytes: 0, logTruncated: false,
    }
    const b = { ...a, id: 'run-B', trigger: 'agent' as const }
    const job = makeJob({ name: '同时执行', id: 'two', lastRun: b, activeRuns: [b, a], overlapPolicy: 'allow' })
    const cancelRun = vi.fn()
    let change!: (id: string) => void
    const listJobs = vi.fn().mockResolvedValueOnce({ jobs: [job], timezone: 'UTC' })
      .mockResolvedValue({ jobs: [{ ...job, activeRuns: [b] }], timezone: 'UTC' })
    const listRuns = vi.fn().mockResolvedValueOnce([b, a])
      .mockResolvedValue([b, { ...a, status: 'succeeded', durationMs: 119999 }])
    renderApp('/cron', { gateway: gatewayWithCron({
      listJobs, listRuns, cancelRun, subscribeChanges: fn => { change = fn; return () => {} },
      readRunLogs: async () => ({ lines: [], status: 'succeeded', next: 0, total: 0, truncated: false }),
    }) })
    fireEvent.click(await screen.findByRole('button', { name: '选择要停止的执行 同时执行' }))
    const dialog = within(await screen.findByRole('dialog', { name: /同时执行/ }))
    expect(dialog.queryByRole('button', { name: '停止运行' })).toBeNull()
    fireEvent.click(await dialog.findByRole('button', { name: /run-A/ }))
    expect(dialog.getByRole('button', { name: '停止运行' })).toBeEnabled()
    act(() => change('two'))
    expect(await dialog.findByText('耗时：2 分')).toBeVisible()
    expect(dialog.queryByRole('button', { name: '停止运行' })).toBeNull()
    expect(cancelRun).not.toHaveBeenCalled()
  })

  it('无权限访问 /cron 时渲染 NoPermissionState', async () => {
    const base = createMockGateway({ eventStream: 'memory', eventIntervalMs: 60_000 })
    vi.spyOn(base.session, 'canView').mockImplementation(async (area) => area !== 'cron')
    renderApp('/cron', { gateway: base })

    expect(await screen.findByText('无权限查看「定时任务」')).toBeInTheDocument()
    expect(screen.queryByRole('region', { name: '定时任务表' })).not.toBeInTheDocument()
  })

  it.each([
    ['UTC', '2026-02-28T23:30:00Z', '2026-02-28 23:30'],
    ['Asia/Shanghai', '2026-02-28T23:30:00Z', '2026-03-01 07:30'],
    ['America/New_York', '2026-03-08T07:00:00Z', '2026-03-08 03:00'],
    ['America/New_York', '2026-11-01T05:30:00Z', '2026-11-01 01:30:00 GMT−04:00'],
    ['America/New_York', '2026-11-01T06:30:00Z', '2026-11-01 01:30:00 GMT−05:00'],
    ['Local', '2026-11-01T01:30:00-04:00', '2026-11-01 01:30:00 GMT−04:00'],
    ['CST', '2026-03-01T00:30:00+08:00', '2026-03-01 00:30:00 GMT+08:00'],
    ['Unknown/Server', '2026-11-01T01:30:00-05:00', '2026-11-01 01:30:00 GMT−05:00'],
    ['+08:00', '2026-02-28T23:30:00Z', '2026-03-01 07:30:00 GMT+08:00'],
  ])('按调度时区 %s 展示 %s', async (timezone, nextRunAt, expected) => {
    const job = makeJob({ id: 'tz', name: '跨时区', nextRunAt })
    renderApp('/cron', { gateway: gatewayWithCron({ listJobs: async () => ({ jobs: [job], timezone }) }) })
    expect(await screen.findByText('跨时区')).toBeVisible()
    expect(screen.getByText(/下次：/)).toHaveTextContent(expected)
  })

  it('首次加载失败显示 ErrorState，点击重试可恢复列表', async () => {
    const user = userEvent.setup()
    const seedJob = makeJob({ id: 'job-recover', name: '恢复后任务' })
    const listJobs = vi.fn<ElysianGateway['cron']['listJobs']>()
      .mockRejectedValueOnce(new Error('调度器暂不可用'))
      .mockResolvedValueOnce({ jobs: [seedJob], timezone: 'Asia/Shanghai' })

    renderApp('/cron', { gateway: gatewayWithCron({ listJobs }) })
    expect(await screen.findByRole('region', { name: '定时任务加载失败' })).toBeInTheDocument()
    expect(screen.getByText('调度器暂不可用')).toBeInTheDocument()

    await user.click(screen.getByRole('button', { name: '重试' }))
    expect(await screen.findByText('恢复后任务')).toBeInTheDocument()
    expect(listJobs).toHaveBeenCalledTimes(2)
  })

  it('支持 toolbarNavigation 状态筛选与内建搜索过滤', async () => {
    const user = userEvent.setup()
    renderApp('/cron')
    const table = await screen.findByRole('region', { name: '定时任务表' })

    const filterGroup = within(table).getByRole('group', { name: '任务状态筛选' })
    expect(within(filterGroup).getAllByRole('button').map((b) => b.textContent)).toEqual([
      '全部',
      '已启用',
      '已停用',
    ])

    await user.click(within(filterGroup).getByRole('button', { name: '已停用' }))
    expect(within(table).getByText('数据库每日备份脚本')).toBeInTheDocument()
    expect(within(table).queryByText('站点健康巡检')).not.toBeInTheDocument()

    await user.click(within(filterGroup).getByRole('button', { name: '全部' }))
    const search = within(table).getByRole('searchbox')
    await user.type(search, 'python3')
    // searchText 应覆盖描述/表达式/脚本/账号等非直接展示字段
    await user.clear(search)
    await user.type(search, 'TARGET_ENV')
    expect(within(table).getByText('站点健康巡检')).toBeInTheDocument()
    await waitFor(() => expect(within(table).queryByText('数据库每日备份脚本')).not.toBeInTheDocument())
  })

  it('ToggleSwitch 切换单个任务启用状态', async () => {
    const user = userEvent.setup()
    renderApp('/cron')
    const table = await screen.findByRole('region', { name: '定时任务表' })
    const toggle = within(table).getByRole('switch', { name: '启用任务 站点健康巡检' })
    expect(toggle).toBeChecked()

    await user.click(toggle)
    await waitFor(() => expect(toggle).not.toBeChecked())
  })

  it('多选 TableBatchActions 批量删除遇首错中断并展示逐项结果与汇总提示', async () => {
    const user = userEvent.setup()
    const j1 = makeJob({ id: 'j-1', name: '任务甲' })
    const j2 = makeJob({ id: 'j-2', name: '任务乙' })
    const j3 = makeJob({ id: 'j-3', name: '任务丙' })
    const deleteJob = vi.fn<ElysianGateway['cron']['deleteJob']>()
      .mockResolvedValueOnce(undefined)
      .mockRejectedValueOnce(new Error('该任务正在运行中，请先停止后再删除'))
      .mockResolvedValueOnce(undefined)

    const gateway = gatewayWithCron({
      listJobs: vi.fn(async () => ({ jobs: [j1, j2, j3], timezone: 'Asia/Shanghai' })),
      deleteJob,
    })
    renderApp('/cron', { gateway })
    const table = await screen.findByRole('region', { name: '定时任务表' })

    await user.click(within(table).getByRole('checkbox', { name: '选择 任务甲' }))
    await user.click(within(table).getByRole('checkbox', { name: '选择 任务乙' }))
    await user.click(within(table).getByRole('checkbox', { name: '选择 任务丙' }))

    expect(within(table).getByText('已选 3 项')).toBeInTheDocument()
    await user.click(within(table).getByRole('button', { name: '批量删除' }))
    const dialog = await screen.findByRole('dialog', { name: '确认批量删除？' })
    await user.click(within(dialog).getByRole('button', { name: '确认批量删除' }))

    await waitFor(() => expect(deleteJob).toHaveBeenCalledTimes(2))
    expect(deleteJob).toHaveBeenNthCalledWith(1, 'j-1')
    expect(deleteJob).toHaveBeenNthCalledWith(2, 'j-2')

    const reportDialog = await screen.findByRole('dialog', { name: '批量删除结果' })
    const reportItems = within(reportDialog).getAllByRole('listitem').map((el) => el.textContent)
    expect(reportItems[0]).toMatch(/任务甲.*成功/)
    expect(reportItems[1]).toMatch(/任务乙.*失败.*该任务正在运行中/)
    expect(reportItems[2]).toMatch(/任务丙.*未执行/)
    expect(useMessageStore.getState().messages[0]?.tone).toBe('danger')
    expect(useMessageStore.getState().messages[0]?.message).toContain('成功 1、失败 1')
  })

  it('存在 running 任务时可见页每 2 秒静默刷新，隐藏页暂停，失败不弹出全局 toast', async () => {
    vi.useFakeTimers()
    try {
      const runningJob = makeJob({
        id: 'job-running',
        name: '运行中任务',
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
      })
      const listJobs = vi.fn<ElysianGateway['cron']['listJobs']>()
        .mockResolvedValueOnce({ jobs: [runningJob], timezone: 'Asia/Shanghai' })
        .mockResolvedValueOnce({ jobs: [runningJob], timezone: 'Asia/Shanghai' })
        .mockRejectedValueOnce(new Error('网络波动'))

      renderApp('/cron', { gateway: gatewayWithCron({ listJobs }) })
      await act(async () => { await Promise.resolve(); await Promise.resolve() })
      expect(listJobs).toHaveBeenCalledTimes(1)

      await act(async () => { await vi.advanceTimersByTimeAsync(2000) })
      expect(listJobs).toHaveBeenCalledTimes(2)

      // 隐藏页面后不再触发轮询
      act(() => { setVisibility('hidden') })
      await act(async () => { await vi.advanceTimersByTimeAsync(6000) })
      expect(listJobs).toHaveBeenCalledTimes(2)

      // 恢复可见后立即补跑一次，静默失败仅展示行内过期提示，不发全局通知
      act(() => { setVisibility('visible') })
      await act(async () => { await vi.advanceTimersByTimeAsync(0) })
      expect(listJobs).toHaveBeenCalledTimes(3)
      expect(useCronStore.getState().jobs).toHaveLength(1)
      expect(screen.getByRole('alert')).toHaveTextContent('网络波动')
      expect(useMessageStore.getState().messages).toHaveLength(0)
    } finally {
      vi.useRealTimers()
    }
  })

  it('无 running 任务时不会周期性触发静默刷新', async () => {
    vi.useFakeTimers({ now: new Date('2026-12-28T05:00:00Z') })
    try {
      const report: ScheduledJobListReport = {
        jobs: [makeJob({ id: 'job-idle', name: '空闲任务' })],
        timezone: 'Asia/Shanghai',
      }
      const listJobs = vi.fn(async () => report)
      renderApp('/cron', { gateway: gatewayWithCron({ listJobs }) })
      await act(async () => { await Promise.resolve(); await Promise.resolve() })
      expect(listJobs).toHaveBeenCalledTimes(1)

      await act(async () => { await vi.advanceTimersByTimeAsync(10_000) })
      expect(listJobs).toHaveBeenCalledTimes(1)
    } finally {
      vi.useRealTimers()
    }
  })

  it('点击批量启用与批量停用调用对应 store 动作并更新表格状态', async () => {
    const user = userEvent.setup()
    const j1 = makeJob({ id: 'j-a', name: '启用目标A', enabled: false })
    const j2 = makeJob({ id: 'j-b', name: '启用目标B', enabled: false })
    const setEnabled = vi.fn<ElysianGateway['cron']['setEnabled']>(async (id, enabled) =>
      makeJob({ id, name: id === 'j-a' ? '启用目标A' : '启用目标B', enabled }),
    )
    renderApp('/cron', {
      gateway: gatewayWithCron({
        listJobs: vi.fn(async () => ({ jobs: [j1, j2], timezone: 'Asia/Shanghai' })),
        setEnabled,
      }),
    })
    const table = await screen.findByRole('region', { name: '定时任务表' })
    await user.click(within(table).getByRole('checkbox', { name: '选择 启用目标A' }))
    await user.click(within(table).getByRole('checkbox', { name: '选择 启用目标B' }))
    await user.click(within(table).getByRole('button', { name: '批量启用' }))
    const dialog = await screen.findByRole('dialog', { name: '确认批量启用？' })
    await user.click(within(dialog).getByRole('button', { name: '确认批量启用' }))

    await waitFor(() => expect(setEnabled).toHaveBeenCalledTimes(2))
    expect(setEnabled).toHaveBeenNthCalledWith(1, 'j-a', true)
    expect(setEnabled).toHaveBeenNthCalledWith(2, 'j-b', true)
    await user.click(within(await screen.findByRole('dialog', { name: '批量启用结果' })).getByRole('button', { name: '关闭' }))

    fireEvent.click(within(table).getByRole('switch', { name: '启用任务 启用目标A' }))
    await waitFor(() => expect(setEnabled).toHaveBeenLastCalledWith('j-a', false))
  })
})

describe('到点自动同步', () => {
  const start = Date.parse('2026-12-28T05:59:55Z')
  const due = '2026-12-28T06:00:00Z'
  const next = '2026-12-28T06:01:00Z'
  const job = makeJob({ id: 'auto', name: '自动同步', schedule: '* * * * *', nextRunAt: due })
  const report = (item: ScheduledJob) => ({ jobs: [item], timezone: 'UTC' })
  const advance = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms) })
  const scheduled = {
    id: 'scheduled-1', trigger: 'scheduled' as const, status: 'succeeded' as const,
    startedAt: due, finishedAt: due, durationMs: 0, exitCode: 0, errorSummary: null,
  }

  it('同刻任务合并回读，忽略无效时间，运行结束后在下一分钟重新唤醒', async () => {
    vi.useFakeTimers({ now: start })
    try {
      const second = { ...job, id: 'two', name: '第二项' }
      const invalid = { ...job, id: 'invalid', name: '时间无效', nextRunAt: 'invalid' }
      const done = { ...job, lastRun: scheduled, nextRunAt: next }
      const running = { ...second, lastRun: { ...scheduled, id: 'r2', status: 'running' }, nextRunAt: next }
      const finished = { ...running, lastRun: { ...scheduled, id: 'r2' } }
      const listJobs = vi.fn()
        .mockResolvedValueOnce({ jobs: [invalid, job, second], timezone: 'UTC' })
        .mockResolvedValueOnce({ jobs: [done, running], timezone: 'UTC' })
        .mockResolvedValue({ jobs: [done, finished], timezone: 'UTC' })
      renderApp('/cron', { gateway: gatewayWithCron({ listJobs }) })
      await advance(0)
      await advance(5000)
      expect(listJobs).toHaveBeenCalledTimes(2)
      expect(useCronStore.getState().jobs).toEqual([done, running])
      await advance(2000)
      expect(useCronStore.getState().jobs).toEqual([done, finished])
      await advance(57999)
      expect(listJobs).toHaveBeenCalledTimes(3)
      await advance(1)
      expect(listJobs).toHaveBeenCalledTimes(4)
    } finally {
      vi.useRealTimers()
    }
  })

  it('下次时间先推进，期间其他任务刷新和手动执行均不取消到点复核', async () => {
    vi.useFakeTimers({ now: start })
    try {
      const manual = { ...scheduled, id: 'manual', trigger: 'manual' as const }
      const waiting = { ...job, nextRunAt: next, lastRun: manual }
      const listJobs = vi.fn().mockResolvedValueOnce(report(job))
        .mockResolvedValueOnce(report(waiting)).mockResolvedValueOnce(report({ ...waiting }))
        .mockResolvedValue(report({ ...waiting, lastRun: scheduled }))
      const gateway = gatewayWithCron({ listJobs })
      renderApp('/cron', { gateway })
      await advance(0)
      await advance(5000)
      await advance(500)
      await act(async () => { await useCronStore.getState().load(gateway) })
      await advance(1500)
      expect(useCronStore.getState().jobs[0]?.lastRun).toEqual(scheduled)
      await advance(6000)
      expect(listJobs).toHaveBeenCalledTimes(4)
    } finally {
      vi.useRealTimers()
    }
  })

  it('停用撤销唤醒，启用后编辑改期仅按新时间回读', async () => {
    vi.useFakeTimers({ now: start })
    try {
      const listJobs = vi.fn(async () => report(job))
      const gateway = gatewayWithCron({
        listJobs, setEnabled: async (_, enabled) => ({ ...job, enabled, nextRunAt: enabled ? next : null }),
        updateJob: async () => ({ ...job, nextRunAt: '2026-12-28T06:02:00Z', schedule: '2 * * * *' }),
      })
      renderApp('/cron', { gateway })
      await advance(0)
      const store = useCronStore.getState()
      await act(async () => { await store.setEnabled(gateway, job.id, false) })
      await advance(6000)
      await act(async () => { await store.setEnabled(gateway, job.id, true) })
      await act(async () => { await store.updateJob(gateway, job.id, { ...job, env: [], schedule: '2 * * * *' }) })
      await advance(118999)
      expect(listJobs).toHaveBeenCalledTimes(1)
      await advance(1)
      expect(listJobs).toHaveBeenCalledTimes(2)
    } finally {
      vi.useRealTimers()
    }
  })

  it.each(['succeeded', 'failed', 'skipped', 'running'] as const)('空闲页发现 %s 并更新下次时间，运行中才持续轮询', async status => {
    vi.useFakeTimers({ now: start })
    try {
      const lastRun = {
        id: 'new', trigger: 'scheduled' as const, status, startedAt: due,
        finishedAt: null, durationMs: null, exitCode: null, errorSummary: null,
      }
      const updated = { ...job, nextRunAt: next, lastRun }
      const listJobs = vi.fn().mockResolvedValueOnce(report(job)).mockResolvedValue(report(updated))
      const view = renderApp('/cron', { gateway: gatewayWithCron({ listJobs }) })
      await advance(0)
      await advance(4999)
      expect(listJobs).toHaveBeenCalledTimes(1)
      await advance(1)
      expect(useCronStore.getState().jobs[0]).toEqual(updated)
      expect(screen.getByText(({ succeeded: '成功', failed: '失败', skipped: '已跳过', running: '运行中' })[status])).toBeVisible()
      await advance(2000)
      const count = status === 'running' ? 3 : 2
      expect(listJobs).toHaveBeenCalledTimes(count)
      view.unmount()
      await advance(61000)
      expect(listJobs).toHaveBeenCalledTimes(count)
    } finally {
      vi.useRealTimers()
    }
  })

  it('浏览器快五秒仍按服务器时间核对触发', async () => {
    vi.useFakeTimers({ now: start + 5000 })
    try {
      const listJobs = vi.fn(async () => ({
        ...report({ ...job, nextRunAt: Date.now() >= start + 10000 ? next : due }),
        serverNow: new Date(Date.now() - 5000).toISOString(),
      }))
      renderApp('/cron', { gateway: gatewayWithCron({ listJobs }) })
      await advance(0)
      await advance(5000)
      expect(useCronStore.getState().jobs[0]?.nextRunAt).toBe(next)
    } finally {
      vi.useRealTimers()
    }
  })

  it('首屏列表到达时已经跨过触发点会核对，不持续轮询过期快照', async () => {
    vi.useFakeTimers({ now: start + 5100 })
    try {
      const listJobs = vi.fn(async () => report({ ...job }))
      renderApp('/cron', { gateway: gatewayWithCron({ listJobs }) })
      await advance(0)
      await advance(2000)
      expect(listJobs).toHaveBeenCalledTimes(2)
      await advance(10000)
      expect(listJobs).toHaveBeenCalledTimes(2)
    } finally {
      vi.useRealTimers()
    }
  })

  it('到点合并到较早的在途请求时复核一次，确认改期后按新时间唤醒', async () => {
    vi.useFakeTimers({ now: start })
    try {
      let finish!: (value: ScheduledJobListReport) => void
      const early = new Promise<ScheduledJobListReport>(resolve => { finish = resolve })
      const listJobs = vi.fn().mockResolvedValueOnce(report(job)).mockReturnValueOnce(early)
        .mockResolvedValue(report({ ...job, nextRunAt: next }))
      const gateway = gatewayWithCron({ listJobs })
      renderApp('/cron', { gateway })
      await advance(0)
      act(() => { void useCronStore.getState().load(gateway) })
      await advance(5000)
      expect(listJobs).toHaveBeenCalledTimes(2)
      await act(async () => { finish(report({ ...job })) })
      await advance(2000)
      expect(listJobs).toHaveBeenCalledTimes(3)
      await advance(5000)
      expect(listJobs).toHaveBeenCalledTimes(3)
      await advance(53000)
      expect(listJobs).toHaveBeenCalledTimes(4)
    } finally {
      vi.useRealTimers()
    }
  })

  it('隐藏跨过触发点，恢复时立即回读，记录晚于下次时间落库时补读一次', async () => {
    vi.useFakeTimers({ now: start })
    try {
      const updated = { ...job, nextRunAt: next }
      const listJobs = vi.fn().mockResolvedValueOnce(report(job)).mockResolvedValue(report(updated))
      renderApp('/cron', { gateway: gatewayWithCron({ listJobs }) })
      await advance(0)
      act(() => setVisibility('hidden'))
      await advance(6000)
      expect(listJobs).toHaveBeenCalledTimes(1)
      act(() => setVisibility('visible'))
      await advance(0)
      expect(listJobs).toHaveBeenCalledTimes(2)
      await advance(2000)
      expect(listJobs).toHaveBeenCalledTimes(3)
      await advance(6000)
      expect(listJobs).toHaveBeenCalledTimes(3)
      act(() => clearPrivateDisplays())
      act(() => setVisibility('hidden'))
      act(() => setVisibility('visible'))
      await advance(60000)
      expect(listJobs).toHaveBeenCalledTimes(3)
    } finally {
      vi.useRealTimers()
    }
  })
})

it('待保存的执行保持可见轮询并禁用触发和删除，终态确认后恢复', async () => {
  vi.useFakeTimers()
  try {
    const run = { id: 'pending', jobId: 'job', status: 'running' as const, trigger: 'manual' as const,
      resultPending: true, startedAt: '2026-12-28T05:00:00Z', finishedAt: null, durationMs: null,
      exitCode: null, errorSummary: null, logBytes: 1, logTruncated: false }
    const job = makeJob({ id: run.jobId, name: '待落库', enabled: false, nextRunAt: null, lastRun: run, activeRuns: [run] })
    const done = { ...job, activeRuns: [], lastRun: { ...run, status: 'succeeded' as const, resultPending: false } }
    const listJobs = vi.fn<ElysianGateway['cron']['listJobs']>()
      .mockResolvedValueOnce({ jobs: [job], timezone: 'UTC' })
      .mockResolvedValue({ jobs: [done], timezone: 'UTC' })
    renderApp('/cron', { gateway: gatewayWithCron({ listJobs }) })
    await act(async () => { await vi.advanceTimersByTimeAsync(0) })
    expect(screen.getByText('结果待保存')).toBeVisible()
    expect(screen.getByRole('button', { name: '立即执行 待落库' })).toBeDisabled()
    expect(screen.getByRole('button', { name: '删除 待落库' })).toBeDisabled()
    expect(screen.queryByRole('button', { name: '停止运行 待落库' })).toBeNull()
    await act(async () => { await vi.advanceTimersByTimeAsync(2000) })
    expect(screen.getByRole('button', { name: '立即执行 待落库' })).toBeEnabled()
    expect(screen.getByText('成功')).toBeVisible()
  } finally { vi.useRealTimers() }
})
