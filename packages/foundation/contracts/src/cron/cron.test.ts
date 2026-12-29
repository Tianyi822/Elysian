import { describe, expect, it } from 'vitest'
import {
  CRON_OVERLAP_POLICIES,
  CRON_OVERLAP_POLICY_LABELS,
  CRON_PAYLOAD_MODES,
  CRON_PAYLOAD_MODE_LABELS,
  CRON_RUNTIMES,
  CRON_RUNTIME_LABELS,
  CRON_RUN_STATUSES,
  CRON_RUN_STATUS_LABELS,
  CRON_RUN_TRIGGERS,
  CRON_RUN_TRIGGER_LABELS,
  OPERATION_LOG_CATEGORIES,
  OPERATION_LOG_CATEGORY_LABELS,
  buildPresetCronExpression,
  cronRunStatusLabel,
} from '../index.ts'

const CRON_ENUM_CASES: ReadonlyArray<{
  name: string
  values: readonly string[]
  labels: Record<string, string>
  expected: readonly string[]
}> = [
  { name: 'CRON_RUNTIMES', values: CRON_RUNTIMES, labels: CRON_RUNTIME_LABELS, expected: ['bash', 'sh', 'python3', 'node'] },
  { name: 'CRON_PAYLOAD_MODES', values: CRON_PAYLOAD_MODES, labels: CRON_PAYLOAD_MODE_LABELS, expected: ['inline', 'file'] },
  { name: 'CRON_OVERLAP_POLICIES', values: CRON_OVERLAP_POLICIES, labels: CRON_OVERLAP_POLICY_LABELS, expected: ['skip', 'allow'] },
  { name: 'CRON_RUN_TRIGGERS', values: CRON_RUN_TRIGGERS, labels: CRON_RUN_TRIGGER_LABELS, expected: ['scheduled', 'manual', 'agent'] },
  {
    name: 'CRON_RUN_STATUSES',
    values: CRON_RUN_STATUSES,
    labels: CRON_RUN_STATUS_LABELS,
    expected: ['running', 'succeeded', 'failed', 'timed_out', 'cancelled', 'skipped', 'interrupted'],
  },
]

describe('定时任务枚举与中文标签', () => {
  it.each(CRON_ENUM_CASES)('$name 与中文标签完整一一对应', ({ values, labels, expected }) => {
    expect([...values]).toEqual([...expected])
    expect(new Set(values).size).toBe(values.length)
    expect(Object.keys(labels).sort()).toEqual([...values].sort())
    for (const value of values) {
      expect(labels[value]?.trim()).toBeTruthy()
    }
  })
})

describe('buildPresetCronExpression', () => {
  it('按常用周期生成标准 5 段 Cron 表达式', () => {
    expect(buildPresetCronExpression({ kind: 'everyMinutes', interval: 15 })).toBe('*/15 * * * *')
    expect(buildPresetCronExpression({ kind: 'hourly', minute: 30 })).toBe('30 * * * *')
    expect(buildPresetCronExpression({ kind: 'daily', hour: 3, minute: 0 })).toBe('0 3 * * *')
    expect(buildPresetCronExpression({ kind: 'weekly', weekday: 1, hour: 4, minute: 0 })).toBe('0 4 * * 1')
    expect(buildPresetCronExpression({ kind: 'monthly', day: 1, hour: 2, minute: 0 })).toBe('0 2 1 * *')
  })

  it('拒绝越界、小数或非法数值输入', () => {
    expect(() => buildPresetCronExpression({ kind: 'everyMinutes', interval: 0 })).toThrow()
    expect(() => buildPresetCronExpression({ kind: 'everyMinutes', interval: 60 })).toThrow()
    expect(() => buildPresetCronExpression({ kind: 'everyMinutes', interval: 2.5 })).toThrow()
    expect(() => buildPresetCronExpression({ kind: 'hourly', minute: -1 })).toThrow()
    expect(() => buildPresetCronExpression({ kind: 'hourly', minute: 60 })).toThrow()
    expect(() => buildPresetCronExpression({ kind: 'daily', hour: 24, minute: 0 })).toThrow()
    expect(() => buildPresetCronExpression({ kind: 'daily', hour: 3, minute: 60 })).toThrow()
    expect(() => buildPresetCronExpression({ kind: 'weekly', weekday: -1, hour: 4, minute: 0 })).toThrow()
    expect(() => buildPresetCronExpression({ kind: 'weekly', weekday: 7, hour: 4, minute: 0 })).toThrow()
    expect(() => buildPresetCronExpression({ kind: 'monthly', day: 0, hour: 2, minute: 0 })).toThrow()
    expect(() => buildPresetCronExpression({ kind: 'monthly', day: 32, hour: 2, minute: 0 })).toThrow()
    expect(() => buildPresetCronExpression({ kind: 'daily', hour: Number.NaN, minute: 0 })).toThrow()
  })
})

describe('操作日志分类新增定时任务', () => {
  it('OPERATION_LOG_CATEGORIES 包含 cron 且标签为定时任务', () => {
    expect(OPERATION_LOG_CATEGORIES).toContain('cron')
    expect(OPERATION_LOG_CATEGORY_LABELS.cron).toBe('定时任务')
  })
})


it('待保存与仍在运行共用持久化状态，标签区分进程是否已退出', () => {
  expect(cronRunStatusLabel({ status: 'running' })).toBe('运行中')
  expect(cronRunStatusLabel({ status: 'running', resultPending: true })).toBe('结果待保存')
})
