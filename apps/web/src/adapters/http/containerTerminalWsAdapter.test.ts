import { afterEach, describe, expect, it, vi } from 'vitest'
import { createContainerTerminalWsAdapter } from './containerTerminalWsAdapter'
import { createTerminalWsAdapter } from './terminalWsAdapter'
import { TestTerminalSocket } from './terminalTestSocket'

const SESSION = '0f1e2d3c-4b5a-4c9d-8e7f-0a1b2c3d4e5f'
const OPEN = JSON.stringify({ type: 'open' })
const jsonResponse = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })

afterEach(() => { vi.unstubAllGlobals() })

describe('容器终端协议 v3 接线', () => {
  it('容器端点首帧必为 open：对容器 ID 编码，复用原始字节、resize 与 ack 协议', async () => {
    let socket!: TestTerminalSocket
    const adapter = createContainerTerminalWsAdapter(url => socket = new TestTerminalSocket(url))
    const onFrame = vi.fn()
    const pending = adapter.connectTerminal('container/one', { onFrame, onClose: vi.fn() })
    expect(socket.url).toContain('/containers/container%2Fone/terminal?protocol=3')
    socket.open()
    expect(socket.sent).toEqual([OPEN])
    socket.ready('ctr-session', { kind: 'container', containerId: 'container/one' })
    const session = await pending
    expect(session).toEqual({ id: 'ctr-session', kind: 'container', containerId: 'container/one', user: 'root', hostLabel: 'host' })
    await adapter.sendTerminalInput(session.id, Uint8Array.of(27, 91, 65))
    await adapter.resizeTerminal(session.id, 80, 24)
    adapter.acknowledgeTerminal(session.id, 3)
    expect(socket.sent.slice(1)).toEqual([Uint8Array.of(27, 91, 65), JSON.stringify({ type: 'resize', cols: 80, rows: 24 }), JSON.stringify({ type: 'ack', bytes: 3 })])
    socket.emit('message', { data: new Uint8Array([27, 91, 72]).buffer })
    for (const frame of [{ type: 'resized', cols: 90, rows: 30 }, { type: 'peers', attached: 2 }, { type: 'control', input: false }]) socket.text(JSON.stringify(frame))
    expect(onFrame.mock.calls.map(call => call[1])).toEqual([
      { type: 'output', data: Uint8Array.from([27, 91, 72]) },
      { type: 'resized', cols: 90, rows: 30 },
      { type: 'peers', attached: 2 },
      { type: 'control', input: false },
    ])
    adapter.reset()
  })

  it('attachTerminal 走统一端点：首帧为 attach，之后输入、尺寸、确认与 claim 都走这条连接', async () => {
    const urls: string[] = []
    const sockets: TestTerminalSocket[] = []
    const adapter = createContainerTerminalWsAdapter(url => { const socket = new TestTerminalSocket(url); urls.push(url); sockets.push(socket); return socket })
    const onFrame = vi.fn(), onClose = vi.fn()
    const pending = adapter.attachTerminal(SESSION, 300, { onFrame, onClose })
    expect(urls).toHaveLength(1)
    expect(urls[0]).toContain('/api/terminals/ws?protocol=3')
    expect(urls[0]).not.toContain('/api/docker/')
    expect(urls[0]).not.toContain(SESSION)
    const socket = sockets[0]!
    expect(socket.sent).toEqual([])
    socket.open()
    expect(socket.sent).toEqual([JSON.stringify({ type: 'attach', session: SESSION, offset: 300 })])
    socket.attached(SESSION, { from: 300, end: 512, input: false, own: false, prefixBytes: 0 }, { kind: 'container', containerId: 'ctr-1' })
    const info = await pending
    expect(info).toMatchObject({ id: SESSION, kind: 'container', containerId: 'ctr-1', from: 300, end: 512, truncated: false, prefixBytes: 0, input: false, own: false })
    socket.emit('message', { data: new Uint8Array([1, 2, 3]).buffer })
    expect(onFrame).toHaveBeenCalledWith(SESSION, { type: 'output', data: Uint8Array.from([1, 2, 3]) })
    await adapter.sendTerminalInput(SESSION, Uint8Array.of(3))
    await adapter.resizeTerminal(SESSION, 90, 30)
    adapter.acknowledgeTerminal(SESSION, 3)
    await adapter.claimTerminalInput(SESSION)
    expect(socket.sent.slice(1)).toEqual([
      Uint8Array.of(3), JSON.stringify({ type: 'resize', cols: 90, rows: 30 }), JSON.stringify({ type: 'ack', bytes: 3 }), JSON.stringify({ type: 'claim' }),
    ])
    socket.text(JSON.stringify({ type: 'control', input: true }))
    expect(onFrame).toHaveBeenLastCalledWith(SESSION, { type: 'control', input: true })
    // 关闭只离开这条连接。
    await adapter.disconnectTerminal(SESSION)
    expect(socket.closed?.code).toBe(1000)
    expect(onClose).not.toHaveBeenCalled()
    await expect(adapter.sendTerminalInput(SESSION, Uint8Array.of(3))).rejects.toThrow('终端会话不存在')
  })

  it('attachTerminal 的升级失败读取终端片的 status，而不是容器片的', async () => {
    const fetchMock = vi.fn(async (_url: string, _init?: RequestInit) => jsonResponse({ error: '终端不可用' }, 503))
    vi.stubGlobal('fetch', fetchMock)
    let socket!: TestTerminalSocket
    const adapter = createContainerTerminalWsAdapter(url => socket = new TestTerminalSocket(url))
    const pending = adapter.attachTerminal(SESSION, 0, { onFrame: vi.fn(), onClose: vi.fn() })
    const rejected = expect(pending).rejects.toThrow('终端不可用')
    socket.close(1006)
    await rejected
    expect(fetchMock.mock.calls.map(call => call[0])).toEqual(['/api/terminals/status'])
  })

  it('endTerminal 与 terminals.endSession 调用同一个 REST 端点，404 视为已结束而不当作失败', async () => {
    const fetchMock = vi.fn(async (_url: string, _init?: RequestInit) => jsonResponse({ ok: true }))
    vi.stubGlobal('fetch', fetchMock)
    const container = createContainerTerminalWsAdapter()
    await expect(container.endTerminal(SESSION)).resolves.toBeUndefined()
    const kill = { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ session: SESSION }), signal: expect.any(AbortSignal) }
    expect(fetchMock).toHaveBeenCalledWith('/api/terminals/sessions/kill', kill)
    await expect(createTerminalWsAdapter().endSession(SESSION)).resolves.toBeUndefined()
    expect(fetchMock).toHaveBeenLastCalledWith('/api/terminals/sessions/kill', kill)

    fetchMock.mockResolvedValue(jsonResponse({ error: '终端会话不存在或已结束' }, 404))
    await expect(container.endTerminal(SESSION)).resolves.toBeUndefined()
    fetchMock.mockResolvedValue(jsonResponse({ error: '请求来源不允许' }, 403))
    await expect(container.endTerminal(SESSION)).rejects.toThrow('请求来源不允许')
    fetchMock.mockResolvedValue(jsonResponse({ error: '面板正在维护' }, 409))
    await expect(container.endTerminal(SESSION)).rejects.toThrow('面板正在维护')
    fetchMock.mockRejectedValue(new TypeError('Failed to fetch'))
    await expect(container.endTerminal(SESSION)).rejects.toThrow('面板服务不可达')
  })

  it('取消 connecting 会话（含接管中）立即拒绝 pending Promise', async () => {
    const sockets: TestTerminalSocket[] = []
    const adapter = createContainerTerminalWsAdapter(url => { const socket = new TestTerminalSocket(url); sockets.push(socket); return socket })
    const pending = adapter.connectTerminal('one', { onFrame: vi.fn(), onClose: vi.fn() })
    const rejected = expect(pending).rejects.toThrow('连接容器终端失败')
    adapter.cancelTerminalConnect()
    await rejected
    expect(sockets[0]!.closed?.code).toBe(1000)
    const attachPending = adapter.attachTerminal(SESSION, 0, { onFrame: vi.fn(), onClose: vi.fn() })
    const attachRejected = expect(attachPending).rejects.toThrow()
    adapter.cancelTerminalConnect()
    await attachRejected
    expect(sockets[1]!.closed?.code).toBe(1000)
  })
})
