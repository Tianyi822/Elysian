import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { createMockGateway } from '../adapters/mock/gateway'
import { useAgentRuntimeStore } from '../stores/agentRuntimeStore'
import { useSessionStore } from '../stores/sessionStore'
import { prepareAppGateway, prepareGatewayEntry } from './prepareAppGateway'

beforeEach(() => {
  vi.stubEnv('ELYSIAN_DOCKER', '1')
  useSessionStore.getState().expire()
  useSessionStore.setState(useSessionStore.getInitialState())
  useAgentRuntimeStore.getState().reset()
})

describe('Agent 不可用接线', () => {
  it('应用装配把不同请求出口的内核级 503 上报到同一个状态出口', async () => {
    const reason = '记录副本尚未恢复'
    const code = 'record-storage-unavailable'
    vi.stubGlobal('fetch', vi.fn(async () => Response.json({ error: reason, code }, { status: 503 })))
    const gateway = await prepareAppGateway()
    const requests = [
      () => gateway.modelSettings.listModelServices(),
      () => gateway.agentRuntime.runtime(),
      () => gateway.agentExtensions.listSkills(),
      () => gateway.agentConversation.deleteSession('session-1'),
      () => gateway.agentConversation.uploadAttachments([new File(['示例'], 'sample.txt')]),
      () => gateway.agentConversation.stream('run-1', vi.fn(), new AbortController().signal),
      () => gateway.agentConversation.governance!.approvals('run-1'),
      () => gateway.agentExtensions.createSkillImport(
        { requestId: 'req-zip-1', source: { kind: 'zip' }, enabled: false },
        new Blob([new Uint8Array([1, 2, 3, 4])], { type: 'application/zip' }),
      ),
    ]
    for (const request of requests) {
      useAgentRuntimeStore.getState().reset()
      await expect(request()).rejects.toMatchObject({ status: 503, code, message: reason })
      expect(useAgentRuntimeStore.getState().unavailableReason).toBe(reason)
    }
  })

  it('分项 503 仍返回原错误，不改变全局状态', async () => {
    const reason = 'MCP 通道不可用'
    const code = 'mcp-unavailable'
    vi.stubGlobal('fetch', vi.fn(async () => Response.json({ error: reason, code }, { status: 503 })))
    const gateway = await prepareAppGateway()
    await expect(gateway.agentExtensions.listMcpServers()).rejects.toMatchObject({ status: 503, code, message: reason })
    expect(useAgentRuntimeStore.getState().unavailableReason).toBeUndefined()
  })

  it('会话失效后迟到的内核级 503 保留原错误，且不覆盖当前禁写原因', async () => {
    const response = new Response(null, { status: 503 })
    const reason = '旧会话的记录副本尚未恢复'
    const code = 'record-storage-unavailable'
    let finish!: (value: { error: string; code: string }) => void
    const body = new Promise<{ error: string; code: string }>(resolve => { finish = resolve })
    const readBody = vi.spyOn(response, 'json').mockReturnValue(body)
    vi.stubGlobal('fetch', vi.fn(async () => response))
    const gateway = await prepareAppGateway()
    const read = gateway.modelSettings.listModelServices()
    await vi.waitFor(() => expect(readBody).toHaveBeenCalledOnce())

    useSessionStore.getState().expire()
    useAgentRuntimeStore.getState().reportUnavailable('当前故障')
    finish({ error: reason, code })

    await expect(read).rejects.toMatchObject({ status: 503, code, message: reason })
    expect(useAgentRuntimeStore.getState().unavailableReason).toBe('当前故障')
  })
})
afterEach(() => { vi.unstubAllGlobals(); vi.unstubAllEnvs() })

describe('应用会话初始化', () => {
  it('正式入口按登录代次共享业务装配，丢弃过期结果并复用会话适配器', async () => {
    const entry = await prepareGatewayEntry()
    if (!('loadGateway' in entry)) throw new Error('未拆分正式入口')
    expect(Object.keys(entry).sort()).toEqual(['loadGateway', 'session'])
    const stale = entry.loadGateway()
    expect(entry.loadGateway()).toBe(stale)
    useSessionStore.getState().expire()
    const current = entry.loadGateway()
    expect(current).not.toBe(stale)
    await expect(stale).rejects.toThrow('登录已变更')
    expect((await current).session).toBe(entry.session)
    expect(entry.loadGateway()).toBe(current)
  })

  it('构造演示 Gateway 不写会话，启动入口在渲染前经 adapter 读取演示身份', async () => {
    const fetch = vi.fn()
    vi.stubGlobal('fetch', fetch)
    vi.stubEnv('ELYSIAN_DOCKER', '')
    createMockGateway()
    expect(useSessionStore.getState().phase).toBe('unknown')
    await prepareAppGateway()
    expect(useSessionStore.getState()).toMatchObject({ phase: 'authed', mode: 'demo', username: 'admin' })
    expect(fetch).not.toHaveBeenCalled()
  })

  it('正式模式把首读留给会话闸门，不预设身份', async () => {
    const fetch = vi.fn()
    vi.stubGlobal('fetch', fetch)
    await prepareAppGateway()
    expect(useSessionStore.getState()).toMatchObject({ phase: 'unknown', username: undefined })
    expect(fetch).not.toHaveBeenCalled()
  })
})
