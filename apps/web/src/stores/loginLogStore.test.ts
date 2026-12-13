import { beforeEach, describe, expect, it, vi } from 'vitest'
import type { LoginLogListQuery } from '@elysian/contracts'
import { createMockGateway } from '../adapters/mock/gateway'
import { SEED_LOGIN_LOGS } from '../adapters/mock/logsData'
import type { ElysianGateway } from '../contracts/adapters'
import { useLoginLogStore } from './loginLogStore'

/** 逐方法转发而不是展开 `base.logs`：mock adapter 是类实例，展开会丢掉原型上的方法。 */
function gatewayWith(overrides: Partial<ElysianGateway['logs']> = {}): ElysianGateway {
  const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
  return {
    ...base,
    logs: {
      runtimeLog: overrides.runtimeLog ?? ((query) => base.logs.runtimeLog(query)),
      refreshLoginLocations: overrides.refreshLoginLocations ?? base.logs.refreshLoginLocations.bind(base.logs),
      setOnlineLocation: overrides.setOnlineLocation ?? base.logs.setOnlineLocation.bind(base.logs),
      loginLogs: overrides.loginLogs ?? ((query) => base.logs.loginLogs(query)),
      operationLogs: overrides.operationLogs ?? ((query) => base.logs.operationLogs(query)),
      clearLogs: overrides.clearLogs ?? ((category) => base.logs.clearLogs(category)),
    },
  }
}

beforeEach(() => {
  useLoginLogStore.setState(useLoginLogStore.getInitialState())
})

describe('登录日志 store', () => {
  it('批量获取期间保留列表，重复点击只提交一次，完成后按最新条件回读一次', async () => {
    let finish!: () => void
    const ready = new Promise<void>(resolve => { finish = resolve })
    const refreshLoginLocations = vi.fn(async () => {
      await ready
      return { totalIPs: 3, resolvedIPs: 2, updatedRows: 5, rateLimited: true }
    })
    const gateway = gatewayWith({ refreshLoginLocations })
    const state = useLoginLogStore.getState()
    await state.load(gateway)
    const previous = useLoginLogStore.getState().entries
    const read = vi.spyOn(gateway.logs, 'loginLogs')
    const pending = state.refreshLoginLocations(gateway)
    await state.refreshLoginLocations(gateway)
    expect(refreshLoginLocations).toHaveBeenCalledOnce()
    expect(read).not.toHaveBeenCalled()
    expect(useLoginLogStore.getState().entries).toBe(previous)
    expect(useLoginLogStore.getState().fetchingLocations).toBe(true)
    state.setStatusFilter('failure')
    state.setSearch('贵州')
    finish()
    await pending
    expect(read).toHaveBeenCalledExactlyOnceWith({ status: 'failure', q: '贵州' })
    expect(useLoginLogStore.getState().fetchingLocations).toBe(false)
  })

  it('切换登录取消整批获取，迟到的结果不回读', async () => {
    let finish!: () => void
    const ready = new Promise<void>(resolve => { finish = resolve })
    const refreshLoginLocations = vi.fn(async (_signal?: AbortSignal) => {
      await ready
      return { totalIPs: 1, resolvedIPs: 1, updatedRows: 1, rateLimited: false }
    })
    const gateway = gatewayWith({ refreshLoginLocations })
    const read = vi.spyOn(gateway.logs, 'loginLogs')
    const pending = useLoginLogStore.getState().refreshLoginLocations(gateway)
    useLoginLogStore.getState().resetSession()
    expect(refreshLoginLocations.mock.calls[0]![0]?.aborted).toBe(true)
    finish()
    await pending
    expect(read).not.toHaveBeenCalled()
    expect(useLoginLogStore.getState()).toMatchObject({ status: 'idle', fetchingLocations: false, locationError: undefined })
  })

  it('整批请求失败不重投，保留列表并允许再次获取', async () => {
    const refreshLoginLocations = vi.fn(async () => { throw new Error('网络中断') })
    const gateway = gatewayWith({ refreshLoginLocations })
    await useLoginLogStore.getState().load(gateway)
    const before = useLoginLogStore.getState().entries
    await useLoginLogStore.getState().refreshLoginLocations(gateway)
    expect(refreshLoginLocations).toHaveBeenCalledOnce()
    expect(useLoginLogStore.getState().entries).toBe(before)
    expect(useLoginLogStore.getState()).toMatchObject({ fetchingLocations: false, locationError: '获取归属地失败：网络中断' })
  })

  it('开关写入失败时回读服务端事实，保留失败提示，不重投', async () => {
    const gateway = gatewayWith()
    let writes = 0
    const save = gateway.logs.setOnlineLocation
    gateway.logs.setOnlineLocation = async enabled => {
      writes++
      await save(enabled)
      throw new Error('响应丢失')
    }
    await useLoginLogStore.getState().setOnlineLocation(gateway, true)
    expect(writes).toBe(1)
    expect(useLoginLogStore.getState()).toMatchObject({
      onlineLocationEnabled: true, savingLocation: false, locationError: '在线归属地设置失败：响应丢失',
    })
  })

  it('切换登录后丢弃旧开关请求返回值', async () => {
    let finish!: (enabled: boolean) => void
    const gateway = gatewayWith({ setOnlineLocation: () => new Promise(resolve => { finish = resolve }) })
    const pending = useLoginLogStore.getState().setOnlineLocation(gateway, true)
    useLoginLogStore.getState().resetSession()
    finish(true)
    await pending
    expect(useLoginLogStore.getState()).toMatchObject({ status: 'idle', onlineLocationEnabled: false, savingLocation: false })
  })

  it('load 按状态与搜索传查询参数并写入 total', async () => {
    const calls: LoginLogListQuery[] = []
    const gateway = gatewayWith({
      loginLogs: async (query) => {
        calls.push(query ?? {})
        return {
          onlineLocationEnabled: false,
          entries: SEED_LOGIN_LOGS.slice(0, 1),
          total: 5,
          truncated: true,
          skippedLines: 0,
          skippedFiles: 0,
        }
      },
    })
    useLoginLogStore.getState().setStatusFilter('failure')
    useLoginLogStore.getState().setSearch(' 114.135 ')
    await useLoginLogStore.getState().load(gateway)

    expect(calls.at(-1)).toEqual({ status: 'failure', q: '114.135' })
    expect(useLoginLogStore.getState().total).toBe(5)
    expect(useLoginLogStore.getState().truncated).toBe(true)
  })

  it('loadOlder 用 time 作为 before', async () => {
    const page1 = SEED_LOGIN_LOGS.slice(0, 2)
    const page2 = SEED_LOGIN_LOGS.slice(2, 4)
    const calls: LoginLogListQuery[] = []
    const gateway = gatewayWith({
      loginLogs: async (query) => {
        calls.push(query ?? {})
        if (query?.before) {
          return { onlineLocationEnabled: false, entries: page2, total: 4, truncated: false, skippedLines: 0, skippedFiles: 0 }
        }
        return { onlineLocationEnabled: false, entries: page1, total: 4, truncated: true, skippedLines: 0, skippedFiles: 0 }
      },
    })
    await useLoginLogStore.getState().load(gateway)
    await useLoginLogStore.getState().loadOlder(gateway)
    expect(useLoginLogStore.getState().entries).toEqual([...page1, ...page2])
    expect(calls.at(-1)?.before).toBe(page1[page1.length - 1]!.time)
  })
})
