import { describe, expect, it, vi } from 'vitest'
import { runCronAdapterContract } from './cronAdapterContract'
import { MockCronAdapter } from './mock/cronMockAdapter'
import { createSeedCronLogs, parseMockCronExpression } from './mock/cronData'
import { createMockGateway } from './mock/gateway'

runCronAdapterContract('MockCronAdapter', () => new MockCronAdapter({
  now: () => new Date('2026-12-28T05:00:00.000Z'),
}))

describe('MockCronAdapter 演示种子与分页', () => {
  it('单值带步长延展到字段上界，星期 7 起步按星期日计算', () => {
    expect([...parseMockCronExpression('0 0 * * 1/2').dayOfWeek.values]).toEqual([1, 3, 5])
    expect([...parseMockCronExpression('0 0 * * 7/2').dayOfWeek.values]).toEqual([0, 2, 4, 6])
    expect([...parseMockCronExpression('53/3 0 * * *').minute.values]).toEqual([53, 56, 59])
  })

  it('短窗口跨越多字节字符时只返回完整字符并按原始字节数续读', async () => {
    const adapter = new MockCronAdapter({ logWindowBytes: 4, now: () => new Date('2026-12-28T05:00:00Z') })
    const job = await adapter.createJob({
      name: 'é中🕒', enabled: false, schedule: '0 0 * * *',
      payload: { mode: 'inline', runtime: 'sh', content: 'echo marker' },
    })
    const run = await adapter.runNow(job.id)
    let offset = 0
    let text = ''
    while (offset < run.logBytes) {
      const page = await adapter.readRunLogs(job.id, run.id, offset)
      expect(page.next).toBeGreaterThan(offset)
      expect(page.next - offset).toBeLessThanOrEqual(4)
      text += page.lines.join('')
      offset = page.next
    }
    expect(text).toContain(job.name)
    expect(text).not.toContain('�')
    expect(new TextEncoder().encode(text).byteLength).toBe(run.logBytes)
  })

  it('演示预览跨月时按声明的偏移计算，列表下一次与预览为同一时刻', async () => {
    const adapter = new MockCronAdapter({ now: () => new Date('2026-02-28T15:45:00Z') })
    const job = await adapter.createJob({
      name: '跨月', enabled: true, schedule: '0 0 * * *',
      payload: { mode: 'inline', runtime: 'sh', content: 'echo marker' },
    })
    const preview = await adapter.previewSchedule(job.schedule)
    expect(preview.nextRuns[0]).toBe(`2026-03-01T00:00:00${preview.timezone}`)
    expect(Date.parse(job.nextRunAt!)).toBe(Date.parse('2026-02-28T16:00:00Z'))
    const report = await adapter.listJobs()
    expect(report.timezone).toBe(preview.timezone)
    expect(report.jobs.find(item => item.id === job.id)?.nextRunAt).toBe(preview.nextRuns[0])
  })

  it('删除后保留请求冲突，到期后可用于其他任务', async () => {
    let now = Date.parse('2026-12-28T05:00:00Z')
    const adapter = new MockCronAdapter({ now: () => new Date(now) })
    const { jobs } = await adapter.listJobs()
    const [a, b] = jobs.filter(job => job.lastRun?.status !== 'running')
    const run = await adapter.runNow(a!.id, 'shared')
    await adapter.cancelRun(a!.id, run.id)
    await adapter.deleteJob(a!.id)
    await expect(adapter.runNow(b!.id, 'shared')).rejects.toThrow('其他定时任务')
    now += 86400000
    expect((await adapter.runNow(b!.id, 'shared')).jobId).toBe(b!.id)
  })

  it('预置覆盖 Bash、Python 3、宿主机文件与敏感变量的固定演示任务', async () => {
    const adapter = new MockCronAdapter({ now: () => new Date('2026-12-28T05:00:00.000Z') })
    const { jobs, timezone } = await adapter.listJobs()
    expect(timezone).toBe('+08:00')
    expect(jobs.some((job) => job.payload.mode === 'inline' && job.payload.runtime === 'bash')).toBe(true)
    expect(jobs.some((job) => job.payload.mode === 'inline' && job.payload.runtime === 'python3')).toBe(true)
    expect(jobs.some((job) => job.payload.mode === 'file')).toBe(true)
    const secrets = jobs.flatMap((job) => job.env.filter((env) => env.secret))
    expect(secrets.length).toBeGreaterThanOrEqual(1)
    expect(secrets.every((env) => env.value === null && env.hasValue)).toBe(true)
  })

  it('按 UTF-8 字节偏移分页读取长日志并完整拼接无丢行', async () => {
    const adapter = new MockCronAdapter({
      now: () => new Date('2026-12-28T05:00:00.000Z'),
      logWindowBytes: 120,
    })
    const { jobs } = await adapter.listJobs()
    const pyJob = jobs.find((job) => job.payload.mode === 'inline' && job.payload.runtime === 'python3')
    expect(pyJob).toBeDefined()
    const runs = await adapter.listRuns(pyJob!.id, 5)
    expect(runs.length).toBeGreaterThanOrEqual(1)

    const collected: string[] = []
    let offset = 0
    let pages = 0
    while (pages < 20) {
      const page = await adapter.readRunLogs(pyJob!.id, runs[0]!.id, offset)
      expect(page.next - offset).toBeLessThanOrEqual(120)
      expect(new TextEncoder().encode(page.lines.join('')).byteLength).toBe(page.next - offset)
      collected.push(...page.lines)
      pages += 1
      if (page.next >= page.total) {
        expect(page.next).toBe(page.total)
        break
      }
      expect(page.next).toBeGreaterThan(offset)
      offset = page.next
    }
    expect(pages).toBeGreaterThan(1)
    expect(collected.length).toBeGreaterThan(0)
    expect(collected.join('')).toBe(createSeedCronLogs()[runs[0]!.id]!.join('\n') + '\n')
  })

  it('createMockGateway 缺省装配演示适配器，cron: http 切换为 HTTP 实现', () => {
    const demo = createMockGateway({ eventStream: 'memory' })
    expect(demo.cron).toBeInstanceOf(MockCronAdapter)
    const http = createMockGateway({ eventStream: 'memory', cron: 'http' })
    expect(http.cron).not.toBeInstanceOf(MockCronAdapter)
  })

  it('拒绝新建时使用 replace 以及更新时将敏感变量静默降级为普通变量', async () => {
    const adapter = new MockCronAdapter({ now: () => new Date('2026-12-28T05:00:00.000Z') })
    await expect(adapter.createJob({
      name: '非法替换',
      enabled: true,
      schedule: '0 * * * *',
      payload: { mode: 'inline', runtime: 'bash', content: 'echo hi' },
      env: [{ key: 'API_KEY', value: 'secret-1234', secret: true, action: 'replace' }],
    })).rejects.toThrow('新建任务不支持 replace 环境变量操作')

    const created = await adapter.createJob({
      name: '密文保护',
      enabled: true,
      schedule: '0 * * * *',
      payload: { mode: 'inline', runtime: 'bash', content: 'echo hi' },
      env: [{ key: 'API_KEY', value: 'secret-1234', secret: true }],
    })
    for (const action of [undefined, 'replace'] as const) {
      await expect(adapter.updateJob(created.id, {
        name: '密文降级尝试',
        enabled: true,
        schedule: '0 * * * *',
        payload: created.payload,
        env: [{ key: 'API_KEY', value: 'plain', secret: false, ...(action ? { action } : {}) }],
      })).rejects.toThrow('不可将敏感环境变量降级为普通变量')
    }
    const removed = await adapter.updateJob(created.id, {
      name: '显式移除密文',
      enabled: true,
      schedule: '0 * * * *',
      payload: created.payload,
      env: [{ key: 'API_KEY', secret: true, action: 'remove' }],
    })
    expect(removed.env).toEqual([])
  })
})

it('演示并发执行自动结算，活动记录可超出 50 条窗口', async () => {
  vi.useFakeTimers()
  try {
    const adapter = new MockCronAdapter()
    const job = await adapter.createJob({
      name: '演示并发', enabled: false, schedule: '0 3 * * *', overlapPolicy: 'allow',
      payload: { mode: 'inline', runtime: 'sh', content: 'echo demo' },
    })
    const first = await adapter.runNow(job.id, 'initial')
    for (let i = 0; i < 50; i++) {
      const run = await adapter.runNow(job.id)
      await adapter.cancelRun(job.id, run.id)
    }
    expect((await adapter.getJob(job.id)).activeRuns).toEqual([first])
    expect(await adapter.listRuns(job.id, 100)).toHaveLength(50)
    await vi.advanceTimersByTimeAsync(3000)
    expect((await adapter.getJob(job.id)).activeRuns).toEqual([])
    await expect(adapter.readRunLogs(job.id, first.id)).rejects.toThrow('执行记录不存在')
    expect(await adapter.lookupRun(job.id, 'initial')).toMatchObject({ id: first.id, status: 'succeeded' })
  } finally {
    vi.useRealTimers()
  }
})

it('不可达规则和新增空敏感变量在写入及发送事件前被拒绝', async () => {
  const adapter = new MockCronAdapter({ now: () => new Date('2026-12-28T05:00:00Z') })
  const before = await adapter.listJobs()
  const job = before.jobs[0]!
  const changed = vi.fn()
  const leave = adapter.subscribeChanges(changed)
  const input = { name: '无效规则', schedule: '0 0 30 2 *', payload: job.payload }
  for (const enabled of [true, false]) {
    await expect(adapter.createJob({ ...input, enabled })).rejects.toThrow(/5 年/)
    await expect(adapter.updateJob(job.id, { ...input, enabled })).rejects.toThrow(/5 年/)
  }
  await expect(adapter.updateJob(job.id, { ...input, enabled: job.enabled, schedule: job.schedule, env: [{ key: 'NEW', secret: true }] })).rejects.toThrow(/不能为空/)
  expect(await adapter.listJobs()).toEqual(before)
  expect(changed).not.toHaveBeenCalled()
  leave()
})

it('按通配步长取日和星期交集，每个闰日独立计算五年窗口', async () => {
  const adapter = new MockCronAdapter({ now: () => new Date('2026-12-01T00:00:00+08:00') })
  for (const step of [1, 2]) {
    const preview = await adapter.previewSchedule(`0 9 */${step} * 1`)
    expect(preview.nextRuns[0]).toBe('2026-12-07T09:00:00+08:00')
    expect(preview.nextRuns[1]).toContain(step === 1 ? '12-14' : '12-21')
  }
  expect((await adapter.previewSchedule('0 0 29 2 *')).nextRuns.map(t => t.slice(0, 4))).toEqual(['2028', '2032', '2036'])
})
