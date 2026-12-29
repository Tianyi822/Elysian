import {
  CRON_OVERLAP_POLICIES,
  CRON_PAYLOAD_MODES,
  CRON_RUN_STATUSES,
  CRON_RUN_TRIGGERS,
} from '@elysian/contracts'
import { describe, expect, it } from 'vitest'
import type { CronAdapter } from '../contracts/adapters'

/*
 * 定时任务适配器的可复用契约断言：只依赖 CronAdapter 接口本身，
 * mock 实现与 HTTP 实现对同一套断言各跑一遍，确保行为、掩码与分页口径一致。
 */
export function runCronAdapterContract(name: string, make: () => CronAdapter): void {
  describe(`CronAdapter 契约（${name}）`, () => {
    it('显式标识逐字匹配，按 UTF-8 字节限制长度，非法输入不产生执行', async () => {
      const adapter = make()
      const job = await adapter.createJob({
        name: '标识测试', enabled: false, schedule: '0 3 * * *', overlapPolicy: 'allow',
        payload: { mode: 'inline', runtime: 'sh', content: 'echo marker' },
      })
      const max = '中'.repeat(42) + 'ab'
      for (const key of ['', ' \t　', '\u0085', null, 'a\0', '\ra', 'a\n', max + ' ']) {
        await expect(adapter.runNow(job.id, key as string)).rejects.toThrow('请求标识')
      }
      expect(await adapter.listRuns(job.id)).toEqual([])
      const ids = new Set<string>()
      for (const key of ['request-1', ' request-1 ', max]) {
        const run = await adapter.runNow(job.id, key)
        expect((await adapter.runNow(job.id, key)).id).toBe(run.id)
        expect((await adapter.lookupRun(job.id, key))?.id).toBe(run.id)
        ids.add(run.id)
      }
      expect(await adapter.lookupRun(job.id, 'not-received')).toBeNull()
      expect(ids.size).toBe(3)
      expect(await adapter.listRuns(job.id)).toHaveLength(3)
    })

    it('保留文件参数原值并按字节、数量和受保护变量校验', async () => {
      const adapter = make()
      const args = ['  空格  ', '', '两\n行', '中'.repeat(1365) + 'a']
      const payload = { mode: 'file' as const, filePath: '/bin/sh', args }
      const input = { name: '文件参数', enabled: false, schedule: '0 3 * * *', payload }
      const job = await adapter.createJob({ ...input, env: [{ key: 'TOKEN', secret: true, value: 'original' }] })
      expect(job.payload.args).toEqual(args)
      await expect(adapter.updateJob(job.id, {
        ...input, env: [{ key: 'TOKEN', secret: true, value: 'new' }],
      })).rejects.toThrow('明确指定')
      for (const bad of [Array<string>(65).fill('a'), ['中'.repeat(1366)], ['a\0']]) {
        await expect(adapter.createJob({ ...input, payload: { ...payload, args: bad } })).rejects.toThrow('参数')
      }
      await expect(adapter.createJob({ ...input, name: 'a\nb' })).rejects.toThrow('名称')
      await expect(adapter.createJob({ ...input, env: [{ key: 'HOME', value: '/', secret: false }] })).rejects.toThrow('保护')
    })

    it('listJobs 返回时区与结构合法的任务列表，且敏感环境变量绝不回显明文', async () => {
      const adapter = make()
      const report = await adapter.listJobs()
      expect(report.timezone).toBeTruthy()
      expect(Array.isArray(report.jobs)).toBe(true)
      for (const job of report.jobs) {
        expect(job.id).toBeTruthy()
        expect(job.name).toBeTruthy()
        expect(typeof job.enabled).toBe('boolean')
        expect(CRON_PAYLOAD_MODES).toContain(job.payload.mode)
        expect(CRON_OVERLAP_POLICIES).toContain(job.overlapPolicy)
        expect(job.timeoutSeconds).toBeGreaterThanOrEqual(5)
        for (const env of job.env) {
          expect(env.key).toBeTruthy()
          if (env.secret) {
            expect(env.value).toBeNull()
          }
        }
        if (job.lastRun !== null) {
          expect(CRON_RUN_TRIGGERS).toContain(job.lastRun.trigger)
          expect(CRON_RUN_STATUSES).toContain(job.lastRun.status)
        }
      }
    })

    it('支持创建、读取、更新（含敏感变量 keep/replace/remove 与并发冲突）、启停与删除', async () => {
      const adapter = make()
      const created = await adapter.createJob({
        name: '契约测试任务',
        description: '验证 CRUD 与敏感环境变量语义',
        enabled: true,
        schedule: '*/10 * * * *',
        payload: {
          mode: 'inline',
          runtime: 'bash',
          content: 'echo "hello cron"',
        },
        runAs: 'root',
        workingDir: '/tmp',
        timeoutSeconds: 120,
        overlapPolicy: 'skip',
        env: [
          { key: 'APP_ENV', value: 'prod', secret: false },
          { key: 'API_TOKEN', value: 'super-secret-value', secret: true },
        ],
      })

      expect(created.id).toBeTruthy()
      expect(created.enabled).toBe(true)
      expect(created.nextRunAt).not.toBeNull()
      expect(created.env.find((item) => item.key === 'API_TOKEN')).toEqual({
        key: 'API_TOKEN',
        value: null,
        secret: true,
        hasValue: true,
      })

      const fetched = await adapter.getJob(created.id)
      expect(fetched.id).toBe(created.id)
      expect(fetched.env.find((item) => item.key === 'APP_ENV')?.value).toBe('prod')

      // keep 保留原敏感值且不回显明文
      const kept = await adapter.updateJob(created.id, {
        name: '契约测试任务-已更新',
        description: '保留密钥',
        enabled: true,
        schedule: '0 * * * *',
        payload: created.payload,
        runAs: 'root',
        workingDir: '/tmp',
        timeoutSeconds: 180,
        overlapPolicy: 'allow',
        expectedUpdatedAt: created.updatedAt,
        env: [
          { key: 'APP_ENV', value: 'staging', secret: false },
          { key: 'API_TOKEN', secret: true, action: 'keep' },
        ],
      })
      expect(kept.name).toBe('契约测试任务-已更新')
      expect(kept.overlapPolicy).toBe('allow')
      expect(kept.env.find((item) => item.key === 'API_TOKEN')).toEqual({
        key: 'API_TOKEN',
        value: null,
        secret: true,
        hasValue: true,
      })

      // 过期 expectedUpdatedAt 应拒绝更新
      await expect(
        adapter.updateJob(created.id, {
          name: '冲突更新',
          enabled: true,
          schedule: '0 * * * *',
          payload: created.payload,
          expectedUpdatedAt: '1970-01-01T00:00:00.000Z',
        }),
      ).rejects.toThrow()

      // remove 移除敏感项，replace 更新新敏感项
      const replaced = await adapter.updateJob(created.id, {
        name: '契约测试任务-替换密钥',
        enabled: true,
        schedule: '0 * * * *',
        payload: created.payload,
        env: [
          { key: 'API_TOKEN', secret: true, action: 'remove' },
          { key: 'NEW_SECRET', value: 'next-secret', secret: true },
        ],
      })
      expect(replaced.env.find((item) => item.key === 'API_TOKEN')).toBeUndefined()
      expect(replaced.env.find((item) => item.key === 'NEW_SECRET')).toEqual({
        key: 'NEW_SECRET',
        value: null,
        secret: true,
        hasValue: true,
      })

      // 启停切换同步更新 nextRunAt
      const disabled = await adapter.setEnabled(created.id, false)
      expect(disabled.enabled).toBe(false)
      expect(disabled.nextRunAt).toBeNull()

      const reenabled = await adapter.setEnabled(created.id, true)
      expect(reenabled.enabled).toBe(true)
      expect(reenabled.nextRunAt).not.toBeNull()

      await adapter.deleteJob(created.id)
      await expect(adapter.getJob(created.id)).rejects.toThrow()
    })

    it('previewSchedule 返回未来 3 次触发时间并拒绝非法表达式', async () => {
      const adapter = make()
      const report = await adapter.previewSchedule('0 3 * * *')
      expect(report.expression).toBe('0 3 * * *')
      expect(report.timezone).toBeTruthy()
      expect(report.nextRuns).toHaveLength(3)
      for (const ts of report.nextRuns) {
        expect(Number.isNaN(Date.parse(ts))).toBe(false)
      }
      expect(Date.parse(report.nextRuns[1]!)).toBeGreaterThan(Date.parse(report.nextRuns[0]!))
      expect(Date.parse(report.nextRuns[2]!)).toBeGreaterThan(Date.parse(report.nextRuns[1]!))

      await expect(adapter.previewSchedule('61 * * * *')).rejects.toThrow()
      await expect(adapter.previewSchedule('* * *')).rejects.toThrow()
    })

    it('支持手动运行幂等去重、运行中禁删、日志偏移分页与中止', async () => {
      const adapter = make()
      const created = await adapter.createJob({
        name: '运行生命周期测试',
        enabled: true,
        schedule: '*/5 * * * *',
        payload: {
          mode: 'inline',
          runtime: 'sh',
          content: 'echo running',
        },
        overlapPolicy: 'skip',
      })

      const run = await adapter.runNow(created.id, 'req-contract-1')
      expect(run.jobId).toBe(created.id)
      expect(run.status).toBe('running')
      expect(run.trigger).toBe('manual')

      // 相同 requestId 返回同一执行记录
      const replayed = await adapter.runNow(created.id, 'req-contract-1')
      expect(replayed.id).toBe(run.id)

      // skip 策略下运行中再次触发应被拒绝
      await expect(adapter.runNow(created.id, 'req-contract-2')).rejects.toThrow()

      // 运行中禁止删除任务
      await expect(adapter.deleteJob(created.id)).rejects.toThrow()

      const runs = await adapter.listRuns(created.id, 10)
      expect(runs.length).toBeGreaterThanOrEqual(1)
      expect(runs[0]?.id).toBe(run.id)

      const firstPage = await adapter.readRunLogs(created.id, run.id, 0)
      expect(Array.isArray(firstPage.lines)).toBe(true)
      expect(new TextEncoder().encode(firstPage.lines.join('')).byteLength).toBe(firstPage.next)
      expect(firstPage.next).toBeGreaterThanOrEqual(0)
      expect(firstPage.total).toBeGreaterThanOrEqual(firstPage.next)
      expect(CRON_RUN_STATUSES).toContain(firstPage.status)

      const eofPage = await adapter.readRunLogs(created.id, run.id, firstPage.total)
      expect(eofPage.lines).toEqual([])
      expect(eofPage.next).toBe(firstPage.total)

      await expect(adapter.readRunLogs(created.id, run.id, -1)).rejects.toThrow()

      const cancelled = await adapter.cancelRun(created.id, run.id)
      expect(cancelled.status).toBe('running')
      expect((await adapter.listRuns(created.id))[0]?.status).toBe('cancelled')

      // 已结束记录不可再次中止
      await expect(adapter.cancelRun(created.id, run.id)).rejects.toThrow()

      await adapter.deleteJob(created.id)
    })
  })
}
