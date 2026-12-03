import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { ElysianGateway, HostTerminalHandlers, HostTerminalSessionInfo, TerminalAdapter, TerminalAttachInfo, TerminalSessionSummary } from '../contracts/adapters'
import type { ContainerTerminalSession, ContainerTerminalState } from './containerTerminal'
import { createMockGateway } from '../adapters/mock/gateway'

const runtime = vi.hoisted(() => ({
  configure: vi.fn(), write: vi.fn(), setInteractive: vi.fn(), setInput: vi.fn(),
  beginReplay: vi.fn(), applyRemoteSize: vi.fn(), resumeOffsetValue: 0,
}))
vi.mock('../terminal/rawTerminalRuntime', () => ({
  rawTerminalRuntime: vi.fn(() => ({
    configure: runtime.configure, write: runtime.write, setInteractive: runtime.setInteractive,
    setInput: runtime.setInput, beginReplay: runtime.beginReplay, applyRemoteSize: runtime.applyRemoteSize,
    resumeOffset: () => runtime.resumeOffsetValue,
  })),
  disposeRawTerminal: vi.fn(), deactivateRawTerminal: vi.fn(),
}))

const SUMMARY = (overrides: Partial<TerminalSessionSummary> & { id?: string } = {}): TerminalSessionSummary => ({
  id: 'ctr-term-1', kind: 'container', containerId: 'ctr-nginx-proxy', user: 'root', hostLabel: 'nginx-proxy',
  createdAt: 1, lastActivityAt: 1, cols: 100, rows: 30, attached: 0, starting: false, own: true, ...overrides,
})

/** pty 假容器适配器：handlers 登记与返回值解耦，attach/connect 的返回值可按会话覆盖。 */
function fakeContainersTerminal(overrides: Partial<TerminalAdapter> = {}) {
  const handlerMap = new Map<string, HostTerminalHandlers>()
  const { attach: attachOverride, connect: connectOverride, ...rest } = overrides
  const adapter = {
    mode: 'pty' as const,
    terminalMode: 'pty' as const,
    connectTerminal: vi.fn<(containerId: string, handlers: HostTerminalHandlers) => Promise<HostTerminalSessionInfo>>(async (containerId, handlers) => {
      const info = { id: `new-${containerId}`, kind: 'container' as const, containerId, user: 'root', hostLabel: 'nginx-proxy' }
      handlerMap.set(info.id, handlers)
      return info
    }),
    attachTerminal: vi.fn<(sessionId: string, offset: number, handlers: HostTerminalHandlers) => Promise<TerminalAttachInfo>>(async (sessionId, offset, handlers) => {
      handlerMap.set(sessionId, handlers)
      if (attachOverride) return attachOverride(sessionId, offset, handlers)
      return { id: sessionId, kind: 'container', containerId: 'ctr-nginx-proxy', user: 'root', hostLabel: 'nginx-proxy', from: 0, end: 0, truncated: false, prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: true, own: true }
    }),
    claimTerminalInput: vi.fn<(sessionId: string) => Promise<void>>(async () => {}),
    listSessions: vi.fn<() => Promise<readonly TerminalSessionSummary[]>>(async () => []),
    endTerminal: vi.fn<(sessionId: string) => Promise<void>>(async () => {}),
    sendTerminalInput: vi.fn<(sessionId: string, data: Uint8Array) => Promise<void>>(async () => {}),
    resizeTerminal: vi.fn<(sessionId: string, cols: number, rows: number) => Promise<void>>(async () => {}),
    acknowledgeTerminal: vi.fn<(sessionId: string, bytes: number) => void>(() => {}),
    disconnectTerminal: vi.fn<(sessionId: string) => Promise<void>>(async () => {}),
    cancelTerminalConnect: vi.fn<() => void>(() => {}),
  }
  Object.assign(adapter, rest)
  return { adapter, handlers: (id: string) => handlerMap.get(id) }
}

/** 工厂经动态导入在 mock 语境下重新求值：setup.ts 已通过 containersStore 以真实绑定加载过它。 */
type Factory = (get: () => { terminal?: ContainerTerminalSession }, set: (update: Partial<{ terminal?: ContainerTerminalSession }> | ((state: { terminal?: ContainerTerminalSession }) => Partial<{ terminal?: ContainerTerminalSession }>)) => void) => { state: ContainerTerminalState; releaseTerminal: (gateway: ElysianGateway | undefined, session: ContainerTerminalSession) => void }
let createFresh: Factory

function harness(overrides: Partial<TerminalAdapter> = {}, listSessions?: () => Promise<readonly TerminalSessionSummary[]>) {
  const { adapter, handlers } = fakeContainersTerminal(overrides)
  const gateway = { ...createMockGateway(), terminals: { listSessions: listSessions ?? adapter.listSessions }, containers: adapter } as unknown as ElysianGateway
  let display = { terminal: undefined as ContainerTerminalSession | undefined }
  const actions = createFresh(
    () => display,
    update => { display = { ...display, ...(typeof update === 'function' ? update(display) : update) } },
  )
  return { actions, state: () => display.terminal, gateway, adapter, handlers }
}

beforeEach(async () => {
  vi.clearAllMocks()
  runtime.resumeOffsetValue = 0
  vi.resetModules()
  ;({ createContainerTerminal: createFresh } = await import('./containerTerminal') as { createContainerTerminal: Factory })
})

afterEach(() => vi.useRealTimers())

describe('容器终端恢复', () => {
  it('临时断开以本地偏移接管原会话，保留现有输入权归属', async () => {
    vi.useFakeTimers()
    const { actions, state, gateway, adapter, handlers } = harness()
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    const id = state()!.sessionId
    const previous = handlers(id)!
    runtime.resumeOffsetValue = 128
    const result: TerminalAttachInfo = {
      ...SUMMARY({ id }), input: false, from: 128, end: 140,
      truncated: false, prefixBytes: 0, attached: 2,
    }
    adapter.attachTerminal.mockResolvedValue(result)
    previous.onClose(id, { code: 1006, reason: '' })
    expect(state()?.status).toBe('reconnecting')
    await vi.advanceTimersByTimeAsync(499)
    expect(adapter.attachTerminal).not.toHaveBeenCalled()
    await vi.advanceTimersByTimeAsync(1)
    expect(adapter.attachTerminal).toHaveBeenCalledExactlyOnceWith(id, 128, expect.any(Object))
    expect(state()).toMatchObject({ sessionId: id, status: 'connected', hasInput: false })
    expect(runtime.beginReplay).toHaveBeenCalledWith(128, 140, 0, false, false)
    previous.onFrame(id, { type: 'control', input: true })
    expect(state()?.hasInput).toBe(false)
    expect(adapter.claimTerminalInput).not.toHaveBeenCalled()
    expect(adapter.connectTerminal).toHaveBeenCalledTimes(1)
  })

  it('六次失败后等待手动重试，关闭则取消接管且保留服务端会话', async () => {
    vi.useFakeTimers()
    const { actions, state, gateway, adapter, handlers } = harness()
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    const id = state()!.sessionId
    adapter.attachTerminal.mockRejectedValue(new Error('暂时离线'))
    handlers(id)!.onClose(id, { code: 4001, reason: '' })
    await vi.advanceTimersByTimeAsync(30_499)
    expect(adapter.attachTerminal).toHaveBeenCalledTimes(5)
    await vi.advanceTimersByTimeAsync(1)
    expect(adapter.attachTerminal).toHaveBeenCalledTimes(6)
    expect(state()?.status).toBe('disconnected')
    adapter.attachTerminal.mockResolvedValue({
      ...SUMMARY({ id }), input: true, from: 0, end: 0, truncated: false, prefixBytes: 0,
    })
    await actions.state.retryTerminal(gateway)
    expect(state()?.status).toBe('connected')
    handlers(id)!.onClose(id, { code: 1011, reason: '' })
    await actions.state.closeTerminal(gateway)
    await vi.advanceTimersByTimeAsync(30_500)
    expect(adapter.attachTerminal).toHaveBeenCalledTimes(7)
    expect(adapter.endTerminal).not.toHaveBeenCalled()
  })
})

describe('调试输出', () => {
  it('打开、接管与帧处理不向控制台输出任何调试日志', async () => {
    const logSpy = vi.spyOn(console, 'log').mockImplementation(() => {})
    const { actions, state, gateway, handlers } = harness({}, async () => [SUMMARY({ id: 'ctr-term-1', own: true, attached: 1 })])
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    handlers('ctr-term-1')!.onFrame('ctr-term-1', { type: 'output', data: Uint8Array.of(1) })
    handlers('ctr-term-1')!.onClose('ctr-term-1', { code: 1006, reason: '' })
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    expect(state()).toBeDefined()
    expect(logSpy).not.toHaveBeenCalled()
    logSpy.mockRestore()
  })
})

describe('容器终端窗口的打开', () => {
  it('无会话则新建：打开者直接持有输入权，不发 claim', async () => {
    const { actions, state, gateway, adapter } = harness()
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    expect(adapter.listSessions).toHaveBeenCalledTimes(1)
    expect(adapter.connectTerminal).toHaveBeenCalledTimes(1)
    expect(adapter.attachTerminal).not.toHaveBeenCalled()
    expect(adapter.claimTerminalInput).not.toHaveBeenCalled()
    expect(state()).toMatchObject({ containerId: 'ctr-nginx-proxy', sessionId: 'new-ctr-nginx-proxy', status: 'connected', own: true, hasInput: true })
    console.log('CALLS', JSON.stringify({ configure: runtime.configure.mock.calls.length, setInput: runtime.setInput.mock.calls.length }))
    expect(runtime.setInput).toHaveBeenLastCalledWith(true)
  })

  it('恰有一条会话则接管：本次登录创建的在 attached 之后立即发送 claim（从别的视图手里拿走输入权）', async () => {
    const { actions, state, gateway, adapter, handlers } = harness({
      attach: async (sessionId: string) => ({
        id: sessionId, kind: 'container', containerId: 'ctr-nginx-proxy', user: 'root', hostLabel: 'nginx-proxy',
        from: 0, end: 0, truncated: false, prefixBytes: 0, cols: 100, rows: 30, attached: 2, input: false, own: true,
      }),
    }, async () => [SUMMARY({ id: 'ctr-term-1', own: true, attached: 1 })])
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    expect(adapter.attachTerminal).toHaveBeenCalledWith('ctr-term-1', 0, expect.anything())
    expect(adapter.connectTerminal).not.toHaveBeenCalled()
    expect(adapter.claimTerminalInput).toHaveBeenCalledExactlyOnceWith('ctr-term-1')
    expect(state()).toMatchObject({ sessionId: 'ctr-term-1', status: 'connected', own: true, claiming: true, attached: 2 })
    // 控制帧授予后提示态消失。
    handlers('ctr-term-1')!.onFrame('ctr-term-1', { type: 'control', input: true })
    expect(state()).toMatchObject({ hasInput: true, claiming: false })
    expect(runtime.setInput).toHaveBeenLastCalledWith(true)
  })

  it('attached 已授予输入权时不再重复 claim；非本次登录创建的会话只读接管且不发 claim', async () => {
    const granted = harness({}, async () => [SUMMARY({ id: 'ctr-term-1', own: true })])
    await granted.actions.state.openTerminal(granted.gateway, 'ctr-nginx-proxy')
    expect(granted.adapter.claimTerminalInput).not.toHaveBeenCalled()
    expect(granted.state()).toMatchObject({ hasInput: true, claiming: false })

    const foreign = harness({}, async () => [SUMMARY({ id: 'ctr-term-2', own: false })])
    foreign.adapter.attachTerminal.mockImplementation(async (sessionId: string) => ({
      id: sessionId, kind: 'container', containerId: 'ctr-nginx-proxy', user: 'root', hostLabel: 'nginx-proxy',
      from: 0, end: 0, truncated: false, prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: false, own: false,
    }))
    await foreign.actions.state.openTerminal(foreign.gateway, 'ctr-nginx-proxy')
    expect(foreign.adapter.attachTerminal).toHaveBeenCalledExactlyOnceWith('ctr-term-2', 0, expect.anything())
    expect(foreign.adapter.claimTerminalInput).not.toHaveBeenCalled()
    expect(foreign.state()).toMatchObject({ sessionId: 'ctr-term-2', status: 'connected', own: false, hasInput: false })
  })

  it('恰有一条才接管：同一容器有两条会话时改为新建', async () => {
    const { actions, state, gateway, adapter } = harness({}, async () => [
      SUMMARY({ id: 'ctr-term-1' }), SUMMARY({ id: 'ctr-term-2' }),
    ])
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    expect(adapter.connectTerminal).toHaveBeenCalledTimes(1)
    expect(adapter.attachTerminal).not.toHaveBeenCalled()
    expect(state()?.sessionId).toBe('new-ctr-nginx-proxy')
  })

  it('列表读取失败按无会话处理（新建），不影响打开', async () => {
    const listSessions = vi.fn(async (): Promise<readonly TerminalSessionSummary[]> => { throw new Error('本机终端不可用') })
    const { actions, state, gateway, adapter } = harness(undefined, listSessions)
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    expect(adapter.connectTerminal).toHaveBeenCalledTimes(1)
    expect(state()).toMatchObject({ status: 'connected' })
  })

  it('另开一条绕过列表直接在同一容器新建', async () => {
    const { actions, state, gateway, adapter } = harness({}, async () => [SUMMARY({ id: 'ctr-term-1', own: true })])
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    expect(state()?.sessionId).toBe('ctr-term-1')
    await actions.state.openAnotherTerminal(gateway, 'ctr-nginx-proxy')
    expect(adapter.connectTerminal).toHaveBeenCalledTimes(1)
    expect(adapter.attachTerminal).toHaveBeenCalledTimes(1)
    expect(state()).toMatchObject({ sessionId: 'new-ctr-nginx-proxy', status: 'connected' })
  })

  it('打开串行化：进行中的打开（含列表阶段）让后续调用复用同一承诺', async () => {
    const { actions, gateway, adapter } = harness()
    const first = actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    const second = actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    await Promise.all([first, second])
    expect(adapter.connectTerminal).toHaveBeenCalledTimes(1)
    expect(adapter.listSessions).toHaveBeenCalledTimes(1)
  })
})

describe('容器终端窗口的关闭与结束', () => {
  it('关闭只离开：断开连接但不结束会话', async () => {
    const { actions, state, gateway, adapter } = harness()
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    await actions.state.closeTerminal(gateway)
    expect(adapter.disconnectTerminal).toHaveBeenCalledExactlyOnceWith('new-ctr-nginx-proxy')
    expect(adapter.endTerminal).not.toHaveBeenCalled()
    expect(state()).toBeUndefined()
  })

  it('结束会话成功后清空窗口；失败保留窗口并显示「结束终端会话失败：{原因}」', async () => {
    const { actions, state, gateway, adapter } = harness()
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    adapter.endTerminal.mockRejectedValueOnce(new Error('面板正忙'))
    await actions.state.endTerminal(gateway)
    expect(adapter.endTerminal).toHaveBeenCalledExactlyOnceWith('new-ctr-nginx-proxy')
    expect(state()).toMatchObject({ status: 'disconnected', endError: '结束终端会话失败：面板正忙' })
    await actions.state.endTerminal(gateway)
    expect(adapter.endTerminal).toHaveBeenCalledTimes(2)
    expect(state()).toBeUndefined()
  })

  it('已结束的会话结束直接清空，不再调用 endTerminal', async () => {
    const { actions, state, gateway, adapter, handlers } = harness()
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    handlers('new-ctr-nginx-proxy')!.onFrame('new-ctr-nginx-proxy', { type: 'exit', exitCode: 0 })
    expect(state()).toMatchObject({ status: 'ended', errorMessage: '会话已退出（退出码 0）' })
    await actions.state.endTerminal(gateway)
    expect(adapter.endTerminal).not.toHaveBeenCalled()
    expect(state()).toBeUndefined()
  })
})

describe('容器终端窗口的帧与关闭码', () => {
  it('输出送运行实例、resized 不回发、peers 更新连接数、control 切换输入权', async () => {
    const { actions, state, gateway, adapter, handlers } = harness()
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    const id = 'new-ctr-nginx-proxy'
    handlers(id)!.onFrame(id, { type: 'output', data: Uint8Array.of(27, 91, 72) })
    expect(runtime.write).toHaveBeenCalledWith(Uint8Array.of(27, 91, 72))
    handlers(id)!.onFrame(id, { type: 'resized', cols: 132, rows: 43 })
    expect(runtime.applyRemoteSize).toHaveBeenCalledWith(132, 43)
    expect(adapter.resizeTerminal).not.toHaveBeenCalled()
    handlers(id)!.onFrame(id, { type: 'peers', attached: 3 })
    expect(state()).toMatchObject({ attached: 3 })
    handlers(id)!.onFrame(id, { type: 'control', input: false })
    expect(state()).toMatchObject({ hasInput: false, claiming: false })
    expect(runtime.setInput).toHaveBeenLastCalledWith(false)
  })

  it('exit 帧转已结束并显示退出码；4004 关闭转已结束并显示原因；其余关闭转已断开', async () => {
    const { actions, state, gateway, handlers } = harness()
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    const id = 'new-ctr-nginx-proxy'
    handlers(id)!.onFrame(id, { type: 'exit', exitCode: 7 })
    expect(state()).toMatchObject({ status: 'ended', errorMessage: '会话已退出（退出码 7）' })
    handlers(id)!.onClose(id, { code: 1006, reason: '' })
    expect(state()).toMatchObject({ status: 'ended' })

    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    handlers(id)!.onClose(id, { code: 4004, reason: '面板凭据已变更，终端会话已全部结束' })
    expect(state()).toMatchObject({ status: 'ended', errorMessage: '面板凭据已变更，终端会话已全部结束' })

    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    handlers(id)!.onClose(id, { code: 1008, reason: '同时接管的连接数已达上限（8）' })
    expect(state()).toMatchObject({ status: 'disconnected', errorMessage: '同时接管的连接数已达上限（8），请先在其他设备上离开这条会话' })
  })

  it('接管被 4004 拒绝：窗口立即转已结束并显示服务端原因', async () => {
    const listSessions = vi.fn(async () => [SUMMARY({ id: 'ctr-term-1', own: true })])
    const { actions, state, gateway, adapter } = harness(undefined, listSessions)
    adapter.attachTerminal.mockImplementation(async () => {
      throw Object.assign(new Error('终端会话已结束'), { code: 4004 })
    })
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    expect(state()).toMatchObject({ status: 'ended', errorMessage: '终端会话已结束' })
  })

  it('接管失败的回执显示原因，旧代次的迟到帧不作用', async () => {
    const listSessions = vi.fn(async () => [SUMMARY({ id: 'ctr-term-1', own: true })])
    const { actions, state, gateway, adapter } = harness(undefined, listSessions)
    adapter.attachTerminal.mockRejectedValue(new Error('终端连接中断'))
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    expect(state()).toMatchObject({ status: 'disconnected', errorMessage: '接管终端失败：终端连接中断' })
    // 迟到的帧与关闭不作用（会话仍在窗口名下但不再处理）。
    adapter.attachTerminal.mockResolvedValue({
      id: 'ctr-term-1', kind: 'container', containerId: 'ctr-nginx-proxy', user: 'root', hostLabel: 'nginx-proxy',
      from: 0, end: 0, truncated: false, prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: true, own: true,
    })
    actions.state.applyTerminalFrame('ctr-term-1', { type: 'output', data: Uint8Array.of(1) })
    actions.state.handleTerminalClose('ctr-term-1', { code: 1006, reason: '' })
    expect(state()).toMatchObject({ status: 'disconnected' })
  })
})

describe('容器终端窗口的输入权申请', () => {
  it('用户手势只对已连接、本次登录创建且未持有输入权的会话发送 claim', async () => {
    const { actions, state, gateway, adapter, handlers } = harness({
      attach: async (sessionId: string) => ({
        id: sessionId, kind: 'container', containerId: 'ctr-nginx-proxy', user: 'root', hostLabel: 'nginx-proxy',
        from: 0, end: 0, truncated: false, prefixBytes: 0, cols: 100, rows: 30, attached: 2, input: false, own: true,
      }),
    }, async () => [SUMMARY({ id: 'ctr-term-1', own: true })])
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    // attached 之后的立即 claim 已经发出一次。
    expect(adapter.claimTerminalInput).toHaveBeenCalledTimes(1)
    handlers('ctr-term-1')!.onFrame('ctr-term-1', { type: 'control', input: false })
    actions.state.requestClaim(gateway)
    expect(adapter.claimTerminalInput).toHaveBeenCalledTimes(2)
    expect(state()!.claiming).toBe(true)
    // 申请中不重复发送；已持有输入权不再发送。
    actions.state.requestClaim(gateway)
    expect(adapter.claimTerminalInput).toHaveBeenCalledTimes(2)
    handlers('ctr-term-1')!.onFrame('ctr-term-1', { type: 'control', input: true })
    actions.state.requestClaim(gateway)
    expect(adapter.claimTerminalInput).toHaveBeenCalledTimes(2)
  })

  it('非本次登录创建的会话不响应手势，只能经确认后的 claimForeign 申请', async () => {
    const { actions, state, gateway, adapter } = harness({
      attach: async (sessionId: string) => ({
        id: sessionId, kind: 'container', containerId: 'ctr-nginx-proxy', user: 'root', hostLabel: 'nginx-proxy',
        from: 0, end: 0, truncated: false, prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: false, own: false,
      }),
    }, async () => [SUMMARY({ id: 'ctr-term-1', own: false })])
    await actions.state.openTerminal(gateway, 'ctr-nginx-proxy')
    actions.state.requestClaim(gateway)
    expect(adapter.claimTerminalInput).not.toHaveBeenCalled()
    actions.state.claimForeign(gateway)
    expect(adapter.claimTerminalInput).toHaveBeenCalledExactlyOnceWith('ctr-term-1')
    expect(state()!.claiming).toBe(true)
  })
})
