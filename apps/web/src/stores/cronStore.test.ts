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
