/*
 * 定时任务域契约：由面板内建 Go 调度器按 5 段 Vixie Cron 规则周期执行的命令、
 * 脚本与代码任务。本模块保持零运行时依赖，只放类型、枚举、纯常量表与纯函数。
 */

/** 内联脚本或文件可选解释器的运行环境。 */
export type CronRuntime = 'bash' | 'sh' | 'python3' | 'node'

export const CRON_RUNTIMES = [
  'bash',
  'sh',
  'python3',
  'node',
] as const satisfies readonly CronRuntime[]

export const CRON_RUNTIME_LABELS: Record<CronRuntime, string> = {
  bash: 'Bash',
  sh: 'sh',
  python3: 'Python 3',
  node: 'Node.js',
}

/** 任务执行载体模式：内联命令/代码与宿主机文件二选一。 */
export type CronPayloadMode = 'inline' | 'file'

export const CRON_PAYLOAD_MODES = [
  'inline',
  'file',
] as const satisfies readonly CronPayloadMode[]

export const CRON_PAYLOAD_MODE_LABELS: Record<CronPayloadMode, string> = {
  inline: '内联命令/代码',
  file: '宿主机文件',
}

/** 上一次执行尚未结束时的防重叠策略。 */
export type CronOverlapPolicy = 'skip' | 'allow'

export const CRON_OVERLAP_POLICIES = [
  'skip',
  'allow',
] as const satisfies readonly CronOverlapPolicy[]

export const CRON_OVERLAP_POLICY_LABELS: Record<CronOverlapPolicy, string> = {
  skip: '跳过本次',
  allow: '允许并发',
}

/** 执行记录触发来源。 */
export type CronRunTrigger = 'scheduled' | 'manual' | 'agent'

export const CRON_RUN_TRIGGERS = [
  'scheduled',
  'manual',
  'agent',
] as const satisfies readonly CronRunTrigger[]

export const CRON_RUN_TRIGGER_LABELS: Record<CronRunTrigger, string> = {
  scheduled: '定时触发',
  manual: '手动触发',
  agent: 'Ely 触发',
}

/** 执行记录状态。 */
export type CronRunStatus =
  | 'running'
  | 'succeeded'
  | 'failed'
  | 'timed_out'
  | 'cancelled'
  | 'skipped'
  | 'interrupted'

export const CRON_RUN_STATUSES = [
  'running',
  'succeeded',
  'failed',
  'timed_out',
  'cancelled',
  'skipped',
  'interrupted',
] as const satisfies readonly CronRunStatus[]

export const CRON_RUN_STATUS_LABELS: Record<CronRunStatus, string> = {
  running: '运行中',
  succeeded: '成功',
  failed: '失败',
  timed_out: '已超时',
  cancelled: '已取消',
  skipped: '已跳过',
  interrupted: '已中断',
}

/** 编辑任务时敏感环境变量的显式更新语义。 */
export type CronEnvAction = 'keep' | 'replace' | 'remove'

/** 定时任务执行载荷；inline 与 file 字段互斥。 */
export type CronPayload = {
  mode: CronPayloadMode
  runtime?: CronRuntime
  content?: string
  filePath?: string
  interpreter?: CronRuntime | ''
  args?: readonly string[]
}

/** 查询响应中的环境变量视图；secret 为 true 时 value 恒为 null，不回显密文。 */
export type CronEnvView = {
  key: string
  value: string | null
  secret: boolean
  hasValue: boolean
}

/** 新建或更新任务时提交的环境变量补丁。 */
export type CronEnvPatch = {
  key: string
  value?: string
  secret: boolean
  action?: CronEnvAction
}

/** 任务列表展示用的最近一次执行记录摘要。 */
export type ScheduledRunSummary = {
  id: string
  trigger: CronRunTrigger
  /** 进程组已退出，终态尚未确认落库。 */
  resultPending?: boolean
  status: CronRunStatus
  startedAt: string
  finishedAt: string | null
  durationMs: number | null
  exitCode: number | null
  errorSummary: string | null
}

/** 定时任务单次执行记录。 */
export type ScheduledRun = {
  id: string
  jobId: string
  trigger: CronRunTrigger
  /** 进程组已退出，终态尚未确认落库。 */
  resultPending?: boolean
  status: CronRunStatus
  startedAt: string
  finishedAt: string | null
  durationMs: number | null
  exitCode: number | null
  errorSummary: string | null
  logBytes: number
  logTruncated: boolean
}

/** 定时任务视图模型。 */
export type ScheduledJob = {
  id: string
  name: string
  description: string
  enabled: boolean
  schedule: string
  payload: CronPayload
  runAs: string
  workingDir: string
  timeoutSeconds: number
  overlapPolicy: CronOverlapPolicy
  env: readonly CronEnvView[]
  nextRunAt: string | null
  lastRun: ScheduledRunSummary | null
  /** 全部运行中或结果待保存的执行，独立于最近一条及历史窗口。 */
  activeRuns?: readonly ScheduledRun[]
  createdAt: string
  updatedAt: string
}

/** 任务列表响应。 */
export type ScheduledJobListReport = {
  serverNow?: string
  jobs: readonly ScheduledJob[]
  timezone: string
}

export function unsettledCronRuns(job: ScheduledJob): readonly ScheduledRunSummary[] {
  return job.activeRuns ?? (job.lastRun?.status === 'running' ? [job.lastRun] : [])
}

export function activeCronRuns(job: ScheduledJob): readonly ScheduledRunSummary[] {
  return unsettledCronRuns(job).filter(run => !run.resultPending)
}

export function hasPendingCronResult(job: ScheduledJob): boolean {
  return unsettledCronRuns(job).some(run => run.resultPending)
}

export function cronRunStatusLabel(run: Pick<ScheduledRunSummary, 'status' | 'resultPending'>): string {
  return run.resultPending ? '结果待保存' : CRON_RUN_STATUS_LABELS[run.status]
}

/** 新建或更新定时任务的请求输入。 */
export type ScheduledJobInput = {
  name: string
  description?: string
  enabled: boolean
  schedule: string
  payload: CronPayload
  runAs?: string
  workingDir?: string
  timeoutSeconds?: number
  overlapPolicy?: CronOverlapPolicy
  env?: readonly CronEnvPatch[]
  expectedUpdatedAt?: string
}

/** Cron 规则实时预览响应。 */
export type CronPreviewReport = {
  expression: string
  timezone: string
  nextRuns: readonly string[]
}

/** 显式执行标识按原文去重，保留首尾空白。仅省略字段时使用入口提供的缺省身份。 */
export function validateCronRequestId(requestId?: string): void {
  if (requestId === undefined) return
  if (typeof requestId !== 'string' || /^\p{White_Space}*$/u.test(requestId)
    || /[\0\r\n]/.test(requestId) || new TextEncoder().encode(requestId).byteLength > 128) {
    throw new Error('请求标识格式非法')
  }
}

/** 执行日志按原始字节分页。lines 保留换行符，允许半行跨页，直接拼接并以 next 续读。 */
export type CronRunLogsPage = {
  lines: readonly string[]
  next: number
  total: number
  truncated: boolean
  /** 进程组已退出，终态尚未确认落库。 */
  resultPending?: boolean
  status: CronRunStatus
}

/** cron_update 审批计划中的单字段变更前后对比。 */
export type CronPlanDiff = {
  field: string
  label?: string
  before: string
  after: string
}

/** 审批计划中的非敏感环境变量条目。 */
export type CronPlanEnv = {
  key: string
  value: string
}

/** 冻结在 AgentOperation 上的定时任务审批计划，与 Go contract.CronPlan 字段逐字对齐。 */
export type CronApprovalPlan = {
  action: string
  jobId?: string
  jobName?: string
  description?: string
  schedule?: string
  timezone?: string
  nextRuns?: readonly string[]
  payloadMode?: CronPayloadMode
  runtime?: CronRuntime
  content?: string
  filePath?: string
  interpreter?: CronRuntime | ''
  args?: readonly string[]
  runAs?: string
  workingDir?: string
  timeoutSeconds?: number
  overlapPolicy?: CronOverlapPolicy
  enabled?: boolean
  env?: readonly CronPlanEnv[]
  runId?: string
  expectedUpdatedAt?: string
  diffs?: readonly CronPlanDiff[]
  impact: string
  digest: string
}

/** 常用周期快捷配置。 */
export type CronPreset =
  | { kind: 'everyMinutes'; interval: number }
  | { kind: 'hourly'; minute: number }
  | { kind: 'daily'; hour: number; minute: number }
  | { kind: 'weekly'; weekday: number; hour: number; minute: number }
  | { kind: 'monthly'; day: number; hour: number; minute: number }

function assertIntInRange(value: number, min: number, max: number, label: string): number {
  if (!Number.isInteger(value) || value < min || value > max) {
    throw new RangeError(`${label}必须是 ${min}–${max} 之间的整数`)
  }
  return value
}

/** 将常用周期配置拼装为标准 5 段 Vixie Cron 表达式，越界或非整数抛出 RangeError。 */
export function buildPresetCronExpression(preset: CronPreset): string {
  switch (preset.kind) {
    case 'everyMinutes': {
      const interval = assertIntInRange(preset.interval, 1, 59, '分钟间隔')
      return `*/${interval} * * * *`
    }
    case 'hourly': {
      const minute = assertIntInRange(preset.minute, 0, 59, '分钟')
      return `${minute} * * * *`
    }
    case 'daily': {
      const hour = assertIntInRange(preset.hour, 0, 23, '小时')
      const minute = assertIntInRange(preset.minute, 0, 59, '分钟')
      return `${minute} ${hour} * * *`
    }
    case 'weekly': {
      const weekday = assertIntInRange(preset.weekday, 0, 6, '星期')
      const hour = assertIntInRange(preset.hour, 0, 23, '小时')
      const minute = assertIntInRange(preset.minute, 0, 59, '分钟')
      return `${minute} ${hour} * * ${weekday}`
    }
    case 'monthly': {
      const day = assertIntInRange(preset.day, 1, 31, '日期')
      const hour = assertIntInRange(preset.hour, 0, 23, '小时')
      const minute = assertIntInRange(preset.minute, 0, 59, '分钟')
      return `${minute} ${hour} ${day} * *`
    }
  }
}
