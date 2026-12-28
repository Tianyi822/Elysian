import { describe, expect, it } from 'vitest'
import { runCronAdapterContract } from './cronAdapterContract'
import { MockCronAdapter } from './mock/cronMockAdapter'
import { createMockGateway } from './mock/gateway'

runCronAdapterContract('MockCronAdapter', () => new MockCronAdapter({
  now: () => new Date('2026-12-28T05:00:00.000Z'),
}))

describe('MockCronAdapter 演示种子与分页', () => {
  it('预置覆盖 Bash、Python 3、宿主机文件与敏感变量的固定演示任务', async () => {
    const adapter = new MockCronAdapter({ now: () => new Date('2026-12-28T05:00:00.000Z') })
    const { jobs, timezone } = await adapter.listJobs()
    expect(timezone).toBe('Asia/Shanghai')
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
  })

  it('createMockGateway 缺省装配演示适配器，cron: http 切换为 HTTP 实现', () => {
    const demo = createMockGateway({ eventStream: 'memory' })
    expect(demo.cron).toBeInstanceOf(MockCronAdapter)
    const http = createMockGateway({ eventStream: 'memory', cron: 'http' })
    expect(http.cron).not.toBeInstanceOf(MockCronAdapter)
  })
})
