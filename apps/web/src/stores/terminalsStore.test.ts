import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { HostTerminalHandlers, HostTerminalSessionInfo, TerminalAdapter, TerminalAttachInfo, TerminalSessionSummary } from '../contracts/adapters'
import { advanceAuthGeneration } from '../utils/authGeneration'
import { useTerminalsStore, sessionTabLabel, tabLabel, type HostTerminalSession } from './terminalsStore'
import { useSessionStore } from './sessionStore'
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

beforeEach(() => { useTerminalsStore.getState().resetLocal(); vi.clearAllMocks(); runtime.resumeOffsetValue = 0 })
afterEach(() => vi.useRealTimers())

const SUMMARY = (overrides: Partial<TerminalSessionSummary> & { id?: string } = {}): TerminalSessionSummary => ({
  id: 's1', kind: 'host', user: 'root', hostLabel: 'linux', createdAt: 1, lastActivityAt: 1,
  cols: 100, rows: 30, attached: 0, starting: false, own: true, ...overrides,
})

/** pty 假适配器：handlers 按会话 ID 登记，测试直接注入帧与关闭。 */
function fakePtyTerminal(overrides: Partial<TerminalAdapter> = {}) {
  const handlerMap = new Map<string, HostTerminalHandlers>()
  const adapter = {
    mode: 'pty' as const,
    connect: vi.fn<(handlers: HostTerminalHandlers) => Promise<HostTerminalSessionInfo>>(async handlers => {
      const info = { id: 'opened-1', kind: 'host' as const, user: 'root', hostLabel: 'linux' }
      handlerMap.set(info.id, handlers)
      return info
    }),
    attach: vi.fn<(sessionId: string, offset: number, handlers: HostTerminalHandlers) => Promise<TerminalAttachInfo>>(async (sessionId, _offset, handlers) => {
      handlerMap.set(sessionId, handlers)
      return { id: sessionId, kind: 'host', user: 'root', hostLabel: 'linux', from: 0, end: 0, truncated: false, prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: true, own: true }
    }),
    claimInput: vi.fn<(sessionId: string) => Promise<void>>(async () => {}),
    listSessions: vi.fn<() => Promise<readonly TerminalSessionSummary[]>>(async () => []),
    endSession: vi.fn<(sessionId: string) => Promise<void>>(async () => {}),
    sendInput: vi.fn<(sessionId: string, data: Uint8Array) => Promise<void>>(async () => {}),
    resize: vi.fn<(sessionId: string, cols: number, rows: number) => Promise<void>>(async () => {}),
    acknowledge: vi.fn<(sessionId: string, bytes: number) => void>(() => {}),
    disconnect: vi.fn<(sessionId: string) => Promise<void>>(async () => {}),
    cancelConnect: vi.fn<() => void>(() => {}),
  }
  // overrides 只补非 mock 成员；attach/connect 的返回值经 mock 方法调整，handlers 登记不受影响。
  Object.assign(adapter, overrides)
  return { adapter, handlers: (id: string) => handlerMap.get(id) }
}

/** 打开一条 pty 会话并结算到 connected，返回假适配器。 */
async function openPtySession(overrides: Partial<TerminalAdapter> = {}) {
  const { adapter, handlers } = fakePtyTerminal(overrides)
  const gateway = { ...createMockGateway(), terminals: adapter }
  await useTerminalsStore.getState().openSession(gateway)
  return { adapter, handlers, gateway, id: useTerminalsStore.getState().sessions[0]!.id }
}

const sessionOf = (id: string): HostTerminalSession => {
  const session = useTerminalsStore.getState().sessions.find(candidate => candidate.id === id)
  expect(session, `会话 ${id} 应存在`).toBeDefined()
  return session!
}

describe('会话标签与装饰', () => {
  it('容器会话加「容器 」前缀，非本次登录创建的会话加「（非本次登录）」后缀', () => {
    const sessions = [
      SUMMARY({ id: 'a' }),
      SUMMARY({ id: 'b', kind: 'container', containerId: 'ctr-1', user: 'ops', hostLabel: 'node-a' }),
      SUMMARY({ id: 'c', hostLabel: 'host-b', own: false }),
    ] as unknown as readonly HostTerminalSession[]
    expect(sessionTabLabel(sessions[0]!, sessions)).toBe('root@linux')
    expect(sessionTabLabel(sessions[1]!, sessions)).toBe('容器 ops@node-a')
    expect(sessionTabLabel(sessions[2]!, sessions)).toBe('root@host-b（非本次登录）')
  })
})

describe('进页列会话与接管', () => {
  it('进页先列后接：为没有本地连接的会话建立接管（最近活动优先），默认选中最近活动的一条且不发 claim，运行实例按 attached 补画面', async () => {
    const { adapter } = fakePtyTerminal()
    adapter.listSessions.mockResolvedValue([
      SUMMARY({ id: 'a', lastActivityAt: 10 }),
      SUMMARY({ id: 'b', lastActivityAt: 30 }),
      SUMMARY({ id: 'c', lastActivityAt: 20 }),
    ])
    adapter.attach.mockImplementation(async (sessionId: string) => ({
      id: sessionId, kind: 'host', user: 'root', hostLabel: 'linux', from: 0, end: 0, truncated: false,
      prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: sessionId !== 'b', own: sessionId !== 'b',
    }))
    const gateway = { ...createMockGateway(), terminals: adapter }
    await useTerminalsStore.getState().loadSessions(gateway)
    expect(adapter.attach.mock.calls.map(call => call[0])).toEqual(['b', 'c', 'a'])
    expect(adapter.attach.mock.calls.every(call => call[1] === 0)).toBe(true)
    expect(adapter.claimInput).not.toHaveBeenCalled()
    expect(useTerminalsStore.getState().activeId).toBe('b')
    expect(useTerminalsStore.getState().sessions).toHaveLength(3)
    expect(sessionOf('b')).toMatchObject({ status: 'connected', hasInput: false, own: false })
    expect(sessionOf('a')).toMatchObject({ status: 'connected', hasInput: true, own: true })
    expect(runtime.configure).toHaveBeenCalledTimes(3)
    expect(runtime.beginReplay).toHaveBeenCalledTimes(3)
    expect(runtime.beginReplay).toHaveBeenCalledWith(0, 0, 0, false, false)
    expect(runtime.setInput).toHaveBeenCalledWith(false)
  })

  it('attach 不抢占输入权：是否持有由服务端 attached.input 与 own 决定，store 不主动申请', async () => {
    const { adapter } = fakePtyTerminal()
    adapter.listSessions.mockResolvedValue([SUMMARY({ id: 'granted' }), SUMMARY({ id: 'readonly' })])
    adapter.attach.mockImplementation(async (sessionId: string) => ({
      id: sessionId, kind: 'host', user: 'root', hostLabel: 'linux', from: 0, end: 0, truncated: false,
      prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: sessionId === 'granted', own: true,
    }))
    const gateway = { ...createMockGateway(), terminals: adapter }
    await useTerminalsStore.getState().loadSessions(gateway)
    expect(sessionOf('granted')).toMatchObject({ hasInput: true })
    expect(sessionOf('readonly')).toMatchObject({ hasInput: false })
    expect(adapter.claimInput).not.toHaveBeenCalled()
  })

  it('列表读取失败保留已有标签并显示「读取终端会话列表失败」，重试成功后恢复', async () => {
    const opened = await openPtySession()
    opened.adapter.listSessions.mockRejectedValueOnce(new Error('本机终端不可用'))
    await useTerminalsStore.getState().loadSessions(opened.gateway)
    expect(useTerminalsStore.getState().listError).toBe('读取终端会话列表失败')
    expect(useTerminalsStore.getState().sessions).toHaveLength(1)
    expect(useTerminalsStore.getState().listError).toBeDefined()
    opened.adapter.listSessions.mockResolvedValue([SUMMARY({ id: opened.id })])
    await useTerminalsStore.getState().loadSessions(opened.gateway)
    expect(useTerminalsStore.getState().listError).toBeUndefined()
    expect(useTerminalsStore.getState().sessions).toHaveLength(1)
    // 已有本地连接的会话不重复接管。
    expect(opened.adapter.attach).not.toHaveBeenCalled()
  })

  it('空列表才自动新建：有会话或手动清空过全部标签时不再自动打开', async () => {
    const { adapter } = fakePtyTerminal()
    const gateway = { ...createMockGateway(), terminals: adapter }
    await useTerminalsStore.getState().loadSessions(gateway)
    expect(adapter.connect).toHaveBeenCalledTimes(1)
    adapter.connect.mockClear()
    adapter.listSessions.mockResolvedValue([SUMMARY({ id: 's1' })])
    await useTerminalsStore.getState().loadSessions(gateway)
    expect(adapter.connect).not.toHaveBeenCalled()
    useTerminalsStore.setState({ hasUserDismissed: true })
    adapter.listSessions.mockResolvedValue([])
    await useTerminalsStore.getState().loadSessions(gateway)
    expect(adapter.connect).not.toHaveBeenCalled()
  })

  it('手动重试接管到已结束的会话：适配层拒绝携带 4004，立即转已结束并显示服务端原因', async () => {
    const { adapter, handlers, gateway, id } = await openPtySession()
    // 关闭码在传输中丢失、会话实际已被结束：重新接管被拒绝，界面不停留在旧状态。
    adapter.attach.mockRejectedValue(Object.assign(new Error('终端会话已结束'), { code: 4004 }))
    handlers(id)!.onClose(id, { code: 1008, reason: '' })
    await useTerminalsStore.getState().retry(gateway, id)
    expect(sessionOf(id)).toMatchObject({ status: 'ended', errorMessage: '终端会话已结束' })
  })

  it('列表刷新同步会话元数据（own、连接数、启动中）', async () => {
    const { adapter, gateway, id } = await openPtySession()
    adapter.listSessions.mockResolvedValue([SUMMARY({ id, attached: 3, starting: true, own: true })])
    await useTerminalsStore.getState().loadSessions(gateway)
    expect(sessionOf(id)).toMatchObject({ attached: 3, starting: true, own: true, status: 'connected' })
  })
})

describe('输入权', () => {
  it('control 帧切换输入权并同步运行实例，claiming 随之清除', async () => {
    const { handlers, id } = await openPtySession()
    handlers(id)!.onFrame(id, { type: 'control', input: false })
    expect(sessionOf(id)).toMatchObject({ hasInput: false, claiming: false })
    expect(runtime.setInput).toHaveBeenLastCalledWith(false)
    handlers(id)!.onFrame(id, { type: 'control', input: true })
    expect(sessionOf(id)).toMatchObject({ hasInput: true, claiming: false })
    expect(runtime.setInput).toHaveBeenLastCalledWith(true)
  })

  it('点击标签切换才发 claim，进页默认选中不发；非本次登录创建的会话不响应切换', async () => {
    const { adapter } = fakePtyTerminal()
    const gateway = { ...createMockGateway(), terminals: adapter }
    adapter.listSessions.mockResolvedValue([SUMMARY({ id: 'mine' }), SUMMARY({ id: 'foreign', own: false })])
    adapter.attach.mockImplementation(async (sessionId: string) => ({
      id: sessionId, kind: 'host', user: 'root', hostLabel: 'linux', from: 0, end: 0, truncated: false,
      prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: false, own: sessionId === 'mine',
    }))
    await useTerminalsStore.getState().loadSessions(gateway)
    expect(adapter.claimInput).not.toHaveBeenCalled()
    useTerminalsStore.getState().selectAndClaim(gateway, 'foreign')
    expect(adapter.claimInput).not.toHaveBeenCalled()
    useTerminalsStore.getState().selectAndClaim(gateway, 'mine')
    expect(adapter.claimInput).toHaveBeenCalledExactlyOnceWith('mine')
    expect(sessionOf('mine').claiming).toBe(true)
  })

  it('申请输入权的守卫：只对已连接、本次登录创建且未持有输入权的会话发送', async () => {
    const { adapter, handlers, gateway, id } = await openPtySession()
    // 已持有输入权：不再申请。
    useTerminalsStore.getState().requestClaim(gateway, id)
    expect(adapter.claimInput).not.toHaveBeenCalled()
    handlers(id)!.onFrame(id, { type: 'control', input: false })
    useTerminalsStore.getState().requestClaim(gateway, id)
    expect(adapter.claimInput).toHaveBeenCalledExactlyOnceWith(id)
    expect(sessionOf(id).claiming).toBe(true)
    // 已在申请中：不重复发送。
    useTerminalsStore.getState().requestClaim(gateway, id)
    expect(adapter.claimInput).toHaveBeenCalledTimes(1)
    // 未连接的会话不申请。
    handlers(id)!.onFrame(id, { type: 'control', input: true })
    handlers(id)!.onClose(id, { code: 1008, reason: '面板会话已失效，连接已关闭' })
    adapter.claimInput.mockClear()
    useTerminalsStore.getState().requestClaim(gateway, id)
    expect(adapter.claimInput).not.toHaveBeenCalled()
  })

  it('非本次登录创建的会话只能经确认后的 claimForeign 申请输入权', async () => {
    const { adapter } = fakePtyTerminal()
    const gateway = { ...createMockGateway(), terminals: adapter }
    adapter.listSessions.mockResolvedValue([SUMMARY({ id: 'foreign', own: false })])
    adapter.attach.mockResolvedValue({
      id: 'foreign', kind: 'host', user: 'root', hostLabel: 'linux', from: 0, end: 0, truncated: false,
      prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: false, own: false,
    })
    await useTerminalsStore.getState().loadSessions(gateway)
    useTerminalsStore.getState().requestClaim(gateway, 'foreign')
    expect(adapter.claimInput).not.toHaveBeenCalled()
    useTerminalsStore.getState().claimForeign(gateway, 'foreign')
    expect(adapter.claimInput).toHaveBeenCalledExactlyOnceWith('foreign')
  })
})

describe('关闭与结束', () => {
  it('关闭标签调用 endSession 并移除标签', async () => {
    const { adapter, gateway, id } = await openPtySession()
    adapter.listSessions.mockClear()
    await useTerminalsStore.getState().closeSession(gateway, id)
    expect(adapter.endSession).toHaveBeenCalledExactlyOnceWith(id)
    expect(adapter.listSessions).toHaveBeenCalledTimes(1)
    expect(useTerminalsStore.getState().sessions).toEqual([])
    expect(useTerminalsStore.getState().hasUserDismissed).toBe(true)
  })

  it('ended 标签关闭直接移除，不再调用 endSession', async () => {
    const { adapter, handlers, gateway, id } = await openPtySession()
    handlers(id)!.onFrame(id, { type: 'exit', exitCode: 0 })
    expect(sessionOf(id).status).toBe('ended')
    await useTerminalsStore.getState().closeSession(gateway, id)
    expect(adapter.endSession).not.toHaveBeenCalled()
    expect(useTerminalsStore.getState().sessions).toEqual([])
  })

  it('结束失败保留标签并显示「结束终端会话失败：{原因}」，重试成功后移除', async () => {
    const { adapter, gateway, id } = await openPtySession()
    adapter.endSession.mockRejectedValueOnce(new Error('面板正忙'))
    await useTerminalsStore.getState().closeSession(gateway, id)
    expect(useTerminalsStore.getState().sessions).toHaveLength(1)
    expect(sessionOf(id)).toMatchObject({ endError: '结束终端会话失败：面板正忙' })
    await useTerminalsStore.getState().closeSession(gateway, id)
    expect(adapter.endSession).toHaveBeenCalledTimes(2)
    expect(useTerminalsStore.getState().sessions).toEqual([])
  })

  async function openWithForeignSessions() {
    const { adapter } = fakePtyTerminal()
    const gateway = { ...createMockGateway(), terminals: adapter }
    const rows = [SUMMARY({ id: 'mine' }), SUMMARY({ id: 'left-1', own: false, lastActivityAt: 9 }), SUMMARY({ id: 'left-2', own: false, lastActivityAt: 5 })]
    adapter.listSessions.mockResolvedValue(rows)
    adapter.attach.mockImplementation(async (sessionId: string) => ({
      id: sessionId, kind: 'host', user: 'root', hostLabel: 'linux', from: 0, end: 0, truncated: false,
      prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: false, own: sessionId === 'mine',
    }))
    await useTerminalsStore.getState().loadSessions(gateway)
    adapter.listSessions.mockClear()
    adapter.attach.mockClear()
    return { adapter, gateway, rows }
  }

  it('逐条结束非本次登录创建的会话，最后只刷新一次并保留本次登录的会话', async () => {
    const { adapter, gateway } = await openWithForeignSessions()
    adapter.listSessions.mockResolvedValue([SUMMARY({ id: 'mine' })])
    await useTerminalsStore.getState().endForeignSessions(gateway)
    expect(adapter.endSession.mock.calls.map(call => call[0])).toEqual(['left-1', 'left-2'])
    expect(adapter.listSessions).toHaveBeenCalledTimes(1)
    expect(useTerminalsStore.getState().sessions.map(session => session.id)).toEqual(['mine'])
  })

  it('关闭前的慢列表不能补接已关会话，也不能提前结束关闭后的刷新', async () => {
    const { adapter, gateway, rows } = await openWithForeignSessions()
    let old!: (items: TerminalSessionSummary[]) => void
    let latest!: (items: TerminalSessionSummary[]) => void
    adapter.listSessions
      .mockImplementationOnce(() => new Promise(resolve => { old = resolve }))
      .mockImplementationOnce(() => new Promise(resolve => { latest = resolve }))
    const store = useTerminalsStore.getState()
    const pending = store.loadSessions(gateway)
    await store.endForeignSessions(gateway)
    expect(adapter.listSessions).toHaveBeenCalledTimes(2)
    old(rows)
    await pending
    expect(adapter.attach).not.toHaveBeenCalled()
    expect(useTerminalsStore.getState().listing).toBe(true)
    latest([SUMMARY({ id: 'mine', attached: 4 })])
    await vi.waitFor(() => expect(useTerminalsStore.getState().listing).toBe(false))
    expect(useTerminalsStore.getState().sessions).toMatchObject([{ id: 'mine', attached: 4 }])
  })

  it('批量结束遇到失败仍继续，保留失败标签供单独重试', async () => {
    const { adapter, gateway } = await openWithForeignSessions()
    adapter.endSession.mockRejectedValueOnce(new Error('面板正忙'))
    adapter.listSessions.mockResolvedValueOnce([SUMMARY({ id: 'mine' }), SUMMARY({ id: 'left-1', own: false })])
      .mockResolvedValue([SUMMARY({ id: 'mine' })])
    const store = useTerminalsStore.getState()
    await store.endForeignSessions(gateway)
    expect(adapter.endSession.mock.calls.flat()).toEqual(['left-1', 'left-2'])
    expect(adapter.listSessions).toHaveBeenCalledTimes(1)
    expect(sessionOf('left-1')).toMatchObject({ status: 'disconnected', endError: '结束终端会话失败：面板正忙' })
    await store.closeSession(gateway, 'left-1')
    expect(useTerminalsStore.getState().sessions).toMatchObject([{ id: 'mine' }])
  })

  it('切换登录后旧批次不继续结束会话、移除同名标签或触发刷新', async () => {
    const { adapter, gateway, rows } = await openWithForeignSessions()
    let finish!: () => void
    adapter.endSession.mockImplementationOnce(() => new Promise(resolve => { finish = resolve }))
    const store = useTerminalsStore.getState()
    const closing = store.endForeignSessions(gateway)
    advanceAuthGeneration()
    store.resetLocal()
    await store.loadSessions(gateway)
    finish()
    await closing
    expect(adapter.endSession).toHaveBeenCalledExactlyOnceWith('left-1')
    expect(adapter.listSessions).toHaveBeenCalledTimes(1)
    expect(useTerminalsStore.getState().sessions).toHaveLength(rows.length)
  })

  it('登出只断开连接不结束会话', async () => {
    const { adapter, id } = await openPtySession()
    useSessionStore.setState({ phase: 'authed' })
    await useSessionStore.getState().logout({ ...createMockGateway(), terminals: adapter })
    expect(adapter.disconnect).toHaveBeenCalledWith(id)
    expect(adapter.endSession).not.toHaveBeenCalled()
    expect(useTerminalsStore.getState().sessions).toEqual([])
  })

  it('取消 connecting 后迟到 ready 不会复活已关闭会话', async () => {
    const base = createMockGateway()
    let ready!: (info: { id: string; kind: 'host'; user: string; hostLabel: string }) => void
    const disconnect = vi.fn(async () => {})
    const gateway = { ...base, terminals: { ...base.terminals, mode: 'pty' as const, connect: () => new Promise<{ id: string; kind: 'host'; user: string; hostLabel: string }>(resolve => { ready = resolve }), disconnect, sendInput: vi.fn(async () => {}), resize: vi.fn(async () => {}), acknowledge: vi.fn(), endSession: vi.fn(async () => {}), listSessions: vi.fn(async () => []) } }
    const opening = useTerminalsStore.getState().openSession(gateway)
    await useTerminalsStore.getState().closeSession(gateway, useTerminalsStore.getState().activeId!)
    ready({ id: 'stale', kind: 'host', user: 'root', hostLabel: 'linux' })
    await opening
    expect(useTerminalsStore.getState().sessions).toEqual([])
    expect(disconnect).toHaveBeenCalledWith('stale')
  })

  it('关闭旧标签不解除新连接的互斥，取消后的旧 rejection 不污染下一条连接', async () => {
    const base = createMockGateway()
    type Info = { id: string; kind: 'host'; user: string; hostLabel: string }
    let rejectOld!: (error: Error) => void
    let ready!: (info: Info) => void
    const connect = vi.fn<(_: HostTerminalHandlers) => Promise<Info>>()
      .mockResolvedValueOnce({ id: 'first', kind: 'host', user: 'root', hostLabel: 'linux' })
      .mockImplementationOnce(() => new Promise<Info>((_resolve, reject) => { rejectOld = reject }))
      .mockImplementationOnce(() => new Promise<Info>(resolve => { ready = resolve }))
    const gateway = { ...base, terminals: { ...base.terminals, connect, cancelConnect: vi.fn(), disconnect: vi.fn(async () => {}), endSession: vi.fn(async () => {}), listSessions: vi.fn(async () => []) } }
    await useTerminalsStore.getState().openSession(gateway)
    const old = useTerminalsStore.getState().openSession(gateway)
    const oldPendingId = useTerminalsStore.getState().activeId!
    await useTerminalsStore.getState().closeSession(gateway, 'first')
    expect(useTerminalsStore.getState().opening).toBe(true)
    await useTerminalsStore.getState().openSession(gateway)
    expect(connect).toHaveBeenCalledTimes(2)
    await useTerminalsStore.getState().closeSession(gateway, oldPendingId)
    const next = useTerminalsStore.getState().openSession(gateway)
    rejectOld(new Error('迟到的旧连接错误'))
    await old
    expect(useTerminalsStore.getState().opening).toBe(true)
    expect(useTerminalsStore.getState().sessions[0]?.status).toBe('connecting')
    ready({ id: 'fresh', kind: 'host', user: 'root', hostLabel: 'linux' })
    await next
    expect(useTerminalsStore.getState().sessions).toMatchObject([{ id: 'fresh', status: 'connected' }])
  })
})

describe('断线与自动重新接管', () => {
  it('1006 触发自动重新接管：退避 0.5/1/2/4/8/15 秒，第六次仍失败转已断开并显示原因', async () => {
    vi.useFakeTimers()
    const { adapter, handlers, id } = await openPtySession()
    runtime.resumeOffsetValue = 64
    adapter.attach.mockRejectedValue(new Error('终端连接中断'))
    handlers(id)!.onClose(id, { code: 1006, reason: '' })
    expect(sessionOf(id)).toMatchObject({ status: 'reconnecting' })
    await vi.advanceTimersByTimeAsync(500)
    expect(adapter.attach).toHaveBeenCalledTimes(1)
    expect(adapter.attach).toHaveBeenCalledWith(id, 64, expect.anything())
    await vi.advanceTimersByTimeAsync(1000)
    expect(adapter.attach).toHaveBeenCalledTimes(2)
    await vi.advanceTimersByTimeAsync(2000)
    expect(adapter.attach).toHaveBeenCalledTimes(3)
    await vi.advanceTimersByTimeAsync(4000)
    expect(adapter.attach).toHaveBeenCalledTimes(4)
    await vi.advanceTimersByTimeAsync(8000)
    expect(adapter.attach).toHaveBeenCalledTimes(5)
    expect(sessionOf(id).status).toBe('reconnecting')
    await vi.advanceTimersByTimeAsync(15_000)
    expect(adapter.attach).toHaveBeenCalledTimes(6)
    expect(sessionOf(id)).toMatchObject({ status: 'disconnected', errorMessage: '接管终端失败：终端连接中断' })
    await vi.advanceTimersByTimeAsync(60_000)
    expect(adapter.attach).toHaveBeenCalledTimes(6)
  })

  it('重连成功回到已连接：offset 取运行实例的已提交末端，已有持有者时只读回来', async () => {
    vi.useFakeTimers()
    const { adapter, handlers, id } = await openPtySession()
    runtime.resumeOffsetValue = 128
    adapter.attach.mockRejectedValueOnce(new Error('终端连接中断'))
    handlers(id)!.onClose(id, { code: 1011, reason: '' })
    adapter.attach.mockResolvedValue({
      id, kind: 'host', user: 'root', hostLabel: 'linux', from: 128, end: 128, truncated: false,
      prefixBytes: 0, cols: 100, rows: 30, attached: 2, input: false, own: true,
    })
    await vi.advanceTimersByTimeAsync(1500)
    expect(adapter.attach).toHaveBeenCalledWith(id, 128, expect.anything())
    expect(sessionOf(id)).toMatchObject({ status: 'connected', hasInput: false, attached: 2 })
    expect(runtime.setInput).toHaveBeenLastCalledWith(false)
    expect(runtime.beginReplay).toHaveBeenLastCalledWith(128, 128, 0, false, false)
  })

  it('登录代次变化立即停止重连', async () => {
    vi.useFakeTimers()
    const { adapter, handlers, id } = await openPtySession()
    handlers(id)!.onClose(id, { code: 1006, reason: '' })
    advanceAuthGeneration()
    await vi.advanceTimersByTimeAsync(500)
    expect(adapter.attach).not.toHaveBeenCalled()
  })

  it('登出清空会话并停止重连；清空后到达的旧帧与关闭不作用', async () => {
    vi.useFakeTimers()
    const { adapter, handlers, id } = await openPtySession()
    handlers(id)!.onClose(id, { code: 1006, reason: '' })
    useSessionStore.setState({ phase: 'authed' })
    await useSessionStore.getState().logout({ ...createMockGateway(), terminals: adapter })
    expect(useTerminalsStore.getState().sessions).toEqual([])
    await vi.advanceTimersByTimeAsync(60_000)
    expect(adapter.attach).not.toHaveBeenCalled()
    // 旧代次回执忽略：帧与关闭不再作用于任何会话。
    handlers(id)!.onFrame(id, { type: 'output', data: Uint8Array.of(1) })
    handlers(id)!.onClose(id, { code: 4004, reason: '终端会话已结束' })
    expect(useTerminalsStore.getState().sessions).toEqual([])
    expect(runtime.write).not.toHaveBeenCalled()
  })

  it('重连期间的接管被 4004 拒绝：立即转已结束并停止重试，不再烧完整退避', async () => {
    vi.useFakeTimers()
    const { adapter, handlers, id } = await openPtySession()
    // 会话已被另一设备结束：重新 attach 的 WS 在 attached 之前被 4004 关闭（拒绝携带服务端关闭码）。
    adapter.attach.mockRejectedValue(Object.assign(new Error('终端会话已结束'), { code: 4004 }))
    handlers(id)!.onClose(id, { code: 1006, reason: '' })
    expect(sessionOf(id)).toMatchObject({ status: 'reconnecting' })
    await vi.advanceTimersByTimeAsync(500)
    expect(sessionOf(id)).toMatchObject({ status: 'ended', errorMessage: '终端会话已结束' })
    // 不再排下一次：对已死会话只发出一次接管请求。
    await vi.advanceTimersByTimeAsync(60_000)
    expect(adapter.attach).toHaveBeenCalledTimes(1)
  })

  it('重连期间被 1008 拒绝：一律不自动重试，立即转已断开并显示可操作文案', async () => {
    vi.useFakeTimers()
    const { adapter, handlers, id } = await openPtySession()
    adapter.attach.mockRejectedValue(Object.assign(new Error('同时接管的连接数已达上限（8）'), { code: 1008 }))
    handlers(id)!.onClose(id, { code: 1006, reason: '' })
    await vi.advanceTimersByTimeAsync(500)
    expect(sessionOf(id)).toMatchObject({
      status: 'disconnected',
      errorMessage: '同时接管的连接数已达上限（8），请先在其他设备上离开这条会话',
    })
    await vi.advanceTimersByTimeAsync(60_000)
    expect(adapter.attach).toHaveBeenCalledTimes(1)
  })

  it('4004 关闭停止重连并转已结束', async () => {
    vi.useFakeTimers()
    const { adapter, handlers, id } = await openPtySession()
    adapter.attach.mockRejectedValue(new Error('终端连接中断'))
    handlers(id)!.onClose(id, { code: 1006, reason: '' })
    await vi.advanceTimersByTimeAsync(500)
    handlers(id)!.onClose(id, { code: 4004, reason: '终端会话已结束' })
    expect(sessionOf(id)).toMatchObject({ status: 'ended', errorMessage: '终端会话已结束' })
    await vi.advanceTimersByTimeAsync(60_000)
    expect(adapter.attach).toHaveBeenCalledTimes(1)
  })

  it('1008 不自动重试：转已断开并显示原因，手动重试重新接管', async () => {
    vi.useFakeTimers()
    const { adapter, handlers, gateway, id } = await openPtySession()
    handlers(id)!.onClose(id, { code: 1008, reason: '同时接管的连接数已达上限（8）' })
    expect(sessionOf(id)).toMatchObject({ status: 'disconnected', errorMessage: '同时接管的连接数已达上限（8），请先在其他设备上离开这条会话' })
    await vi.advanceTimersByTimeAsync(60_000)
    expect(adapter.attach).not.toHaveBeenCalled()
    adapter.attach.mockResolvedValue({
      id, kind: 'host', user: 'root', hostLabel: 'linux', from: 0, end: 0, truncated: false,
      prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: true, own: true,
    })
    await useTerminalsStore.getState().retry(gateway, id)
    expect(adapter.attach).toHaveBeenCalledExactlyOnceWith(id, 0, expect.anything())
    expect(sessionOf(id)).toMatchObject({ status: 'connected', hasInput: true })
  })

  it('exit 帧转已结束并显示退出码；随后到达的关闭不覆盖', async () => {
    const { handlers, id } = await openPtySession()
    handlers(id)!.onFrame(id, { type: 'exit', exitCode: 7 })
    expect(sessionOf(id)).toMatchObject({ status: 'ended', errorMessage: '会话已退出（退出码 7）' })
    handlers(id)!.onClose(id, { code: 1006, reason: '' })
    expect(sessionOf(id)).toMatchObject({ status: 'ended', errorMessage: '会话已退出（退出码 7）' })
  })
})

describe('新建与帧', () => {
  it('打开成功后持有输入权并告知运行实例', async () => {
    const { adapter, id } = await openPtySession()
    expect(adapter.connect).toHaveBeenCalledTimes(1)
    expect(sessionOf(id)).toMatchObject({ status: 'connected', hasInput: true, own: true })
    expect(runtime.configure).toHaveBeenCalledTimes(1)
    expect(runtime.setInput).toHaveBeenCalledWith(true)
  })

  it('打开超额显示可操作文案，存在非本次登录创建的会话时追加条数', async () => {
    const { adapter } = fakePtyTerminal()
    adapter.listSessions.mockResolvedValue([SUMMARY({ id: 'left', own: false })])
    adapter.attach.mockResolvedValue({
      id: 'left', kind: 'host', user: 'root', hostLabel: 'linux', from: 0, end: 0, truncated: false,
      prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: false, own: false,
    })
    adapter.connect.mockRejectedValue(new Error('并发终端会话已达上限（5）'))
    const gateway = { ...createMockGateway(), terminals: adapter }
    await useTerminalsStore.getState().loadSessions(gateway)
    await useTerminalsStore.getState().openSession(gateway)
    expect(useTerminalsStore.getState().sessions.at(-1)).toMatchObject({
      status: 'disconnected',
      errorMessage: '并发终端会话已达上限（5），请先结束不再使用的会话，其中 1 条不是本次登录创建的',
    })
    adapter.listSessions.mockResolvedValue([])
    adapter.connect.mockRejectedValue(new Error('并发终端会话已达上限（5）'))
    useTerminalsStore.getState().resetLocal()
    await useTerminalsStore.getState().openSession({ ...createMockGateway(), terminals: adapter })
    expect(useTerminalsStore.getState().sessions[0]).toMatchObject({
      status: 'disconnected',
      errorMessage: '并发终端会话已达上限（5），请先结束不再使用的会话',
    })
  })

  it('接管超额文案映射为可操作提示', async () => {
    const { adapter, handlers, gateway, id } = await openPtySession()
    adapter.attach.mockRejectedValue(new Error('同时接管的连接数已达上限（8）'))
    handlers(id)!.onClose(id, { code: 1008, reason: '' })
    await useTerminalsStore.getState().retry(gateway, id)
    expect(sessionOf(id)).toMatchObject({
      status: 'disconnected',
      errorMessage: '同时接管的连接数已达上限（8），请先在其他设备上离开这条会话',
    })
  })

  it('ready Promise 结算前收到的输出按顺序应用，断线进入自动重新接管并恢复到同一会话', async () => {
    vi.useFakeTimers()
    const base = createMockGateway()
    const early = Uint8Array.of(27, 91, 72)
    let sessionHandlers!: HostTerminalHandlers
    const terminals: TerminalAdapter = {
      mode: 'pty',
      connect: async handlers => { sessionHandlers = handlers; return { id: 'early', kind: 'host', user: 'root', hostLabel: 'linux' } },
      attach: vi.fn(async (sessionId: string): Promise<TerminalAttachInfo> => ({
        id: sessionId, kind: 'host', user: 'root', hostLabel: 'linux', from: 3, end: 3, truncated: false,
        prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: true, own: true,
      })),
      claimInput: vi.fn(async () => {}),
      listSessions: vi.fn(async () => []),
      endSession: vi.fn(async () => {}),
      sendInput: vi.fn(async () => {}),
      resize: vi.fn(async () => {}),
      acknowledge: vi.fn(),
      disconnect: vi.fn(async () => {}),
    }
    await useTerminalsStore.getState().openSession({ ...base, terminals })
    sessionHandlers.onFrame('early', { type: 'output', data: early })
    expect(runtime.write).toHaveBeenCalledWith(early)
    sessionHandlers.onClose('early', { code: 1006, reason: '' })
    expect(useTerminalsStore.getState().sessions[0]).toMatchObject({ status: 'reconnecting' })
    await vi.advanceTimersByTimeAsync(500)
    expect(useTerminalsStore.getState().sessions[0]).toMatchObject({ id: 'early', status: 'connected' })
  })

  it('resized 帧交给运行实例且不回发 resize；peers 帧更新连接数', async () => {
    const { adapter, handlers, id } = await openPtySession()
    handlers(id)!.onFrame(id, { type: 'resized', cols: 132, rows: 43 })
    expect(runtime.applyRemoteSize).toHaveBeenCalledWith(132, 43)
    expect(adapter.resize).not.toHaveBeenCalled()
    handlers(id)!.onFrame(id, { type: 'peers', attached: 3 })
    expect(sessionOf(id).attached).toBe(3)
  })

  it('需要重绘与不再提示', async () => {
    const { id } = await openPtySession()
    useTerminalsStore.getState().markRedrawNeeded(id)
    expect(sessionOf(id).needsRedraw).toBe(true)
    useTerminalsStore.getState().clearRedraw(id)
    expect(sessionOf(id).needsRedraw).toBe(false)
  })

  it('打开、选择和确认关闭独立会话，最后关闭后保持空态', async () => {
    const gateway = createMockGateway()
    await useTerminalsStore.getState().openSession(gateway)
    await useTerminalsStore.getState().openSession(gateway)
    const [first, second] = useTerminalsStore.getState().sessions
    expect(first!.id).not.toBe(second!.id)
    expect(tabLabel(first!, useTerminalsStore.getState().sessions)).toContain('1')
    useTerminalsStore.getState().selectSession(first!.id)
    expect(useTerminalsStore.getState().activeId).toBe(first!.id)
    await useTerminalsStore.getState().closeSession(gateway, first!.id)
    await useTerminalsStore.getState().closeSession(gateway, second!.id)
    expect(useTerminalsStore.getState().hasUserDismissed).toBe(true)
  })

  it('字节送入对应运行实例，不在 zustand 保存输出或历史', async () => {
    const { handlers, id } = await openPtySession()
    const bytes = Uint8Array.of(27, 91, 72)
    handlers(id)!.onFrame(id, { type: 'output', data: bytes })
    expect(runtime.write).toHaveBeenCalledWith(bytes)
    expect(sessionOf(id)).not.toHaveProperty('lines')
    expect(sessionOf(id)).not.toHaveProperty('history')
  })
})
