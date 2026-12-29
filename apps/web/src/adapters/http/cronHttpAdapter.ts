import {
  CRON_OVERLAP_POLICIES,
  CRON_PAYLOAD_MODES,
  CRON_RUNTIMES,
  CRON_RUN_STATUSES,
  CRON_RUN_TRIGGERS,
  validateCronRequestId,
} from '@elysian/contracts'
import type {
  CronEnvView,
  CronOverlapPolicy,
  CronPayload,
  CronPayloadMode,
  CronPreviewReport,
  CronRunLogsPage,
  CronRunStatus,
  CronRunTrigger,
  CronRuntime,
  ScheduledJob,
  ScheduledJobInput,
  ScheduledJobListReport,
  ScheduledRun,
  ScheduledRunSummary,
} from '@elysian/contracts'
import type { CronAdapter } from '../../contracts/adapters'
import { createDomainJsonClient } from './domainJson'

/*
 * 浏览器侧同源定时任务适配器（/api/cron）。与 Go 后端 internal/cron/router.go
 * 逐字段对齐：严控写请求体避免触发 DisallowUnknownFields，并在响应解析边界
 * 拦截任何误回显的敏感环境变量明文。
 */

function asObject(value: unknown, message: string): Record<string, unknown> {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new Error(message)
  }
  return value as Record<string, unknown>
}

function asString(value: unknown, message: string): string {
  if (typeof value !== 'string') throw new Error(message)
  return value
}

function asNonEmptyString(value: unknown, message: string): string {
  if (typeof value !== 'string' || value.length === 0) throw new Error(message)
  return value
}

function asStringOrNull(value: unknown, message: string): string | null {
  if (value === null) return null
  if (typeof value !== 'string') throw new Error(message)
  return value
}

function asNonNegativeInt(value: unknown, message: string): number {
  if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < 0) {
    throw new Error(message)
  }
  return value
}

function asNumberOrNull(value: unknown, message: string): number | null {
  if (value === null) return null
  if (typeof value !== 'number' || !Number.isFinite(value)) throw new Error(message)
  return value
}

function asIntOrNull(value: unknown, message: string): number | null {
  if (value === null) return null
  if (typeof value !== 'number' || !Number.isSafeInteger(value)) throw new Error(message)
  return value
}

function asBoolean(value: unknown, message: string): boolean {
  if (typeof value !== 'boolean') throw new Error(message)
  return value
}

function oneOf<T extends string>(value: unknown, allowed: readonly T[], message: string): T {
  if (typeof value !== 'string' || !allowed.includes(value as T)) throw new Error(message)
  return value as T
}

function asStringArray(value: unknown, message: string): readonly string[] {
  if (!Array.isArray(value) || !value.every((item) => typeof item === 'string')) {
    throw new Error(message)
  }
  return value
}

export function parseCronPayload(value: unknown): CronPayload {
  const row = asObject(value, '定时任务载荷响应无效')
  const mode = oneOf<CronPayloadMode>(row.mode, CRON_PAYLOAD_MODES, '定时任务执行模式响应无效')
  const payload: CronPayload = { mode }
  if (row.runtime !== undefined) {
    payload.runtime = oneOf<CronRuntime>(row.runtime, CRON_RUNTIMES, '定时任务运行环境响应无效')
  }
  if (row.content !== undefined) {
    payload.content = asString(row.content, '定时任务脚本内容响应无效')
  }
  if (row.filePath !== undefined) {
    payload.filePath = asString(row.filePath, '定时任务文件路径响应无效')
  }
  if (row.interpreter !== undefined) {
    const interpreter = asString(row.interpreter, '定时任务解释器响应无效')
    if (interpreter !== '' && !(CRON_RUNTIMES as readonly string[]).includes(interpreter)) {
      throw new Error('定时任务解释器响应无效')
    }
    payload.interpreter = interpreter as CronRuntime | ''
  }
  if (row.args !== undefined) {
    payload.args = asStringArray(row.args, '定时任务文件参数响应无效')
  }
  return payload
}

export function parseCronEnvView(value: unknown): CronEnvView {
  const row = asObject(value, '定时任务环境变量响应无效')
  const secret = asBoolean(row.secret, '定时任务敏感标记响应无效')
  const envValue = asStringOrNull(row.value, '定时任务环境变量值响应无效')
  if (secret && envValue !== null) {
    throw new Error('定时任务响应包含非法敏感环境变量明文')
  }
  return {
    key: asNonEmptyString(row.key, '定时任务环境变量键名响应无效'),
    value: envValue,
    secret,
    hasValue: asBoolean(row.hasValue, '定时任务环境变量状态响应无效'),
  }
}

function parsePendingResult(row: Record<string, unknown>) {
  if (row.resultPending === undefined) return {}
  const resultPending = asBoolean(row.resultPending, '定时任务结果待保存标记无效')
  if (resultPending && row.status !== 'running') throw new Error('定时任务结果待保存状态无效')
  return { resultPending }
}

export function parseScheduledRunSummary(value: unknown): ScheduledRunSummary {
  const row = asObject(value, '定时任务执行摘要响应无效')
  return {
    id: asNonEmptyString(row.id, '定时任务执行标识响应无效'),
    trigger: oneOf<CronRunTrigger>(row.trigger, CRON_RUN_TRIGGERS, '定时任务触发来源响应无效'),
    ...parsePendingResult(row),
    status: oneOf<CronRunStatus>(row.status, CRON_RUN_STATUSES, '定时任务执行状态响应无效'),
    startedAt: asString(row.startedAt, '定时任务开始时间响应无效'),
    finishedAt: asStringOrNull(row.finishedAt, '定时任务结束时间响应无效'),
    durationMs: asNumberOrNull(row.durationMs, '定时任务执行耗时响应无效'),
    exitCode: asIntOrNull(row.exitCode, '定时任务退出码响应无效'),
    errorSummary: asStringOrNull(row.errorSummary, '定时任务错误摘要响应无效'),
  }
}

export function parseScheduledRun(value: unknown): ScheduledRun {
  const row = asObject(value, '定时任务执行记录响应无效')
  return {
    ...parseScheduledRunSummary(row),
    jobId: asNonEmptyString(row.jobId, '定时任务关联标识响应无效'),
    logBytes: asNonNegativeInt(row.logBytes, '定时任务日志大小响应无效'),
    logTruncated: asBoolean(row.logTruncated, '定时任务日志截断标记响应无效'),
  }
}

export function parseScheduledJob(value: unknown): ScheduledJob {
  const row = asObject(value, '定时任务响应无效')
  if (!Array.isArray(row.env)) {
    throw new Error('定时任务环境变量列表响应无效')
  }
  return {
    id: asNonEmptyString(row.id, '定时任务标识响应无效'),
    name: asString(row.name, '定时任务名称响应无效'),
    description: asString(row.description, '定时任务描述响应无效'),
    enabled: asBoolean(row.enabled, '定时任务启停状态响应无效'),
    schedule: asString(row.schedule, '定时任务调度规则响应无效'),
    payload: parseCronPayload(row.payload),
    runAs: asString(row.runAs, '定时任务执行账号响应无效'),
    workingDir: asString(row.workingDir, '定时任务工作目录响应无效'),
    timeoutSeconds: asNonNegativeInt(row.timeoutSeconds, '定时任务超时配置响应无效'),
    overlapPolicy: oneOf<CronOverlapPolicy>(row.overlapPolicy, CRON_OVERLAP_POLICIES, '定时任务防重叠策略响应无效'),
    env: row.env.map(parseCronEnvView),
    nextRunAt: asStringOrNull(row.nextRunAt, '定时任务下次运行时间响应无效'),
    ...(row.activeRuns === undefined ? {} : { activeRuns: parseScheduledRunsList({ runs: row.activeRuns }) }),
    lastRun: row.lastRun === null ? null : parseScheduledRunSummary(row.lastRun),
    createdAt: asString(row.createdAt, '定时任务创建时间响应无效'),
    updatedAt: asString(row.updatedAt, '定时任务更新时间响应无效'),
  }
}

export function parseScheduledJobListReport(body: unknown): ScheduledJobListReport {
  const row = asObject(body, '定时任务列表响应无效')
  if (!Array.isArray(row.jobs)) {
    throw new Error('定时任务列表响应无效：jobs 应为数组')
  }
  return {
    jobs: row.jobs.map(parseScheduledJob),
    ...(row.serverNow === undefined ? {} : { serverNow: asString(row.serverNow, '调度时间响应无效') }),
    timezone: asString(row.timezone, '定时任务时区响应无效'),
  }
}

export function parseCronPreviewReport(body: unknown): CronPreviewReport {
  const row = asObject(body, '调度规则预览响应无效')
  return {
    expression: asString(row.expression, '调度规则预览表达式无效'),
    timezone: asString(row.timezone, '调度规则预览时区无效'),
    nextRuns: asStringArray(row.nextRuns, '调度规则预览时间列表无效'),
  }
}

export function parseScheduledRunsList(body: unknown): readonly ScheduledRun[] {
  const row = asObject(body, '定时任务执行历史响应无效')
  if (!Array.isArray(row.runs)) {
    throw new Error('定时任务执行历史响应无效：runs 应为数组')
  }
  return row.runs.map(parseScheduledRun)
}

export function parseCronRunLogsPage(body: unknown): CronRunLogsPage {
  const row = asObject(body, '定时任务执行日志响应无效')
  return {
    lines: asStringArray(row.lines, '定时任务执行日志行无效'),
    next: asNonNegativeInt(row.next, '定时任务执行日志游标无效'),
    total: asNonNegativeInt(row.total, '定时任务执行日志总字节无效'),
    truncated: asBoolean(row.truncated, '定时任务执行日志截断标记无效'),
    ...parsePendingResult(row),
    status: oneOf<CronRunStatus>(row.status, CRON_RUN_STATUSES, '定时任务执行日志状态无效'),
  }
}

function buildJobRequestBody(input: ScheduledJobInput): Record<string, unknown> {
  const body: Record<string, unknown> = {
    name: input.name,
    enabled: input.enabled,
    schedule: input.schedule,
    payload: {
      mode: input.payload.mode,
      ...(input.payload.runtime === undefined ? {} : { runtime: input.payload.runtime }),
      ...(input.payload.content === undefined ? {} : { content: input.payload.content }),
      ...(input.payload.filePath === undefined ? {} : { filePath: input.payload.filePath }),
      ...(input.payload.interpreter === undefined ? {} : { interpreter: input.payload.interpreter }),
      ...(input.payload.args === undefined ? {} : { args: [...input.payload.args] }),
    },
  }
  if (input.description !== undefined) body.description = input.description
  if (input.runAs !== undefined) body.runAs = input.runAs
  if (input.workingDir !== undefined) body.workingDir = input.workingDir
  if (input.timeoutSeconds !== undefined) body.timeoutSeconds = input.timeoutSeconds
  if (input.overlapPolicy !== undefined) body.overlapPolicy = input.overlapPolicy
  if (input.expectedUpdatedAt !== undefined) body.expectedUpdatedAt = input.expectedUpdatedAt
  if (input.env !== undefined) {
    body.env = input.env.map((item) => ({
      key: item.key,
      secret: item.secret,
      ...(item.value === undefined ? {} : { value: item.value }),
      ...(item.action === undefined ? {} : { action: item.action }),
    }))
  }
  return body
}

const { requestJson: requestDomainJson, requestNoContent: requestDomainNoContent } = createDomainJsonClient('定时任务', {
  formatError: (error) => (typeof error === 'string' && error.trim().length > 0 ? error : null),
})

export function createHttpCronAdapter(baseUrl = '/api/cron'): CronAdapter {
  const requestJson = (path: string, init?: RequestInit): Promise<unknown> =>
    requestDomainJson(`${baseUrl}${path}`, { ...init, cache: 'no-store' })

  const sendJson = (path: string, method: string, payload?: Record<string, unknown>, signal?: AbortSignal): Promise<unknown> =>
    requestJson(path, {
      method,
      headers: { 'content-type': 'application/json' },
      ...(payload === undefined ? {} : { body: JSON.stringify(payload) }),
      ...(signal === undefined ? {} : { signal }),
    })

  async function requestRun(path: string, payload?: Record<string, unknown>) {
    try {
      return parseScheduledRun(await sendJson(path, 'POST', payload))
    } catch (error) {
      const status = error instanceof Error && 'status' in error ? Number(error.status) : 0
      if (status >= 400 && status < 500 && status !== 408) throw error
      throw Object.assign(new Error('操作结果尚未确认，请核实原执行'), { uncertain: true })
    }
  }

  return {
    subscribeChanges(onChange) {
      if (typeof EventSource === 'undefined') return () => {}
      let source: EventSource
      let retry: ReturnType<typeof setTimeout> | undefined
      const connect = () => {
        source = new EventSource(`${baseUrl}/events`)
        source.onopen = () => onChange()
        source.onmessage = ({ data }) => {
          let jobId: unknown
          try { jobId = JSON.parse(data).jobId } catch { /* 无法定位时核对完整快照 */ }
          onChange(typeof jobId === 'string' ? jobId : undefined)
        }
        source.onerror = () => {
          if (source.readyState === EventSource.CLOSED) retry = setTimeout(connect, 5000)
        }
      }
      connect()
      return () => {
        clearTimeout(retry)
        source.onopen = source.onmessage = source.onerror = null
        source.close()
      }
    },

    async listJobs(signal) {
      return parseScheduledJobListReport(await requestJson('/jobs', { signal }))
    },

    async getJob(jobId, signal) {
      return parseScheduledJob(await requestJson(`/jobs/${encodeURIComponent(jobId)}`, { signal }))
    },

    async createJob(input) {
      return parseScheduledJob(await sendJson('/jobs', 'POST', buildJobRequestBody(input)))
    },

    async updateJob(jobId, input) {
      return parseScheduledJob(
        await sendJson(`/jobs/${encodeURIComponent(jobId)}`, 'PUT', buildJobRequestBody(input)),
      )
    },

    async setEnabled(jobId, enabled) {
      return parseScheduledJob(
        await sendJson(`/jobs/${encodeURIComponent(jobId)}/enabled`, 'PATCH', { enabled }),
      )
    },

    async deleteJob(jobId) {
      await requestDomainNoContent(`${baseUrl}/jobs/${encodeURIComponent(jobId)}`, {
        method: 'DELETE',
        cache: 'no-store',
      })
    },

    async previewSchedule(expression, signal) {
      return parseCronPreviewReport(await sendJson('/preview', 'POST', { expression }, signal))
    },

    async runNow(jobId, requestId) {
      validateCronRequestId(requestId)
      const payload = requestId === undefined ? {} : { requestId }
      return requestRun(`/jobs/${encodeURIComponent(jobId)}/run`, payload)
    },

    async lookupRun(jobId, requestId) {
      validateCronRequestId(requestId)
      const body = asObject(await requestJson(
        `/jobs/${encodeURIComponent(jobId)}/run-request?requestId=${encodeURIComponent(requestId)}`,
      ), '核实执行响应无效')
      if (body.run === null) return null
      const run = parseScheduledRun(body.run)
      if (run.jobId !== jobId) throw new Error('执行记录与定时任务不符')
      return run
    },

    async listRuns(jobId, limit, signal) {
      const query = limit === undefined ? '' : `?limit=${encodeURIComponent(String(limit))}`
      return parseScheduledRunsList(await requestJson(`/jobs/${encodeURIComponent(jobId)}/runs${query}`, { signal }))
    },

    async readRunLogs(jobId, runId, offset, signal) {
      const query = offset === undefined ? '' : `?offset=${encodeURIComponent(String(offset))}`
      return parseCronRunLogsPage(
        await requestJson(
          `/jobs/${encodeURIComponent(jobId)}/runs/${encodeURIComponent(runId)}/logs${query}`,
          { signal },
        ),
      )
    },

    async cancelRun(jobId, runId) {
      return requestRun(`/jobs/${encodeURIComponent(jobId)}/runs/${encodeURIComponent(runId)}/cancel`)
    },
  }
}
