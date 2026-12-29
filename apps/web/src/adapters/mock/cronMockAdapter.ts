import {
  CRON_OVERLAP_POLICIES,
  CRON_PAYLOAD_MODES,
  CRON_RUNTIMES,
  validateCronRequestId,
} from '@elysian/contracts'
import type {
  CronEnvPatch,
  CronPayload,
  CronPreviewReport,
  CronRunLogsPage,
  ScheduledJob,
  ScheduledJobInput,
  ScheduledJobListReport,
  ScheduledRun,
  ScheduledRunSummary,
} from '@elysian/contracts'
import type { CronAdapter } from '../../contracts/adapters'
import {
  MOCK_CRON_TIMEZONE,
  byteLength,
  computeNextMockRuns,
  createSeedCronJobs,
  createSeedCronLogs,
  createSeedCronRuns,
  encodeMockLog,
  maskMockEnv,
  parseMockCronExpression,
  type MockStoredEnv,
  type MockStoredJob,
  type MockStoredRun,
} from './cronData'

const ENV_KEY_PATTERN = /^[A-Za-z_][A-Za-z0-9_]*$/
const DEFAULT_LOG_WINDOW_BYTES = 64 * 1024
const encoder = new TextEncoder()

export type MockCronAdapterOptions = {
  now?: () => Date
  logWindowBytes?: number
}

function toSummary(run: MockStoredRun): ScheduledRunSummary {
  return {
    id: run.id,
    trigger: run.trigger,
    status: run.status,
    startedAt: run.startedAt,
    finishedAt: run.finishedAt,
    durationMs: run.durationMs,
    exitCode: run.exitCode,
    errorSummary: run.errorSummary,
  }
}

function cloneRun(run: MockStoredRun): ScheduledRun {
  return { ...run }
}

function clonePayload(payload: CronPayload): CronPayload {
  return {
    ...payload,
    ...(payload.args === undefined ? {} : { args: [...payload.args] }),
  }
}

function validatePayload(payload: CronPayload): CronPayload {
  if (!(CRON_PAYLOAD_MODES as readonly string[]).includes(payload.mode)) {
    throw new Error('执行模式仅支持 inline 或 file')
  }
  if (payload.mode === 'inline') {
    if (payload.filePath || payload.interpreter || (payload.args && payload.args.length > 0)) {
      throw new Error('内联模式不得同时设置 filePath、interpreter 或 args')
    }
    if (!payload.runtime || !(CRON_RUNTIMES as readonly string[]).includes(payload.runtime)) {
      throw new Error('内联模式运行环境仅支持 bash、sh、python3 或 node')
    }
    if (!payload.content || payload.content.trim().length === 0) {
      throw new Error('内联脚本内容不能为空')
    }
    if (payload.content.includes('\0')) throw new Error('内联脚本内容不能包含空字符')
    if (encoder.encode(payload.content).byteLength > 64 * 1024) {
      throw new Error('内联脚本内容不能超过 64 KiB')
    }
    return { mode: 'inline', runtime: payload.runtime, content: payload.content }
  }
  if (payload.runtime || payload.content) {
    throw new Error('文件模式不得同时设置 runtime 或 content')
  }
  if (!payload.filePath || !payload.filePath.startsWith('/')) {
    throw new Error('文件路径必须是绝对路径')
  }
  if (/[\0\r\n]/.test(payload.filePath)) throw new Error('文件路径不能包含换行或空字符')
  if ((payload.args?.length ?? 0) > 64) throw new Error('文件参数不能超过 64 项')
  for (const arg of payload.args ?? []) {
    if (encoder.encode(arg).byteLength > 4096) throw new Error('单个文件参数长度不能超过 4 KiB')
    if (arg.includes('\0')) throw new Error('文件参数不能包含空字符')
  }
  if (payload.interpreter && !(CRON_RUNTIMES as readonly string[]).includes(payload.interpreter)) {
    throw new Error('文件解释器仅支持 bash、sh、python3 或 node')
  }
  return {
    mode: 'file',
    filePath: payload.filePath,
    ...(payload.interpreter === undefined ? {} : { interpreter: payload.interpreter }),
    args: payload.args ? [...payload.args] : [],
  }
}

const PROTECTED_ENV_KEYS = new Set([
  'HOME', 'USER', 'LOGNAME', 'LD_PRELOAD', 'LD_LIBRARY_PATH', 'LD_AUDIT',
  'BASH_ENV', 'ENV', 'NODE_OPTIONS', 'PYTHONPATH', 'PYTHONSTARTUP',
])

function validateEnv(inputs: readonly CronEnvPatch[] | undefined, existing: MockStoredJob | undefined): MockStoredEnv[] {
  const existingSecrets = new Map<string, MockStoredEnv>()
  if (existing) {
    for (const item of existing.env) {
      if (item.secret) existingSecrets.set(item.key, item)
    }
  }
  const seen = new Set<string>()
  const handledSecrets = new Set<string>()
  const result: MockStoredEnv[] = []

  for (const item of inputs ?? []) {
    if (!ENV_KEY_PATTERN.test(item.key)) {
      throw new Error(`环境变量键名格式非法：${item.key}`)
    }
    if (seen.has(item.key)) {
      throw new Error(`环境变量键名重复：${item.key}`)
    }
    if (PROTECTED_ENV_KEYS.has(item.key)) throw new Error('禁止覆盖受保护的运行时环境变量：' + item.key)
    seen.add(item.key)

    const action = item.action
    if (action !== undefined && action !== 'keep' && action !== 'replace' && action !== 'remove') {
      throw new Error('敏感环境变量操作仅支持 keep、replace 或 remove')
    }
    const origSecret = existingSecrets.get(item.key)

    if (action === 'remove') {
      if (!existing) throw new Error('新建任务不支持 remove 环境变量操作')
      if (origSecret) handledSecrets.add(item.key)
      continue
    }
    if (action === 'keep') {
      if (!existing) throw new Error('新建任务不支持 keep 环境变量操作')
      if (!item.secret) throw new Error(`仅敏感环境变量支持 keep 操作：${item.key}`)
      if (!origSecret) throw new Error(`未找到可保留的敏感环境变量：${item.key}`)
      handledSecrets.add(item.key)
      result.push({ ...origSecret })
      continue
    }
    if (action === 'replace' && !existing) {
      throw new Error('新建任务不支持 replace 环境变量操作')
    }
    if (existing && origSecret && !item.secret) {
      throw new Error(`不可将敏感环境变量降级为普通变量，请明确指定 remove 或保留敏感标记：${item.key}`)
    }
    const value = item.value ?? ''
    if (value.includes('\0')) throw new Error('环境变量值不能包含空字符：' + item.key)
    if (item.secret) {
      if (!origSecret && action !== 'replace' && value.length === 0) throw new Error(`敏感环境变量值不能为空：${item.key}`)
      if (action === 'replace' && value.length === 0) throw new Error(`敏感环境变量替换值不能为空：${item.key}`)
      if (origSecret && action === undefined) {
        throw new Error(`更新敏感环境变量须明确指定 keep、replace 或 remove：${item.key}`)
      }
    }
    if (origSecret) handledSecrets.add(item.key)
    result.push({ key: item.key, value, secret: item.secret })
  }

  if (existing) {
    for (const item of existing.env) {
      if (item.secret && !handledSecrets.has(item.key)) {
        result.push({ ...item })
      }
    }
  }
  if (result.length > 50) throw new Error('环境变量数量不能超过 50 项')
  return result
}

function nextMonotonicTimestamp(prev: string, now: Date): string {
  const candidate = now.toISOString()
  if (candidate > prev) return candidate
  return new Date(Date.parse(prev) + 1).toISOString()
}

function readByteOffsetPage(lines: readonly string[], offset: number, windowBytes: number): { lines: string[]; next: number; total: number } {
  const bytes = encodeMockLog(lines)
  const total = bytes.byteLength
  if (offset >= total) return { lines: [], next: total, total }
  let next = Math.min(offset + windowBytes, total)
  // 若下一页从 UTF-8 延续字节开始，将整个字符留给下一页。
  while (next < total && next > offset && (bytes[next]! & 0xc0) === 0x80) next--
  const text = new TextDecoder('utf-8', { ignoreBOM: true }).decode(bytes.subarray(offset, next))
  return { lines: text.split(/(?<=\n)/), next, total }
}

/** 定时任务本地演示适配器：每个实例独立持有克隆种子状态，支持完整 CRUD、运行与偏移分页日志。 */
export class MockCronAdapter implements CronAdapter {
  private readonly listeners = new Set<(id?: string) => void>()

  subscribeChanges(onChange: (id?: string) => void) {
    this.listeners.add(onChange)
    return () => { this.listeners.delete(onChange) }
  }

  private changed(jobId: string) {
    this.listeners.forEach(listener => listener(jobId))
  }

  private jobs: MockStoredJob[]
  private runs: MockStoredRun[]
  private logs: Record<string, string[]>
  private readonly requests = new Map<string, { run?: MockStoredRun; expiresAt: number }>()
  private readonly completions = new Map<string, ReturnType<typeof setTimeout>>()
  private jobSeq = 1
  private runSeq = 1
  private readonly now: () => Date
  private readonly logWindowBytes: number

  constructor(options: MockCronAdapterOptions = {}) {
    this.now = options.now ?? (() => new Date())
    this.logWindowBytes = Math.max(4, options.logWindowBytes ?? DEFAULT_LOG_WINDOW_BYTES)
    this.jobs = createSeedCronJobs()
    this.logs = createSeedCronLogs()
    this.runs = createSeedCronRuns(this.logs)
  }

  private viewOf(job: MockStoredJob): ScheduledJob {
    const jobRuns = this.runs
      .filter((run) => run.jobId === job.id)
      .sort((a, b) => b.startedAt.localeCompare(a.startedAt))
    const latest = jobRuns[0] ?? null
    const nextRunAt = job.enabled ? computeNextMockRuns(job.schedule, this.now(), 1)[0] ?? null : null
    return {
      id: job.id,
      name: job.name,
      description: job.description,
      enabled: job.enabled,
      schedule: job.schedule,
      payload: clonePayload(job.payload),
      runAs: job.runAs,
      workingDir: job.workingDir,
      timeoutSeconds: job.timeoutSeconds,
      overlapPolicy: job.overlapPolicy,
      env: maskMockEnv(job.env),
      nextRunAt,
      activeRuns: jobRuns.filter(run => run.status === 'running').map(cloneRun),
      lastRun: latest ? toSummary(latest) : null,
      createdAt: job.createdAt,
      updatedAt: job.updatedAt,
    }
  }

  private requireJob(jobId: string): MockStoredJob {
    const job = this.jobs.find((item) => item.id === jobId)
    if (!job) throw new Error('定时任务不存在')
    return job
  }

  private requireRun(jobId: string, runId: string): MockStoredRun {
    const run = this.runs.find((item) => item.jobId === jobId && item.id === runId)
    if (!run) throw new Error('执行记录不存在')
    return run
  }

  private validateMutation(input: ScheduledJobInput, existing?: MockStoredJob): Omit<MockStoredJob, 'id' | 'createdAt' | 'updatedAt'> {
    const name = input.name.trim()
    if (!name) throw new Error('任务名称不能为空')
    if (Array.from(name).length > 80) throw new Error('任务名称不能超过 80 个字符')
    if (/[\0\r\n]/.test(name)) throw new Error('任务名称不能包含换行或空字符')
    const description = (input.description ?? '').trim()
    if (description.includes('\0')) throw new Error('任务备注不能包含空字符')
    if (Array.from(description).length > 500) throw new Error('任务备注不能超过 500 个字符')
    const parsedSchedule = parseMockCronExpression(input.schedule)
    computeNextMockRuns(parsedSchedule.expression, this.now(), 1)
    const payload = validatePayload(input.payload)
    const runAs = (input.runAs ?? 'root').trim() || 'root'
    if (/[\0\r\n \t]/.test(runAs)) throw new Error('执行账号名称非法')
    if (['ely-agent', 'elysian-sqlite', 'elysian-build'].includes(runAs)) throw new Error('禁止使用面板或系统专用账号执行定时任务')
    const workingDir = input.workingDir ?? ''
    if (/[\0\r\n]/.test(workingDir)) throw new Error('工作目录不能包含换行或空字符')
    if (workingDir && !workingDir.startsWith('/')) {
      throw new Error('工作目录必须是绝对路径')
    }
    const timeoutSeconds = input.timeoutSeconds ?? 600
    if (!Number.isInteger(timeoutSeconds) || timeoutSeconds < 5 || timeoutSeconds > 86400) {
      throw new Error('超时时间必须在 5–86400 秒之间')
    }
    const overlapPolicy = input.overlapPolicy ?? 'skip'
    if (!(CRON_OVERLAP_POLICIES as readonly string[]).includes(overlapPolicy)) {
      throw new Error('防重叠策略仅支持 skip 或 allow')
    }
    const env = validateEnv(input.env, existing)
    return {
      name,
      description,
      enabled: input.enabled,
      schedule: parsedSchedule.expression,
      payload,
      runAs,
      workingDir,
      timeoutSeconds,
      overlapPolicy,
      env,
    }
  }

  async listJobs(): Promise<ScheduledJobListReport> {
    return {
      serverNow: this.now().toISOString(),
      jobs: this.jobs.map((job) => this.viewOf(job)),
      timezone: MOCK_CRON_TIMEZONE,
    }
  }

  async getJob(jobId: string): Promise<ScheduledJob> {
    return this.viewOf(this.requireJob(jobId))
  }

  async createJob(input: ScheduledJobInput): Promise<ScheduledJob> {
    const normalized = this.validateMutation(input)
    const ts = this.now().toISOString()
    const created: MockStoredJob = {
      id: `cron-mock-job-${this.jobSeq++}`,
      ...normalized,
      createdAt: ts,
      updatedAt: ts,
    }
    const view = this.viewOf(created)
    this.jobs.push(created)
    this.changed(created.id)
    return view
  }

  async updateJob(jobId: string, input: ScheduledJobInput): Promise<ScheduledJob> {
    const existing = this.requireJob(jobId)
    if (input.expectedUpdatedAt && input.expectedUpdatedAt !== existing.updatedAt) {
      throw new Error('定时任务已被修改，请刷新后重试')
    }
    const normalized = this.validateMutation(input, existing)
    const updated: MockStoredJob = {
      ...existing,
      ...normalized,
      updatedAt: nextMonotonicTimestamp(existing.updatedAt, this.now()),
    }
    const view = this.viewOf(updated)
    this.jobs = this.jobs.map((item) => (item.id === jobId ? updated : item))
    this.changed(jobId)
    return view
  }

  async setEnabled(jobId: string, enabled: boolean): Promise<ScheduledJob> {
    const existing = this.requireJob(jobId)
    const updated: MockStoredJob = {
      ...existing,
      enabled,
      updatedAt: nextMonotonicTimestamp(existing.updatedAt, this.now()),
    }
    const view = this.viewOf(updated)
    this.jobs = this.jobs.map((item) => (item.id === jobId ? updated : item))
    this.changed(jobId)
    return view
  }

  async deleteJob(jobId: string): Promise<void> {
    this.requireJob(jobId)
    if (this.runs.some((run) => run.jobId === jobId && run.status === 'running')) {
      throw new Error('该任务正在运行中，请先停止后再删除')
    }
    this.jobs = this.jobs.filter((job) => job.id !== jobId)
    const removed = new Set(this.runs.filter(run => run.jobId === jobId).map(run => run.id))
    for (const id of removed) delete this.logs[id]
    for (const request of this.requests.values()) {
      if (request.run?.jobId === jobId) delete request.run
    }
    this.runs = this.runs.filter((run) => run.jobId !== jobId)
    this.changed(jobId)
  }

  async previewSchedule(expression: string): Promise<CronPreviewReport> {
    const parsed = parseMockCronExpression(expression)
    return {
      expression: parsed.expression,
      timezone: MOCK_CRON_TIMEZONE,
      nextRuns: computeNextMockRuns(parsed.expression, this.now(), 3),
    }
  }

  async lookupRun(jobId: string, requestId: string) {
    validateCronRequestId(requestId)
    this.requireJob(jobId)
    const request = this.requests.get(requestId)
    if (!request || request.expiresAt <= this.now().getTime()) return null
    const run = request.run
    if (run?.jobId !== jobId) throw new Error('请求标识已用于其他定时任务')
    return cloneRun(run)
  }

  async runNow(jobId: string, requestId?: string): Promise<ScheduledRun> {
    validateCronRequestId(requestId)
    const job = this.requireJob(jobId)
    const now = this.now()
    if (requestId !== undefined) {
      for (const [id, request] of this.requests) {
        if (request.expiresAt <= now.getTime()) this.requests.delete(id)
      }
      const request = this.requests.get(requestId)
      if (request) {
        const run = request.run
        if (run?.jobId !== jobId) throw new Error('请求标识已用于其他定时任务')
        return cloneRun(run)
      }
    }
    if (job.overlapPolicy === 'skip' && this.runs.some((run) => run.jobId === jobId && run.status === 'running')) {
      throw new Error('该任务前一次执行尚未结束，请先停止或等待完成后重试')
    }
    const runId = `cron-mock-run-${this.runSeq++}`
    const startedAt = now.toISOString()
    const lines = [
      `[${startedAt}] 演示任务「${job.name}」已手动启动`,
      `[${startedAt}] 执行账号：${job.runAs}，模式：${job.payload.mode}`,
    ]
    this.logs[runId] = lines
    const run: MockStoredRun = {
      id: runId,
      jobId,
      trigger: 'manual',
      status: 'running',
      startedAt,
      finishedAt: null,
      durationMs: null,
      exitCode: null,
      errorSummary: null,
      logBytes: byteLength(lines),
      logTruncated: false,
    }
    if (requestId !== undefined) this.requests.set(requestId, { run, expiresAt: now.getTime() + 86400000 })
    this.runs.unshift(run)
    this.completions.set(runId, setTimeout(() => this.finish(run, 'succeeded'), 3000))
    this.changed(jobId)
    return cloneRun(run)
  }

  async listRuns(jobId: string, limit = 20): Promise<readonly ScheduledRun[]> {
    this.requireJob(jobId)
    if (!Number.isInteger(limit) || limit <= 0) {
      throw new Error('limit 参数必须是大于 0 的整数')
    }
    return this.runs
      .filter((run) => run.jobId === jobId)
      .sort((a, b) => b.startedAt.localeCompare(a.startedAt))
      .slice(0, Math.min(limit, 50))
      .map(cloneRun)
  }

  async readRunLogs(jobId: string, runId: string, offset = 0): Promise<CronRunLogsPage> {
    if (!Number.isInteger(offset) || offset < 0) {
      throw new Error('offset 参数必须是大于等于 0 的整数')
    }
    const run = this.requireRun(jobId, runId)
    const lines = this.logs[runId] ?? []
    const page = readByteOffsetPage(lines, offset, this.logWindowBytes)
    return {
      lines: page.lines,
      next: page.next,
      total: page.total,
      truncated: run.logTruncated,
      status: run.status,
    }
  }

  async cancelRun(jobId: string, runId: string): Promise<ScheduledRun> {
    const run = this.requireRun(jobId, runId)
    if (run.status !== 'running') {
      throw new Error('该执行记录已结束，无法中止')
    }
    const accepted = cloneRun(run)
    queueMicrotask(() => this.finish(run, 'cancelled'))
    return accepted
  }

  private finish(run: MockStoredRun, status: 'cancelled' | 'succeeded') {
    if (run.status !== 'running') return
    const { id: runId, jobId } = run
    clearTimeout(this.completions.get(runId))
    this.completions.delete(runId)
    const finishedAt = this.now().toISOString()
    run.status = status
    run.exitCode = status === 'succeeded' ? 0 : null
    run.finishedAt = finishedAt
    run.durationMs = Math.max(0, Date.parse(finishedAt) - Date.parse(run.startedAt))
    run.errorSummary = status === 'cancelled' ? '已由用户中止' : null
    const lines = this.logs[runId] ?? []
    lines.push(`[${finishedAt}] ${status === 'cancelled' ? '收到中止信号，演示执行已取消' : '演示执行成功'}`)
    this.logs[runId] = lines
    run.logBytes = byteLength(lines)
    // 保留窗口外仍在运行的记录；请求表单独持有有效回执，裁剪不影响核实。
    let count = 0
    this.runs = this.runs.filter(item => {
      if (item.jobId !== jobId || ++count <= 50 || item.status === 'running') return true
      delete this.logs[item.id]
      return false
    })
    this.changed(jobId)
  }
}
