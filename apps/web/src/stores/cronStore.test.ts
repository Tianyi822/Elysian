import type { CronRunLogsPage, ScheduledJob, ScheduledJobListReport, ScheduledRun } from '@elysian/contracts'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { createMockGateway } from '../adapters/mock/gateway'
import type { ElysianGateway } from '../contracts/adapters'
import { useCronStore } from './cronStore'
import { useMessageStore } from './messageStore'
import { clearPrivateDisplays } from './sessionCleanup'

function deferred<T>() {
  let resolve!: (value: T) => void
  let reject!: (error: Error) => void
  const promise = new Promise<T>((done, fail) => {
    resolve = done
    reject = fail
  })
  return { promise, resolve, reject }
}

function makeJob(id: string, name: string, enabled = true): ScheduledJob {
  return {
    id,
    name,
    description: `${name} 描述`,
    enabled,
    schedule: '0 3 * * *',
    payload: { mode: 'inline', runtime: 'bash', content: `echo ${id}` },
    runAs: 'root',
    workingDir: '/tmp',
    timeoutSeconds: 60,
    overlapPolicy: 'skip',
    env: [],
    nextRunAt: enabled ? '2026-12-29T03:00:00+08:00' : null,
    lastRun: null,
    createdAt: '2026-12-28T00:00:00.000Z',
    updatedAt: '2026-12-28T00:00:00.000Z',
  }
}

function makeRun(id: string, jobId: string): ScheduledRun {
  return {
    id,
    jobId,
    trigger: 'manual',
    status: 'running',
    startedAt: '2026-12-28T05:00:00.000Z',
    finishedAt: null,
    durationMs: null,
    exitCode: null,
    errorSummary: null,
    logBytes: 12,
    logTruncated: false,
  }
}

function gatewayWithCron(overrides: Partial<ElysianGateway['cron']> = {}): ElysianGateway {
  const base = createMockGateway({ eventStream: 'memory' })
  return {
    ...base,
    cron: {
      ...base.cron,
      ...overrides,
    },
  }
}

beforeEach(() => {
  clearPrivateDisplays()
  useMessageStore.setState(useMessageStore.getInitialState())
})

describe('cronStore 批量执行回执、会话清理与局部刷新', () => {
  it('批量删除 3 条任务，第 2 条因运行中失败时停止第 3 条并返回显式逐项回执', async () => {
    const j1 = makeJob('job-1', '任务一')
    const j2 = makeJob('job-2', '任务二')
    const j3 = makeJob('job-3', '任务三')
    const deleteJob = vi.fn<ElysianGateway['cron']['deleteJob']>()
      .mockResolvedValueOnce(undefined)
      .mockRejectedValueOnce(new Error('该任务正在运行中，请先停止后再删除'))
      .mockResolvedValueOnce(undefined)

    const gateway = gatewayWithCron({
      listJobs: vi.fn(async () => ({ jobs: [j1, j2, j3], timezone: 'Asia/Shanghai' })),
      deleteJob,
    })

    await useCronStore.getState().load(gateway)
    const receipt = await useCronStore.getState().batchDelete(gateway, [j1.id, j2.id, j3.id])

    expect(deleteJob).toHaveBeenCalledTimes(2)
    expect(deleteJob).toHaveBeenNthCalledWith(1, 'job-1')
    expect(deleteJob).toHaveBeenNthCalledWith(2, 'job-2')
    expect(receipt).toEqual({
      action: 'delete',
      succeededCount: 1,
      failedCount: 1,
      pendingCount: 1,
      stoppedEarly: true,
      items: [
        { jobId: 'job-1', jobName: '任务一', status: 'succeeded' },
        { jobId: 'job-2', jobName: '任务二', status: 'failed', error: '该任务正在运行中，请先停止后再删除' },
        { jobId: 'job-3', jobName: '任务三', status: 'pending', error: '前序操作失败，未执行' },
      ],
    })
    expect(useCronStore.getState().jobs.map((job) => job.id)).toEqual(['job-2', 'job-3'])
    expect(useMessageStore.getState().messages[0]?.tone).toBe('danger')
  })

  it('批量启停 3 条任务，第 2 条失败时停止第 3 条并返回显式逐项回执', async () => {
    const j1 = makeJob('job-1', '任务一', true)
    const j2 = makeJob('job-2', '任务二', true)
    const j3 = makeJob('job-3', '任务三', true)
    const setEnabled = vi.fn<ElysianGateway['cron']['setEnabled']>()
      .mockResolvedValueOnce({ ...j1, enabled: false, nextRunAt: null })
      .mockRejectedValueOnce(new Error('服务暂时不可用'))
      .mockResolvedValueOnce({ ...j3, enabled: false, nextRunAt: null })

    const gateway = gatewayWithCron({
      listJobs: vi.fn(async () => ({ jobs: [j1, j2, j3], timezone: 'Asia/Shanghai' })),
      setEnabled,
    })

    await useCronStore.getState().load(gateway)
    const receipt = await useCronStore.getState().batchSetEnabled(gateway, [j1.id, j2.id, j3.id], false)

    expect(setEnabled).toHaveBeenCalledTimes(2)
    expect(receipt).toEqual({
      action: 'disable',
      succeededCount: 1,
      failedCount: 1,
      pendingCount: 1,
      stoppedEarly: true,
      items: [
        { jobId: 'job-1', jobName: '任务一', status: 'succeeded' },
        { jobId: 'job-2', jobName: '任务二', status: 'failed', error: '服务暂时不可用' },
        { jobId: 'job-3', jobName: '任务三', status: 'pending', error: '前序操作失败，未执行' },
      ],
    })
    expect(useCronStore.getState().jobs.map((job) => [job.id, job.enabled])).toEqual([
      ['job-1', false],
      ['job-2', true],
      ['job-3', true],
    ])
  })

  it('在途 listJobs / listRuns / readRunLogs 遇 clearPrivateDisplays 后丢弃迟到响应', async () => {
    const jobsReq = deferred<ScheduledJobListReport>()
    const runsReq = deferred<readonly ScheduledRun[]>()
    const logsReq = deferred<CronRunLogsPage>()

    const gateway = gatewayWithCron({
      listJobs: vi.fn(() => jobsReq.promise),
      listRuns: vi.fn(() => runsReq.promise),
      readRunLogs: vi.fn(() => logsReq.promise),
    })

    const loadPromise = useCronStore.getState().load(gateway)
    const runsPromise = useCronStore.getState().loadRuns(gateway, 'job-1')
    const logsPromise = useCronStore.getState().loadRunLogs(gateway, 'job-1', 'run-1', 0)

    clearPrivateDisplays()

    jobsReq.resolve({ jobs: [makeJob('job-1', '迟到任务')], timezone: 'Asia/Shanghai' })
    runsReq.resolve([makeRun('run-1', 'job-1')])
    logsReq.resolve({ lines: ['late line'], next: 9, total: 9, truncated: false, status: 'succeeded' })

    await Promise.all([loadPromise, runsPromise, logsPromise])

    expect(useCronStore.getState()).toMatchObject({
      jobs: [],
      timezone: '',
      status: 'idle',
      refreshing: false,
      errorMessage: undefined,
      filter: 'all',
      togglingIds: [],
      runningActionIds: [],
      runsByJob: {},
      logPagesByRun: {},
    })
  })

  it('在途刷新失败在 clearPrivateDisplays 后不写入 errorMessage', async () => {
    const jobsReq = deferred<ScheduledJobListReport>()
    const gateway = gatewayWithCron({ listJobs: vi.fn(() => jobsReq.promise) })

    const loadPromise = useCronStore.getState().load(gateway)
    clearPrivateDisplays()
    jobsReq.reject(new Error('旧会话错误'))
    await loadPromise

    expect(useCronStore.getState().status).toBe('idle')
    expect(useCronStore.getState().errorMessage).toBeUndefined()
    expect(useMessageStore.getState().messages).toHaveLength(0)
  })

  it('局部手动刷新与静默刷新失败时保留既有 jobs 快照且不进入整页错误态', async () => {
    const seedJob = makeJob('job-1', '已有任务')
    const secondRead = deferred<ScheduledJobListReport>()
    const listJobs = vi.fn<ElysianGateway['cron']['listJobs']>()
      .mockResolvedValueOnce({ jobs: [seedJob], timezone: 'Asia/Shanghai' })
      .mockReturnValueOnce(secondRead.promise)
      .mockRejectedValueOnce(new Error('静默刷新网络中断'))

    const gateway = gatewayWithCron({ listJobs })
    await useCronStore.getState().load(gateway)
    expect(useCronStore.getState().status).toBe('ready')
    expect(useCronStore.getState().jobs).toEqual([seedJob])

    const manualPromise = useCronStore.getState().load(gateway)
    expect(useCronStore.getState().status).toBe('ready')
    expect(useCronStore.getState().refreshing).toBe(true)
    expect(useCronStore.getState().jobs).toEqual([seedJob])

    secondRead.reject(new Error('手动刷新超时'))
    await manualPromise

    expect(useCronStore.getState().status).toBe('ready')
    expect(useCronStore.getState().refreshing).toBe(false)
    expect(useCronStore.getState().jobs).toEqual([seedJob])
    expect(useCronStore.getState().errorMessage).toBe('手动刷新超时')
    expect(useMessageStore.getState().messages[0]?.tone).toBe('danger')

    const silentPromise = useCronStore.getState().load(gateway, { silent: true })
    expect(useCronStore.getState().refreshing).toBe(false)
    await silentPromise

    expect(useCronStore.getState().status).toBe('ready')
    expect(useCronStore.getState().jobs).toEqual([seedJob])
    expect(useCronStore.getState().errorMessage).toBe('静默刷新网络中断')
    expect(useMessageStore.getState().messages).toHaveLength(1)
  })

  it('按顺序偏移追加日志页并在 offset=0 时重置', async () => {
    const readRunLogs = vi.fn<ElysianGateway['cron']['readRunLogs']>()
      .mockResolvedValueOnce({ lines: ['line-1'], next: 7, total: 14, truncated: false, status: 'running' })
      .mockResolvedValueOnce({ lines: ['line-2'], next: 14, total: 14, truncated: false, status: 'succeeded' })
      .mockResolvedValueOnce({ lines: ['fresh'], next: 5, total: 5, truncated: false, status: 'succeeded' })
    const gateway = gatewayWithCron({ readRunLogs })

    await useCronStore.getState().loadRunLogs(gateway, 'job-1', 'run-1', 0)
    await useCronStore.getState().loadRunLogs(gateway, 'job-1', 'run-1', 7)
    expect(useCronStore.getState().logPagesByRun['run-1']).toEqual({
      lines: ['line-1', 'line-2'],
      next: 14,
      total: 14,
      truncated: false,
      status: 'succeeded',
    })

    await useCronStore.getState().loadRunLogs(gateway, 'job-1', 'run-1', 0)
    expect(useCronStore.getState().logPagesByRun['run-1']).toEqual({
      lines: ['fresh'],
      next: 5,
      total: 5,
      truncated: false,
      status: 'succeeded',
    })
  })

  it('批量删除在途触发 clearPrivateDisplays 后丢弃迟到提交并停止后续项', async () => {
    const j1 = makeJob('job-1', '任务一')
    const j2 = makeJob('job-2', '任务二')
    const firstDelete = deferred<void>()
    const deleteJob = vi.fn<ElysianGateway['cron']['deleteJob']>()
      .mockReturnValueOnce(firstDelete.promise)
      .mockResolvedValueOnce(undefined)

    const gateway = gatewayWithCron({
      listJobs: vi.fn(async () => ({ jobs: [j1, j2], timezone: 'Asia/Shanghai' })),
      deleteJob,
    })

    await useCronStore.getState().load(gateway)
    const batchPromise = useCronStore.getState().batchDelete(gateway, [j1.id, j2.id])
    clearPrivateDisplays()
    firstDelete.resolve(undefined)

    const receipt = await batchPromise
    expect(deleteJob).toHaveBeenCalledTimes(1)
    expect(receipt.stoppedEarly).toBe(true)
    expect(receipt.pendingCount).toBe(2)
    expect(useCronStore.getState().jobs).toEqual([])
    expect(useCronStore.getState().runningActionIds).toEqual([])
    expect(useMessageStore.getState().messages).toHaveLength(0)
  })
})

it('每次主动触发使用独立请求标识，核实已有请求时沿用原标识', async () => {
  const runNow = vi.fn<ElysianGateway['cron']['runNow']>(async () => makeRun('r', 'j'))
  const lookupRun = vi.fn(async () => makeRun('r', 'j'))
  const gateway = gatewayWithCron({ runNow, lookupRun })
  const trigger = useCronStore.getState().runNow
  await trigger(gateway, 'j')
  await trigger(gateway, 'j')
  const [first, second] = runNow.mock.calls
  expect(first![1]).toBeTruthy()
  expect(second![1]).not.toBe(first![1])
  await trigger(gateway, 'j', first![1])
  expect(runNow).toHaveBeenCalledTimes(2)
  expect(lookupRun).toHaveBeenCalledWith('j', first![1])
})

it('显式 null 不得转成新标识发起执行', async () => {
  const gateway = createMockGateway({ eventStream: 'memory' })
  const job = (await gateway.cron.listJobs()).jobs[0]!
  const before = await gateway.cron.listRuns(job.id)
  expect(await useCronStore.getState().runNow(gateway, job.id, null as unknown as string)).toBeUndefined()
  expect(await gateway.cron.listRuns(job.id)).toEqual(before)
})

it('核实被裁剪请求时返回原回执，不插回历史或覆盖最近执行', async () => {
  const job = makeJob('a', '原任务')
  const old = { ...makeRun('old', job.id), status: 'interrupted' as const }
  const runs = Array.from({ length: 50 }, (_, index) => ({
    ...makeRun(`later-${index}`, job.id), status: 'succeeded' as const,
    startedAt: new Date(Date.parse(old.startedAt) + (50 - index) * 1000).toISOString(),
  }))
  job.lastRun = runs[0]!
  const gateway = gatewayWithCron({ lookupRun: async () => old })
  useCronStore.setState({ jobs: [job], runsByJob: { a: runs }, status: 'ready' })
  expect(await useCronStore.getState().runNow(gateway, 'a', 'known')).toEqual(old)
  expect(useCronStore.getState().runsByJob.a).toEqual(runs)
  expect(useCronStore.getState().jobs[0]?.lastRun).toEqual(job.lastRun)
})

describe('删除任务时回收日志', () => {
  const page: CronRunLogsPage = { lines: ['a\n'], next: 2, total: 4, truncated: false, status: 'succeeded' }

  it.each(['成功', '失败'])('删除后丢弃首次与续读的迟到%s响应，同时清理已裁剪的缓存', async (result) => {
    const pending = deferred<CronRunLogsPage>()
    const gateway = gatewayWithCron({
      readRunLogs: async (_, id, offset) => id === 'first' || offset ? pending.promise : page,
      deleteJob: async () => {},
    })
    const store = useCronStore.getState()
    await store.loadRunLogs(gateway, 'a', 'pruned')
    await store.loadRunLogs(gateway, 'a', 'recent')
    const first = store.loadRunLogs(gateway, 'a', 'first')
    const more = store.loadRunLogs(gateway, 'a', 'recent', 2)
    expect(await store.deleteJob(gateway, 'a')).toBe(true)
    expect(useCronStore.getState().logPagesByRun).toEqual({})
    if (result === '成功') pending.resolve({ ...page, next: 4 })
    else pending.reject(new Error('已删除的日志'))
    expect(await Promise.all([first, more])).toEqual([undefined, undefined])
    expect(useCronStore.getState().logPagesByRun).toEqual({})
    expect(useMessageStore.getState().messages.map(item => item.tone)).toEqual(['success'])
  })

  it('批量部分失败仅清理成功项，其他任务继续按原偏移读取', async () => {
    const more = deferred<CronRunLogsPage>()
    const gateway = gatewayWithCron({
      readRunLogs: async (_, __, offset) => offset ? more.promise : page,
      deleteJob: async (id) => { if (id === 'b') throw new Error('正在运行') },
    })
    const store = useCronStore.getState()
    for (const id of ['a', 'b', 'c']) await store.loadRunLogs(gateway, id, 'run-' + id)
    const reading = store.loadRunLogs(gateway, 'b', 'run-b', 2)
    const receipt = await store.batchDelete(gateway, ['a', 'b', 'c'])
    expect(receipt).toMatchObject({ succeededCount: 1, failedCount: 1, pendingCount: 1 })
    more.resolve({ ...page, lines: ['b\n'], next: 4 })
    await reading
    expect(useCronStore.getState().logPagesByRun).toEqual({
      'run-b': { ...page, lines: ['a\n', 'b\n'], next: 4 }, 'run-c': page,
    })
  })

  it('登录替换后旧请求不覆盖同一执行的新日志', async () => {
    const pending = deferred<CronRunLogsPage>()
    const gateway = gatewayWithCron({ readRunLogs: vi.fn().mockReturnValueOnce(pending.promise).mockResolvedValue(page) })
    const store = useCronStore.getState()
    const reading = store.loadRunLogs(gateway, 'a', 'r')
    clearPrivateDisplays()
    await store.loadRunLogs(gateway, 'a', 'r')
    pending.resolve({ ...page, lines: ['old'] })
    expect(await reading).toBeUndefined()
    expect(useCronStore.getState().logPagesByRun).toEqual({ r: page })
  })
})

describe('列表回读与已确认写入的顺序', () => {
  const actions = ['启停', '新建', '编辑', '删除', '执行', '中止', '批量启停', '批量删除']
  it.each(actions.flatMap(action => ['成功', '失败'].map(result => ({ action, result }))))('$action 后迟到的列表$result不能覆盖结果', async ({ action, result }) => {
    const job = makeJob('a', '原任务')
    const run = makeRun('r', job.id)
    if (action === '中止') job.lastRun = run
    const old = deferred<ScheduledJobListReport>()
    const listJobs = vi.fn(() => old.promise)
    const created = makeJob('b', '新任务')
    const edited = makeJob('a', '编辑后')
    const gateway = gatewayWithCron({
      listJobs, setEnabled: async () => makeJob('a', '原任务', false),
      createJob: async () => created, updateJob: async () => edited,
      deleteJob: async () => {}, runNow: async () => run,
      cancelRun: async () => ({ ...run, status: 'cancelled' }),
    })
    useCronStore.setState({ jobs: [job], status: 'ready' })
    const store = useCronStore.getState()
    const pending = store.load(gateway, { silent: true })
    expect(store.load(gateway)).toBe(pending)
    const input = { ...edited, env: [] }
    switch (action) {
      case '启停': await store.setEnabled(gateway, 'a', false); break
      case '新建': await store.createJob(gateway, input); break
      case '编辑': await store.updateJob(gateway, 'a', input); break
      case '删除': await store.deleteJob(gateway, 'a'); break
      case '执行': await store.runNow(gateway, 'a'); break
      case '中止': await store.cancelRun(gateway, 'a', 'r'); break
      case '批量启停': await store.batchSetEnabled(gateway, ['a'], false); break
      case '批量删除': await store.batchDelete(gateway, ['a']); break
    }
    const confirmed = useCronStore.getState().jobs
    expect(confirmed).not.toEqual([job])
    const messages = useMessageStore.getState().messages
    if (result === '成功') old.resolve({ jobs: [job], timezone: 'UTC' })
    else old.reject(new Error('迟到的列表错误'))
    await pending
    expect(useCronStore.getState()).toMatchObject({ jobs: confirmed, refreshing: false, errorMessage: undefined })
    expect(useMessageStore.getState().messages).toEqual(messages)
  })

  it('批量删除第二项失败前，首项成功即阻止旧列表回填', async () => {
    const jobs = [makeJob('a', '第一项'), makeJob('b', '第二项')]
    const old = deferred<ScheduledJobListReport>()
    const second = deferred<void>()
    const started = deferred<void>()
    const gateway = gatewayWithCron({
      listJobs: () => old.promise,
      deleteJob: async id => {
        if (id === 'b') {
          started.resolve()
          await second.promise
        }
      },
    })
    useCronStore.setState({ jobs, status: 'ready' })
    const store = useCronStore.getState()
    const read = store.load(gateway)
    const batch = store.batchDelete(gateway, ['a', 'b'])
    await started.promise
    old.resolve({ jobs, timezone: 'UTC' })
    await read
    expect(useCronStore.getState()).toMatchObject({ jobs: [jobs[1]], refreshing: false })
    second.reject(new Error('正在运行'))
    expect(await batch).toMatchObject({ succeededCount: 1, failedCount: 1 })
    expect(useCronStore.getState().jobs).toEqual([jobs[1]])
  })

  it.each(['执行', '中止', '删除', '批量删除'])('%s后旧历史不能覆盖详情中的执行回执', async action => {
    const run = makeRun('r', 'a')
    const history = deferred<readonly ScheduledRun[]>()
    const gateway = gatewayWithCron({
      listRuns: () => history.promise, runNow: async () => run,
      cancelRun: async () => ({ ...run, status: 'cancelled' }), deleteJob: async () => {},
    })
    useCronStore.setState({ jobs: [makeJob('a', '任务')], runsByJob: { a: [run] }, status: 'ready' })
    const store = useCronStore.getState()
    const pending = store.loadRuns(gateway, 'a')
    if (action === '执行') await store.runNow(gateway, 'a')
    if (action === '中止') await store.cancelRun(gateway, 'a', 'r')
    if (action === '删除') await store.deleteJob(gateway, 'a')
    if (action === '批量删除') await store.batchDelete(gateway, ['a'])
    const confirmed = useCronStore.getState().runsByJob
    history.resolve(action === '执行' ? [] : [run])
    await pending
    expect(useCronStore.getState().runsByJob).toEqual(confirmed)
  })

  it('写后新刷新不合并到旧请求，迟到的失败不结束新刷新或发消息', async () => {
    const old = deferred<ScheduledJobListReport>()
    const fresh = deferred<ScheduledJobListReport>()
    const listJobs = vi.fn().mockReturnValueOnce(old.promise).mockReturnValueOnce(fresh.promise)
    const gateway = gatewayWithCron({ listJobs, deleteJob: async () => {} })
    useCronStore.setState({ jobs: [makeJob('a', '旧任务')], status: 'ready' })
    const store = useCronStore.getState()
    const pending = store.load(gateway)
    await store.deleteJob(gateway, 'a')
    const next = store.load(gateway)
    expect(listJobs).toHaveBeenCalledTimes(2)
    old.reject(new Error('过时的错误'))
    await pending
    expect(useCronStore.getState()).toMatchObject({ refreshing: true, errorMessage: undefined })
    expect(useMessageStore.getState().messages).toHaveLength(1)
    const jobs = [makeJob('b', '最新任务')]
    fresh.resolve({ jobs, timezone: 'UTC' })
    await next
    expect(useCronStore.getState()).toMatchObject({ jobs, refreshing: false })
  })
})

it.each(['单项启停', '批量启停', '编辑'])('%s 的迟到回执不能覆盖运行事实', async action => {
  const job = makeJob('late', '任务')
  const late = deferred<ScheduledJob>()
  const latest = { ...job, enabled: false, nextRunAt: null, lastRun: makeRun('r', job.id) }
  const gateway = gatewayWithCron({
    listJobs: async () => ({ jobs: [latest], timezone: 'UTC' }),
    setEnabled: () => late.promise, updateJob: () => late.promise,
  })
  useCronStore.setState({ jobs: [job], status: 'ready' })
  const store = useCronStore.getState()
  const actionDone = action === '编辑' ? store.updateJob(gateway, job.id, { ...job, env: [] })
    : action === '批量启停' ? store.batchSetEnabled(gateway, [job.id], false) : store.setEnabled(gateway, job.id, false)
  await store.load(gateway)
  late.resolve({ ...latest, lastRun: null })
  await actionDone
  expect(useCronStore.getState().jobs[0]?.lastRun?.id).toBe('r')
})

it('订阅合并通知，读取中有新事件时补读，清理后丢弃回调', async () => {
  vi.useFakeTimers()
  try {
    let change!: (jobId?: string) => void
    const leave = vi.fn()
    const first = deferred<ScheduledJobListReport>()
    const latest = makeJob('j', '短任务已结束')
    const listJobs = vi.fn().mockReturnValueOnce(first.promise).mockResolvedValue({ jobs: [latest], timezone: 'UTC' })
    const gateway = gatewayWithCron({ listJobs, subscribeChanges: fn => { change = fn; return leave } })
    useCronStore.getState().watch(gateway)
    change()
    change('j')
    await vi.advanceTimersByTimeAsync(60)
    expect(listJobs).toHaveBeenCalledTimes(1)
    change('j')
    first.resolve({ jobs: [makeJob('j', '旧状态')], timezone: 'UTC' })
    await vi.advanceTimersByTimeAsync(60)
    expect(listJobs).toHaveBeenCalledTimes(2)
    expect(useCronStore.getState().jobs).toEqual([latest])
    clearPrivateDisplays()
    expect(leave).toHaveBeenCalledOnce()
    change('j')
    await vi.advanceTimersByTimeAsync(100)
    expect(listJobs).toHaveBeenCalledTimes(2)
  } finally {
    vi.useRealTimers()
  }
})

it('执行结果未知时沿用原标识只读核实，未命中不重投', async () => {
  const runNow = vi.fn().mockRejectedValue(Object.assign(new Error('断线'), { uncertain: true }))
  const lookupRun = vi.fn().mockResolvedValueOnce(null).mockResolvedValue(makeRun('original','a'))
  const gateway = gatewayWithCron({ runNow, lookupRun })
  useCronStore.setState({ jobs: [makeJob('a','原任务')], status: 'ready' })
  const store = useCronStore.getState()
  await store.runNow(gateway, 'a')
  const id = runNow.mock.calls[0]![1]
  expect(useCronStore.getState().unknownRequests.a).toBe(id)
  await store.verifyRun(gateway,'a')
  expect(lookupRun).toHaveBeenCalledWith('a', id)
  expect(useCronStore.getState().unknownRequests.a).toBe(id)
  await store.verifyRun(gateway,'a')
  expect(useCronStore.getState().unknownRequests.a).toBeUndefined()
  expect(runNow).toHaveBeenCalledOnce()
})

it('隐藏时退订，清理后恢复可见不会再次注册旧网关', () => {
  const leave = vi.fn()
  const subscribeChanges = vi.fn(() => leave)
  const gateway = gatewayWithCron({ subscribeChanges })
  useCronStore.getState().watch(gateway)
  window.dispatchEvent(new Event('pagehide'))
  expect(leave).toHaveBeenCalledOnce()
  clearPrivateDisplays()
  window.dispatchEvent(new Event('pageshow'))
  expect(subscribeChanges).toHaveBeenCalledOnce()
})

it.each([false, true])('中止受理按执行标识追踪，终态先到：%s', async earlier => {
  const a = makeRun('a', 'job')
  const b = makeRun('b', 'job')
  const job = { ...makeJob('job', '并行'), lastRun: b, activeRuns: [b, a] }
  const accepted = deferred<ScheduledRun>()
  const cancelRun = vi.fn(() => accepted.promise)
  const gateway = gatewayWithCron({
    cancelRun,
    listRuns: vi.fn().mockRejectedValueOnce(new Error('断线')).mockResolvedValue([b, { ...a, status: 'succeeded' }]),
    listJobs: async () => ({ jobs: [{ ...job, activeRuns: [b] }], timezone: 'UTC' }),
  })
  useCronStore.setState({ jobs: [job], status: 'ready', runsByJob: { job: [b, a] } })
  const store = useCronStore.getState()
  const done = store.cancelRun(gateway, job.id, a.id)
  if (earlier) await store.load(gateway)
  accepted.resolve(a)
  await done
  if (!earlier) {
    expect(useCronStore.getState().pendingStops).toEqual([{ jobId: job.id, runId: a.id }])
    await store.cancelRun(gateway, job.id, a.id)
    expect(cancelRun).toHaveBeenCalledOnce()
    await store.load(gateway)
    expect(useCronStore.getState().pendingStops).toHaveLength(1)
    await store.load(gateway)
    expect(useMessageStore.getState().messages.filter(m => m.message.includes('执行结果：成功（a）'))).toHaveLength(1)
  }
  expect(useMessageStore.getState().messages.some(m => m.message === '已请求中止')).toBe(!earlier)
  expect(useCronStore.getState().pendingStops).toEqual([])
  expect(useCronStore.getState().jobs[0]?.activeRuns).toEqual([b])
})

it('无订阅时在配置回执与列表交错后补读运行事实', async () => {
  vi.useFakeTimers()
  try {
    const job = makeJob('late', '任务')
    const run = makeRun('new', job.id)
    const latest = { ...job, updatedAt: '2026-12-28T01:00:00.000Z', lastRun: run, activeRuns: [run] }
    const late = deferred<ScheduledJob>()
    const listJobs = vi.fn().mockResolvedValueOnce({ jobs: [{ ...job }], timezone: 'UTC' }).mockResolvedValue({ jobs: [latest], timezone: 'UTC' })
    const gateway = gatewayWithCron({ listJobs, updateJob: () => late.promise })
    useCronStore.setState({ jobs: [job], status: 'ready' })
    const store = useCronStore.getState()
    const update = store.updateJob(gateway, job.id, { ...job, env: [] })
    await store.load(gateway)
    late.resolve(latest)
    await update
    await vi.advanceTimersByTimeAsync(60)
    expect(listJobs).toHaveBeenCalledTimes(2)
    expect(useCronStore.getState().jobs[0]?.activeRuns).toEqual([run])
  } finally { vi.useRealTimers() }
})

it('待保存时保留已受理的中止，允许只读核实且不会重投', async () => {
  const job = makeJob('waiting', '等待保存')
  const pending = { ...makeRun('original', job.id), resultPending: true }
  const view = { ...job, activeRuns: [pending], lastRun: pending }
  const runNow = vi.fn(), deleteJob = vi.fn(), cancelRun = vi.fn()
  const lookupRun = vi.fn(async () => pending)
  const gateway = gatewayWithCron({ runNow, deleteJob, cancelRun, lookupRun, listJobs: async () => ({ jobs: [view], timezone: 'UTC' }) })
  useCronStore.setState({ jobs: [view], status: 'ready', pendingStops: [{ jobId: job.id, runId: pending.id }], unknownRequests: { [job.id]: 'key' } })
  const store = useCronStore.getState()
  await store.load(gateway)
  expect(useCronStore.getState().pendingStops).toHaveLength(1)
  await store.verifyRun(gateway, job.id)
  expect(lookupRun).toHaveBeenCalledWith(job.id, 'key')
  expect(useMessageStore.getState().messages[0]?.message).toContain('结果待保存')
  await store.runNow(gateway, job.id)
  await store.deleteJob(gateway, job.id)
  await store.batchDelete(gateway, [job.id])
  await store.cancelRun(gateway, job.id, pending.id)
  expect(runNow).not.toHaveBeenCalled()
  expect(deleteJob).not.toHaveBeenCalled()
  expect(cancelRun).not.toHaveBeenCalled()
  clearPrivateDisplays()
})
