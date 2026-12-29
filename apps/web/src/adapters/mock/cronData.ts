import type { CronEnvView, CronPayload, ScheduledRun } from '@elysian/contracts'

/*
 * 定时任务演示模式的固定种子数据与纯 5 段 Vixie Cron 调度计算。
 * 所有时间与标识均为确定性夹具；敏感变量明文只保存在适配器内部，永不出现在视图模型中。
 */

const mockOffsetHours = 8
export const MOCK_CRON_TIMEZONE = `+${String(mockOffsetHours).padStart(2, '0')}:00`
const MOCK_OFFSET_MS = mockOffsetHours * 60 * 60 * 1000

export type MockStoredEnv = {
  key: string
  value: string
  secret: boolean
}

export type MockStoredJob = {
  id: string
  name: string
  description: string
  enabled: boolean
  schedule: string
  payload: CronPayload
  runAs: string
  workingDir: string
  timeoutSeconds: number
  overlapPolicy: 'skip' | 'allow'
  env: MockStoredEnv[]
  createdAt: string
  updatedAt: string
}

export type MockStoredRun = ScheduledRun

type FieldSpec = {
  values: Set<number>
  wildcard: boolean
}

function parseField(raw: string, min: number, max: number, label: string, mapSevenToZero = false): FieldSpec {
  const token = raw.trim()
  if (token.length === 0) throw new Error(`Cron 表达式 ${label} 字段不能为空`)
  if (token === '*') {
    const all = new Set<number>()
    for (let v = min; v <= max; v += 1) {
      all.add(mapSevenToZero && v === 7 ? 0 : v)
    }
    return { values: all, wildcard: true }
  }
  const values = new Set<number>()
  for (const part of token.split(',')) {
    const match = part.match(/^(\*|\d+(?:-\d+)?)(?:\/(\d+))?$/)
    if (!match) throw new Error(`Cron 表达式 ${label} 字段无效：${part}`)
    const rangeExpr = match[1]!
    const step = match[2] === undefined ? 1 : Number(match[2])
    if (!Number.isInteger(step) || step <= 0) {
      throw new Error(`Cron 表达式 ${label} 步长必须为正整数`)
    }
    let start = min
    let end = max
    if (rangeExpr !== '*') {
      const bounds = rangeExpr.split('-').map(Number)
      start = bounds[0]!
      end = bounds.length === 2 ? bounds[1]! : start
      if (bounds.length === 1 && match[2] !== undefined) {
        if (mapSevenToZero && start === 7) start = 0
        end = mapSevenToZero ? 6 : max
      }
      if (start < min || end > max || start > end) {
        throw new Error(`Cron 表达式 ${label} 取值越界：${part}`)
      }
    }
    for (let v = start; v <= end; v += step) {
      values.add(mapSevenToZero && v === 7 ? 0 : v)
    }
  }
  if (values.size === 0) throw new Error(`Cron 表达式 ${label} 字段没有有效取值`)
  return { values, wildcard: token.startsWith('*') }
}

export type ParsedMockCron = {
  expression: string
  minute: FieldSpec
  hour: FieldSpec
  dayOfMonth: FieldSpec
  month: FieldSpec
  dayOfWeek: FieldSpec
}

export function parseMockCronExpression(expression: string): ParsedMockCron {
  const normalized = expression.trim().replace(/\s+/g, ' ')
  const fields = normalized.split(' ')
  if (fields.length !== 5) {
    throw new Error('Cron 表达式必须包含 5 个字段（分 时 日 月 周）')
  }
  return {
    expression: normalized,
    minute: parseField(fields[0]!, 0, 59, '分钟'),
    hour: parseField(fields[1]!, 0, 23, '小时'),
    dayOfMonth: parseField(fields[2]!, 1, 31, '日期'),
    month: parseField(fields[3]!, 1, 12, '月份'),
    dayOfWeek: parseField(fields[4]!, 0, 7, '星期', true),
  }
}

function formatMockIso(ms: number): string {
  const shifted = new Date(ms + MOCK_OFFSET_MS)
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${shifted.getUTCFullYear()}-${pad(shifted.getUTCMonth() + 1)}-${pad(shifted.getUTCDate())}T${pad(shifted.getUTCHours())}:${pad(shifted.getUTCMinutes())}:00${MOCK_CRON_TIMEZONE}`
}

function matchesDay(schedule: ParsedMockCron, dom: number, dow: number): boolean {
  const domMatch = schedule.dayOfMonth.values.has(dom)
  const dowMatch = schedule.dayOfWeek.values.has(dow)
  if (!schedule.dayOfMonth.wildcard && !schedule.dayOfWeek.wildcard) {
    return domMatch || dowMatch
  }
  return domMatch && dowMatch
}

export function computeNextMockRuns(expression: string, from: Date, count: number): string[] {
  const schedule = parseMockCronExpression(expression)
  const results: string[] = []
  // 向上取整到下一整分钟（按固定 UTC+8 计算墙钟字段）。
  let cursorMs = (Math.floor(from.getTime() / 60_000) + 1) * 60_000
  const limit = new Date(from.getTime() + MOCK_OFFSET_MS)
  limit.setUTCFullYear(limit.getUTCFullYear() + 5)

  while (results.length < count) {
    const wall = new Date(cursorMs + MOCK_OFFSET_MS)
    if (wall > limit) {
      throw new Error('Cron 表达式在未来 5 年内没有可触发时间')
    }
    const month = wall.getUTCMonth() + 1
    if (!schedule.month.values.has(month)) {
      const nextMonthUtc = Date.UTC(wall.getUTCFullYear(), wall.getUTCMonth() + 1, 1, 0, 0, 0) - MOCK_OFFSET_MS
      cursorMs = nextMonthUtc
      continue
    }
    const dom = wall.getUTCDate()
    const dow = wall.getUTCDay()
    if (!matchesDay(schedule, dom, dow)) {
      const nextDayUtc = Date.UTC(wall.getUTCFullYear(), wall.getUTCMonth(), dom + 1, 0, 0, 0) - MOCK_OFFSET_MS
      cursorMs = nextDayUtc
      continue
    }
    const hour = wall.getUTCHours()
    if (!schedule.hour.values.has(hour)) {
      const nextHourUtc = Date.UTC(wall.getUTCFullYear(), wall.getUTCMonth(), dom, hour + 1, 0, 0) - MOCK_OFFSET_MS
      cursorMs = nextHourUtc
      continue
    }
    const minute = wall.getUTCMinutes()
    if (schedule.minute.values.has(minute)) {
      results.push(formatMockIso(cursorMs))
      limit.setTime(wall.getTime())
      limit.setUTCFullYear(wall.getUTCFullYear() + 5)
    }
    cursorMs += 60_000
  }
  return results
}

export function maskMockEnv(items: readonly MockStoredEnv[]): CronEnvView[] {
  return items.map((item) => ({
    key: item.key,
    value: item.secret ? null : item.value,
    secret: item.secret,
    hasValue: item.value.length > 0,
  }))
}

export function createSeedCronJobs(): MockStoredJob[] {
  return [
    {
      id: 'cron-seed-bash-cleanup',
      name: '日志与临时文件清理',
      description: '每日凌晨清理过期临时归档并释放磁盘空间',
      enabled: true,
      schedule: '0 3 * * *',
      payload: {
        mode: 'inline',
        runtime: 'bash',
        content: 'set -euo pipefail\necho "[cleanup] 扫描临时目录..."\nfind /tmp/elysian-cache -type f -mtime +"${LOG_RETENTION_DAYS:-14}" -delete\necho "[cleanup] 完成"\n',
      },
      runAs: 'root',
      workingDir: '/tmp',
      timeoutSeconds: 300,
      overlapPolicy: 'skip',
      env: [
        { key: 'LOG_RETENTION_DAYS', value: '14', secret: false },
        { key: 'NOTIFY_WEBHOOK', value: 'https://example.invalid/webhook/demo-redacted', secret: true },
      ],
      createdAt: '2026-12-20T01:00:00.000Z',
      updatedAt: '2026-12-26T04:30:00.000Z',
    },
    {
      id: 'cron-seed-python-health',
      name: '站点健康巡检',
      description: '每 15 分钟检查核心 HTTP 服务响应状态与延时',
      enabled: true,
      schedule: '*/15 * * * *',
      payload: {
        mode: 'inline',
        runtime: 'python3',
        content: 'import os\nprint(f"[health] env={os.getenv(\'TARGET_ENV\', \'production\')}")\nprint("[health] checking gateway /api/health -> 200 OK")\n',
      },
      runAs: 'root',
      workingDir: '/opt/elysian',
      timeoutSeconds: 120,
      overlapPolicy: 'skip',
      env: [
        { key: 'TARGET_ENV', value: 'production', secret: false },
        { key: 'HEALTH_TOKEN', value: 'demo-health-token-redacted', secret: true },
      ],
      createdAt: '2026-12-21T02:15:00.000Z',
      updatedAt: '2026-12-27T08:00:00.000Z',
    },
    {
      id: 'cron-seed-file-backup',
      name: '数据库每日备份脚本',
      description: '调用宿主机维护脚本执行压缩备份并保留最近 7 份',
      enabled: false,
      schedule: '30 2 * * *',
      payload: {
        mode: 'file',
        filePath: '/opt/scripts/backup-db.sh',
        interpreter: 'bash',
        args: ['--compress', '--retain=7'],
      },
      runAs: 'root',
      workingDir: '/opt/scripts',
      timeoutSeconds: 1800,
      overlapPolicy: 'allow',
      env: [],
      createdAt: '2026-12-22T06:00:00.000Z',
      updatedAt: '2026-12-25T10:20:00.000Z',
    },
  ]
}

export function createSeedCronLogs(): Record<string, string[]> {
  return {
    'run-seed-bash-1': [
      '[2026-12-27 03:00:00] [cleanup] 扫描临时目录 /tmp/elysian-cache ...',
      '[2026-12-27 03:00:01] [cleanup] 移除 12 个超过 14 天的缓存文件（释放 84.2 MiB）',
      '[2026-12-27 03:00:02] [cleanup] 通知已发送至 NOTIFY_WEBHOOK=[REDACTED]',
      '[2026-12-27 03:00:02] [cleanup] 完成',
    ],
    'run-seed-py-2': [
      '[2026-12-28 04:45:00] [health] 启动站点健康巡检任务（env=production）',
      '[2026-12-28 04:45:00] [health] 检查主入口 https://example.local/api/health -> 200 OK (18ms)',
      '[2026-12-28 04:45:01] [health] 检查静态资源站点 https://static.example.local -> 200 OK (12ms)',
      '[2026-12-28 04:45:01] [health] 检查证书剩余天数：182 天',
      '[2026-12-28 04:45:02] [health] 鉴权令牌已加载：HEALTH_TOKEN=[REDACTED]',
      '[2026-12-28 04:45:02] [health] 全部检查项通过，无异常告警',
    ],
    'run-seed-py-1': [
      '[2026-12-28 04:30:00] [health] 启动站点健康巡检任务（env=production）',
      '[2026-12-28 04:30:05] [health] ERROR: 上游服务响应超时（5000ms）',
    ],
  }
}

const utf8Encoder = new TextEncoder()

export function encodeMockLog(lines: readonly string[]): Uint8Array {
  return utf8Encoder.encode(lines.length ? lines.join('\n') + '\n' : '')
}

export function byteLength(lines: readonly string[]): number {
  return encodeMockLog(lines).byteLength
}

export function createSeedCronRuns(logs: Record<string, string[]>): MockStoredRun[] {
  return [
    {
      id: 'run-seed-py-2',
      jobId: 'cron-seed-python-health',
      trigger: 'scheduled',
      status: 'succeeded',
      startedAt: '2026-12-28T04:45:00.000Z',
      finishedAt: '2026-12-28T04:45:02.000Z',
      durationMs: 2000,
      exitCode: 0,
      errorSummary: null,
      logBytes: byteLength(logs['run-seed-py-2'] ?? []),
      logTruncated: false,
    },
    {
      id: 'run-seed-py-1',
      jobId: 'cron-seed-python-health',
      trigger: 'scheduled',
      status: 'failed',
      startedAt: '2026-12-28T04:30:00.000Z',
      finishedAt: '2026-12-28T04:30:05.000Z',
      durationMs: 5000,
      exitCode: 1,
      errorSummary: '上游服务响应超时（5000ms）',
      logBytes: byteLength(logs['run-seed-py-1'] ?? []),
      logTruncated: false,
    },
    {
      id: 'run-seed-bash-1',
      jobId: 'cron-seed-bash-cleanup',
      trigger: 'scheduled',
      status: 'succeeded',
      startedAt: '2026-12-27T19:00:00.000Z',
      finishedAt: '2026-12-27T19:00:02.000Z',
      durationMs: 2000,
      exitCode: 0,
      errorSummary: null,
      logBytes: byteLength(logs['run-seed-bash-1'] ?? []),
      logTruncated: false,
    },
  ]
}
