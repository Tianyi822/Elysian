import type { AgentOperationApproval, CronApprovalPlan, ScheduledJob, ScheduledJobInput } from '@elysian/contracts'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { runCronAdapterContract } from '../cronAdapterContract'
import { MockCronAdapter } from '../mock/cronMockAdapter'
import { parseApproval } from './agent/agentChatGovernance'
import { createHttpCronAdapter, parseScheduledRun, parseCronRunLogsPage } from './cronHttpAdapter'
import { setUnauthorizedListener } from './unauthorized'

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'content-type': 'application/json' },
  })
}

function createFakeCronBackend() {
  const backend = new MockCronAdapter({ now: () => new Date('2026-12-28T05:00:00.000Z') })
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
    const rawUrl = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url
    const url = new URL(rawUrl, 'http://127.0.0.1:48100')
    const method = (init?.method ?? 'GET').toUpperCase()
    const path = url.pathname
    const body = typeof init?.body === 'string' && init.body.length > 0 ? JSON.parse(init.body) : undefined

    try {
      if (method === 'GET' && path === '/api/cron/jobs') {
        return jsonResponse(await backend.listJobs())
      }
      if (method === 'POST' && path === '/api/cron/jobs') {
        return jsonResponse(await backend.createJob(body as ScheduledJobInput), 201)
      }
      if (method === 'POST' && path === '/api/cron/preview') {
        return jsonResponse(await backend.previewSchedule(String(body?.expression ?? '')))
      }
      const toggleMatch = path.match(/^\/api\/cron\/jobs\/([^/]+)\/enabled$/)
      if (method === 'PATCH' && toggleMatch) {
        return jsonResponse(await backend.setEnabled(decodeURIComponent(toggleMatch[1]!), Boolean(body?.enabled)))
      }
      const lookupMatch = path.match(/^\/api\/cron\/jobs\/([^/]+)\/run-request$/)
      if (method === 'GET' && lookupMatch) {
        return jsonResponse({ run: await backend.lookupRun(decodeURIComponent(lookupMatch[1]!), url.searchParams.get('requestId')!) })
      }
      const runMatch = path.match(/^\/api\/cron\/jobs\/([^/]+)\/run$/)
      if (method === 'POST' && runMatch) {
        return jsonResponse(await backend.runNow(decodeURIComponent(runMatch[1]!), body?.requestId), 202)
      }
      const cancelMatch = path.match(/^\/api\/cron\/jobs\/([^/]+)\/runs\/([^/]+)\/cancel$/)
      if (method === 'POST' && cancelMatch) {
        return jsonResponse(await backend.cancelRun(decodeURIComponent(cancelMatch[1]!), decodeURIComponent(cancelMatch[2]!)))
      }
      const logsMatch = path.match(/^\/api\/cron\/jobs\/([^/]+)\/runs\/([^/]+)\/logs$/)
      if (method === 'GET' && logsMatch) {
        const offsetParam = url.searchParams.get('offset')
        const offset = offsetParam === null ? 0 : Number(offsetParam)
        return jsonResponse(await backend.readRunLogs(decodeURIComponent(logsMatch[1]!), decodeURIComponent(logsMatch[2]!), offset))
      }
      const runsMatch = path.match(/^\/api\/cron\/jobs\/([^/]+)\/runs$/)
      if (method === 'GET' && runsMatch) {
        const limitParam = url.searchParams.get('limit')
        const limit = limitParam === null ? undefined : Number(limitParam)
        return jsonResponse({ runs: await backend.listRuns(decodeURIComponent(runsMatch[1]!), limit) })
      }
      const itemMatch = path.match(/^\/api\/cron\/jobs\/([^/]+)$/)
      if (itemMatch) {
        const id = decodeURIComponent(itemMatch[1]!)
        if (method === 'GET') return jsonResponse(await backend.getJob(id))
        if (method === 'PUT') return jsonResponse(await backend.updateJob(id, body as ScheduledJobInput))
        if (method === 'DELETE') {
          await backend.deleteJob(id)
          return jsonResponse({ ok: true })
        }
      }
      return jsonResponse({ error: `未匹配端点：${method} ${path}` }, 404)
    } catch (error) {
      const message = error instanceof Error ? error.message : '操作失败'
      return jsonResponse({ error: message }, 400)
    }
  })
  return { fetchMock }
}

runCronAdapterContract('createHttpCronAdapter', () => {
  const { fetchMock } = createFakeCronBackend()
  vi.stubGlobal('fetch', fetchMock)
  return createHttpCronAdapter()
})

afterEach(() => {
  vi.unstubAllGlobals()
  setUnauthorizedListener(() => {})
})

const sampleJob: ScheduledJob = {
  id: 'job/1',
  name: '日志清理',
  description: '清理过期日志',
  enabled: true,
  schedule: '0 3 * * *',
  payload: { mode: 'inline', runtime: 'bash', content: 'echo ok' },
  runAs: 'root',
  workingDir: '/tmp',
  timeoutSeconds: 60,
  overlapPolicy: 'skip',
  env: [{ key: 'API_TOKEN', value: null, secret: true, hasValue: true }],
  nextRunAt: '2026-12-29T03:00:00+08:00',
  lastRun: null,
  createdAt: '2026-12-28T00:00:00.000Z',
  updatedAt: '2026-12-28T00:00:00.000Z',
}

describe('cronHttpAdapter 传输与错误映射', () => {
  it('按 Go 路由规范发送请求体、查询参数、编码路径与 no-store 缓存策略', async () => {
    const fetchMock = vi.fn()
      .mockResolvedValueOnce(jsonResponse(sampleJob, 201))
      .mockResolvedValueOnce(jsonResponse({
        id: 'run/1',
        jobId: 'job/1',
        trigger: 'manual',
        status: 'running',
        startedAt: '2026-12-28T05:00:00.000Z',
        finishedAt: null,
        durationMs: null,
        exitCode: null,
        errorSummary: null,
        logBytes: 0,
        logTruncated: false,
      }, 202))
      .mockResolvedValueOnce(jsonResponse({ lines: ['ok'], next: 2, total: 2, truncated: false, status: 'running' }))
    vi.stubGlobal('fetch', fetchMock)

    const adapter = createHttpCronAdapter()
    const input = {
      name: '日志清理',
      description: '清理过期日志',
      enabled: true,
      schedule: '0 3 * * *',
      payload: { mode: 'inline' as const, runtime: 'bash' as const, content: 'echo ok' },
      runAs: 'root',
      workingDir: '/tmp',
      timeoutSeconds: 60,
      overlapPolicy: 'skip' as const,
      env: [{ key: 'API_TOKEN', value: 'secret-1', secret: true }],
      extraIgnored: 'should-not-be-sent',
    } as ScheduledJobInput & { extraIgnored: string }

    await adapter.createJob(input)
    await adapter.runNow('job/1', ' req-123 ')
    await adapter.readRunLogs('job/1', 'run/1', 128)

    expect(fetchMock.mock.calls[0]?.[0]).toBe('/api/cron/jobs')
    expect(fetchMock.mock.calls[0]?.[1]).toMatchObject({ method: 'POST', cache: 'no-store' })
    const sentCreate = JSON.parse(String(fetchMock.mock.calls[0]?.[1]?.body))
    expect(sentCreate).not.toHaveProperty('extraIgnored')
    expect(sentCreate).toEqual({
      name: '日志清理',
      description: '清理过期日志',
      enabled: true,
      schedule: '0 3 * * *',
      payload: { mode: 'inline', runtime: 'bash', content: 'echo ok' },
      runAs: 'root',
      workingDir: '/tmp',
      timeoutSeconds: 60,
      overlapPolicy: 'skip',
      env: [{ key: 'API_TOKEN', value: 'secret-1', secret: true }],
    })

    expect(fetchMock.mock.calls[1]?.[0]).toBe('/api/cron/jobs/job%2F1/run')
    expect(JSON.parse(String(fetchMock.mock.calls[1]?.[1]?.body))).toEqual({ requestId: ' req-123 ' })
    expect(fetchMock.mock.calls[2]?.[0]).toBe('/api/cron/jobs/job%2F1/runs/run%2F1/logs?offset=128')
  })

  it('401 上报全局会话失效并抛中文错误', async () => {
    const onUnauthorized = vi.fn()
    setUnauthorizedListener(onUnauthorized)
    vi.stubGlobal('fetch', vi.fn().mockResolvedValueOnce(jsonResponse({ error: '未登录' }, 401)))

    await expect(createHttpCronAdapter().listJobs()).rejects.toThrow('登录状态已失效，请重新登录')
    expect(onUnauthorized).toHaveBeenCalledTimes(1)
  })

  it('503 映射服务端不可用原因，非 JSON 错误体回退到 HTTP 状态文案', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn()
        .mockResolvedValueOnce(jsonResponse({ error: '定时任务服务仅在宿主机或 Linux 开发容器内可用' }, 503))
        .mockResolvedValueOnce(new Response('service unavailable', { status: 503 })),
    )
    const adapter = createHttpCronAdapter()
    await expect(adapter.listJobs()).rejects.toThrow('定时任务服务仅在宿主机或 Linux 开发容器内可用')
    await expect(adapter.listJobs()).rejects.toThrow('定时任务请求失败：HTTP 503')
  })

  it('拒绝服务端异常回显的敏感环境变量明文', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValueOnce(jsonResponse({
      ...sampleJob,
      env: [{ key: 'API_TOKEN', value: 'leaked-secret', secret: true, hasValue: true }],
    })))
    await expect(createHttpCronAdapter().getJob(sampleJob.id)).rejects.toThrow('敏感环境变量')
  })
})

describe('agentChatGovernance 解析 operation.cronPlan', () => {
  const baseApproval: AgentOperationApproval = {
    id: 'apr-1',
    runId: 'run-1',
    operationId: 'op-1',
    status: 'pending',
    createdAt: '2026-12-28T05:00:00.000Z',
    expiresAt: '2026-12-28T05:05:00.000Z',
    operation: {
      id: 'op-1',
      runId: 'run-1',
      taskId: 'task-1',
      modelRequestId: 'mr-1',
      callIndex: 0,
      modelCallId: 'mc-1',
      argumentsJson: '{}',
      capability: {
        name: 'cron_update',
        description: '修改定时任务',
        parameters: {},
        source: 'builtin',
        ref: { id: 'cron_update', revision: 1 },
        readOnly: false,
      },
      snapshotDigest: 'snap-1',
      workspaceRevision: 1,
      policy: 'approval-required',
      status: 'waiting-approval',
      callId: 'call-1',
      createdAt: '2026-12-28T05:00:00.000Z',
    },
  }

  it('正确解析完整 cronPlan 并兼容缺省旧审批', () => {
    const cronPlan: CronApprovalPlan = {
      action: 'update',
      jobId: 'job-1',
      jobName: '站点健康巡检',
      description: '观测业务状态',
      schedule: '*/15 * * * *',
      timezone: 'UTC',
      nextRuns: ['2026-12-28T05:15:00Z', '2026-12-28T05:30:00Z', '2026-12-28T05:45:00Z'],
      payloadMode: 'file',
      filePath: '/opt/scripts/check.py',
      interpreter: 'python3',
      args: ['--strict'],
      runAs: 'root',
      workingDir: '/opt/scripts',
      timeoutSeconds: 120,
      overlapPolicy: 'skip',
      enabled: true,
      env: [{ key: 'APP_ENV', value: 'prod' }],
      expectedUpdatedAt: '2026-12-28T04:00:00Z',
      diffs: [{ field: 'schedule', label: '调度规则', before: '*/30 * * * *', after: '*/15 * * * *' }],
      impact: '修改定时任务的调度频率',
      digest: 'sha256:abc123',
    }
    const parsed = parseApproval({
      ...baseApproval,
      operation: { ...baseApproval.operation, cronPlan },
    })
    expect(parsed.operation?.cronPlan).toEqual(cronPlan)
    expect(() => parseApproval({
      ...baseApproval, operation: { ...baseApproval.operation, cronPlan: { ...cronPlan, timezone: 8 } },
    })).toThrow()
    expect(parseApproval(baseApproval).operation).not.toHaveProperty('cronPlan')
  })

  it('拒绝缺少必填字段或枚举非法的 cronPlan', () => {
    expect(() => parseApproval({
      ...baseApproval,
      operation: { ...baseApproval.operation, cronPlan: { action: 'create', impact: '新增任务' } },
    })).toThrow('Agent 权限响应格式无效')

    expect(() => parseApproval({
      ...baseApproval,
      operation: {
        ...baseApproval.operation,
        cronPlan: { action: 'create', payloadMode: 'docker', impact: '新增任务', digest: 'd1' },
      },
    })).toThrow('Agent 权限响应格式无效')

    expect(() => parseApproval({
      ...baseApproval,
      operation: {
        ...baseApproval.operation,
        cronPlan: { action: 'update', diffs: [{ field: 'schedule', before: 'a' }], impact: '修改', digest: 'd1' },
      },
    })).toThrow('Agent 权限响应格式无效')

    expect(() => parseApproval({
      ...baseApproval,
      operation: {
        ...baseApproval.operation,
        cronPlan: { action: 'cron_create', env: [{ key: 'A', value: 1 }], impact: '创建', digest: 'd1' },
      },
    })).toThrow('Agent 权限响应格式无效')
  })
})

it('事件流首次连接、重连均核对快照，取消订阅后停止重试', async () => {
  vi.useFakeTimers()
  try {
    const connections: FakeStream[] = []
    class FakeStream {
      static CLOSED = 2
      readyState = 2
      onopen?: () => void
      onmessage?: (event: { data: string }) => void
      onerror?: () => void
      close = vi.fn()
      constructor(readonly url: string) { connections.push(this) }
    }
    vi.stubGlobal('EventSource', FakeStream)
    const change = vi.fn()
    const leave = createHttpCronAdapter().subscribeChanges(change)
    const first = connections[0]!
    expect(first.url).toBe('/api/cron/events')
    first.onopen!()
    first.onmessage!({ data: JSON.stringify({ jobId: 'job-1', kind: 'finished' }) })
    first.onerror!()
    await vi.advanceTimersByTimeAsync(5000)
    const second = connections[1]!
    second.onopen!()
    expect(change.mock.calls).toEqual([[], ['job-1'], []])
    second.onerror!()
    leave()
    await vi.advanceTimersByTimeAsync(5000)
    expect(second.close).toHaveBeenCalledOnce()
    expect(connections).toHaveLength(2)
  } finally {
    vi.useRealTimers()
    vi.unstubAllGlobals()
  }
})

it('触发请求区分明确拒绝与不确定的传输或响应错误', async () => {
  const send = vi.fn()
    .mockResolvedValueOnce(jsonResponse({ error: '有任务在运行' }, 409))
    .mockRejectedValueOnce(new Error('断线'))
    .mockResolvedValueOnce(jsonResponse({}, 202))
    .mockResolvedValueOnce(jsonResponse({}, 502))
  vi.stubGlobal('fetch', send)
  try {
    const adapter = createHttpCronAdapter()
    await expect(adapter.runNow('job', 'key')).rejects.toMatchObject({ status: 409 })
    for (const id of ['failed', 'invalid', 'gateway']) {
      await expect(adapter.runNow('job', id)).rejects.toMatchObject({ uncertain: true })
    }
    expect(send).toHaveBeenCalledTimes(4)
  } finally {
    vi.unstubAllGlobals()
  }
})

it('运行和日志只在未结算时接受布尔型待保存标记', () => {
  const run = { id: 'r', jobId: 'j', trigger: 'manual', status: 'running', resultPending: true,
    startedAt: '2026-12-28T05:00:00Z', finishedAt: null, durationMs: null, exitCode: null,
    errorSummary: null, logBytes: 0, logTruncated: false }
  const page = { lines: [], next: 0, total: 0, truncated: false, status: 'running', resultPending: true }
  expect(parseScheduledRun(run)).toEqual(run)
  expect(parseCronRunLogsPage(page)).toEqual(page)
  expect(() => parseScheduledRun({ ...run, resultPending: 'true' })).toThrow(/待保存/)
  expect(() => parseCronRunLogsPage({ ...page, status: 'cancelled' })).toThrow(/待保存/)
})
