import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { createTerminalWsAdapter, parseTerminalSessionList } from './terminalWsAdapter'
import { TestTerminalSocket } from './terminalTestSocket'
import { captureAuthGeneration, advanceAuthGeneration } from '../../utils/authGeneration'
import { setUnauthorizedListener } from './unauthorized'

const SESSION = '0f1e2d3c-4b5a-4c9d-8e7f-0a1b2c3d4e5f'
const OPEN = JSON.stringify({ type: 'open' })
const jsonResponse = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })
const summary = (fields: Record<string, unknown> = {}) => ({
  id: 'a', kind: 'host', user: 'root', hostLabel: 'host', createdAt: 1, lastActivityAt: 2,
  cols: 100, rows: 30, attached: 1, starting: false, own: true, ...fields,
})

let sockets: TestTerminalSocket[]
const make = () => createTerminalWsAdapter(url => { const socket = new TestTerminalSocket(url); sockets.push(socket); return socket })
beforeEach(() => { sockets = [] })
afterEach(() => { vi.unstubAllGlobals(); setUnauthorizedListener(() => {}) })

describe('终端协议 v3', () => {
  it('请求带 protocol=3，打开后立即发首帧 open；输入输出保留二进制及控制字节，显式 resize 和消费确认', async () => {
    const adapter = make()
    const onFrame = vi.fn()
    const connecting = adapter.connect({ onFrame, onClose: vi.fn() })
    const socket = sockets[0]!
    expect(socket.url).toContain('/api/terminals/ws?protocol=3')
    expect(socket.binaryType).toBe('arraybuffer')
    expect(socket.sent).toEqual([])
    socket.open()
    expect(socket.sent).toEqual([OPEN])
    socket.ready('s1')
    // 重复到达的 open 事件不重发首帧：连接上恰好一个 open。
    expect(socket.sent).toEqual([OPEN])
    const session = await connecting
    expect(session).toEqual({ id: 's1', kind: 'host', user: 'root', hostLabel: 'host' })
    const data = new TextEncoder().encode('中文\x1b[31m\r\n\x03')
    await adapter.sendInput(session.id, data)
    expect([...(socket.sent[1] as Uint8Array)]).toEqual([...data])
    socket.emit('message', { data: new Uint8Array(data).buffer })
    expect(onFrame).toHaveBeenCalledWith(session.id, { type: 'output', data: expect.any(Uint8Array) })
    expect([...onFrame.mock.calls[0]![1].data]).toEqual([...data])
    await adapter.resize(session.id, 120, 40)
    adapter.acknowledge(session.id, data.length)
    expect(socket.sent.slice(2)).toEqual([JSON.stringify({ type: 'resize', cols: 120, rows: 40 }), JSON.stringify({ type: 'ack', bytes: data.length })])
    await adapter.disconnect(session.id)
    await expect(adapter.sendInput(session.id, data)).rejects.toThrow('终端会话不存在')
  })
  it('ready 交代会话类别与容器标识', async () => {
    const adapter = make()
    const host = adapter.connect({ onFrame: vi.fn(), onClose: vi.fn() })
    sockets.at(-1)!.ready('h1', { containerId: 'must-not-leak-to-host' })
    // 本机会话不带容器标识，即使服务端多给了字段。
    expect(await host).toEqual({ id: 'h1', kind: 'host', user: 'root', hostLabel: 'host' })
    const container = adapter.connect({ onFrame: vi.fn(), onClose: vi.fn() })
    sockets.at(-1)!.ready('c1', { kind: 'container', containerId: 'ctr-1' })
    expect(await container).toEqual({ id: 'c1', kind: 'container', containerId: 'ctr-1', user: 'root', hostLabel: 'host' })
  })
  it('大粘贴按 32KiB 分帧，所有字节保持顺序', async () => {
    const adapter = make()
    const connect = adapter.connect({ onFrame: vi.fn(), onClose: vi.fn() })
    sockets[0]!.ready()
    const session = await connect
    const data = Uint8Array.from({ length: 70_000 }, (_, index) => index % 256)
    await adapter.sendInput(session.id, data)
    const chunks = sockets[0]!.sent.slice(1) as Uint8Array[]
    expect(chunks.map(chunk => chunk.length)).toEqual([32768, 32768, 4464])
    expect(Uint8Array.from(chunks.flatMap(chunk => [...chunk]))).toEqual(data)
    adapter.reset()
  })
  it('取消连接立即结算，迟到的打开与 ready 不恢复；退出和关闭只投递到自己的会话', async () => {
    const adapter = make()
    const pending = adapter.connect({ onFrame: vi.fn(), onClose: vi.fn() })
    const rejected = expect(pending).rejects.toThrow('连接本机终端失败')
    adapter.cancelConnect?.()
    await rejected
    sockets[0]!.ready('stale')
    // 已取消的连接打开后不再发首帧。
    expect(sockets[0]!.sent).toEqual([])
    const onFrame = vi.fn(), onClose = vi.fn()
    const next = adapter.connect({ onFrame, onClose })
    sockets[1]!.ready('fresh')
    await next
    sockets[1]!.emit('message', { data: JSON.stringify({ type: 'exit', exitCode: 7 }) })
    sockets[1]!.close(4000, '')
    expect(onFrame).toHaveBeenCalledWith('fresh', { type: 'exit', exitCode: 7 })
    expect(onClose).toHaveBeenCalledWith('fresh', { code: 4000, reason: '' })
  })
  it('拒绝旧协议首帧、与连接方式不符的首帧和指向别的会话的 attached', async () => {
    const adapter = make()
    // v2 的 ready 在 v3 客户端下是无效首帧。
    const stale = adapter.connect({ onFrame: vi.fn(), onClose: vi.fn() })
    const staleRejected = expect(stale).rejects.toThrow()
    sockets[0]!.text(JSON.stringify({ type: 'ready', protocol: 2, session: { id: 'old', user: 'root', hostLabel: 'host' } }))
    await staleRejected
    expect(sockets[0]!.closed).toBeDefined()
    // open 的连接只认 ready：收到 attached 即无效。
    const opened = adapter.connect({ onFrame: vi.fn(), onClose: vi.fn() })
    const openedRejected = expect(opened).rejects.toThrow()
    sockets[1]!.attached('x1')
    await openedRejected
    // attach 的连接只认 attached：收到 ready 即无效。
    const attached = adapter.attach(SESSION, 0, { onFrame: vi.fn(), onClose: vi.fn() })
    const attachedRejected = expect(attached).rejects.toThrow()
    sockets[2]!.ready(SESSION)
    await attachedRejected
    // attached 交代的会话不是请求接管的那一条：不能把别的会话当成本会话。
    const onFrame = vi.fn(), onClose = vi.fn()
    const mismatched = adapter.attach(SESSION, 0, { onFrame, onClose })
    const mismatchedRejected = expect(mismatched).rejects.toThrow()
    sockets[3]!.attached('another-session')
    await mismatchedRejected
    expect(onFrame).not.toHaveBeenCalled()
    expect(onClose).not.toHaveBeenCalled()
    expect(sockets[3]!.closed).toBeDefined()
    adapter.reset()
  })
  it('ready／attached 前字节、无效 JSON、超大输出与积压输入均关闭连接', async () => {
    const adapter = make()
    for (const frame of [new Uint8Array([3]).buffer, '[]', '{']) {
      const pending = adapter.connect({ onFrame: vi.fn(), onClose: vi.fn() })
      const socket = sockets.at(-1)!
      const rejected = expect(pending).rejects.toThrow()
      socket.open()
      socket.emit('message', { data: frame })
      await rejected
      expect(socket.closed?.code).toBe(1008)
    }
    const attachPending = adapter.attach(SESSION, 0, { onFrame: vi.fn(), onClose: vi.fn() })
    const attachSocket = sockets.at(-1)!
    const attachRejected = expect(attachPending).rejects.toThrow()
    attachSocket.open()
    attachSocket.emit('message', { data: new Uint8Array([3]).buffer })
    await attachRejected
    expect(attachSocket.closed?.code).toBe(1008)
    const onFrame = vi.fn()
    const connected = adapter.connect({ onFrame, onClose: vi.fn() })
    sockets.at(-1)!.ready('large-output')
    await connected
    sockets.at(-1)!.emit('message', { data: new Uint8Array(32769).buffer })
    expect(onFrame).not.toHaveBeenCalled()
    expect(sockets.at(-1)!.closed?.code).toBe(1008)
    const next = adapter.connect({ onFrame, onClose: vi.fn() })
    const socket = sockets.at(-1)!
    socket.ready('full-input')
    const session = await next
    socket.bufferedAmount = 1024 * 1024
    await expect(adapter.sendInput(session.id, Uint8Array.of(3))).rejects.toThrow('终端输入发送缓冲区已满')
    expect(socket.closed?.code).toBe(1008)
    expect(socket.sent).toEqual([OPEN])
  })
  it('升级失败读取已鉴权 status 的中文原因；接管的升级失败同样读终端片的 status', async () => {
    const fetchMock = vi.fn(async (_url: string, _init?: RequestInit) => jsonResponse({ error: '终端不可用' }, 503))
    vi.stubGlobal('fetch', fetchMock)
    const adapter = make()
    const pending = adapter.connect({ onFrame: vi.fn(), onClose: vi.fn() })
    const rejected = expect(pending).rejects.toThrow('终端不可用')
    sockets[0]!.close(1006)
    await rejected
    const attachPending = adapter.attach(SESSION, 0, { onFrame: vi.fn(), onClose: vi.fn() })
    const attachRejected = expect(attachPending).rejects.toThrow('终端不可用')
    sockets[1]!.close(1006)
    await attachRejected
    expect(fetchMock.mock.calls.map(call => call[0])).toEqual(['/api/terminals/status', '/api/terminals/status'])
  })
})

describe('接管现有会话', () => {
  const attachFrame = (offset: number) => JSON.stringify({ type: 'attach', session: SESSION, offset })
  it('走统一端点并在打开后立即发首帧，offset 原样带上，会话 ID 不进 URL；attached 的字段原样交出', async () => {
    const adapter = make()
    const onFrame = vi.fn(), onClose = vi.fn()
    const pending = adapter.attach(SESSION, 4096, { onFrame, onClose })
    const socket = sockets[0]!
    expect(socket.url).toContain('/api/terminals/ws?protocol=3')
    expect(socket.url).not.toContain(SESSION)
    expect(socket.binaryType).toBe('arraybuffer')
    expect(socket.sent).toEqual([])
    socket.open()
    expect(socket.sent).toEqual([attachFrame(4096)])
    socket.attached(SESSION, {
      from: 6000, end: 9000, truncated: true, prefixBytes: 12, cols: 120, rows: 40, attached: 3, input: false, own: false,
    }, { kind: 'container', containerId: 'ctr-1', user: 'ops', hostLabel: 'node-a' })
    const info = await pending
    expect(info).toEqual({
      id: SESSION, kind: 'container', containerId: 'ctr-1', user: 'ops', hostLabel: 'node-a',
      from: 6000, end: 9000, truncated: true, prefixBytes: 12, cols: 120, rows: 40, attached: 3, input: false, own: false,
    })
    expect(onClose).not.toHaveBeenCalled()
    // 接管后的输入、尺寸与确认都走这条连接。
    await adapter.sendInput(SESSION, Uint8Array.of(3))
    await adapter.resize(SESSION, 110, 33)
    adapter.acknowledge(SESSION, 5)
    expect(socket.sent.slice(1)).toEqual([Uint8Array.of(3), JSON.stringify({ type: 'resize', cols: 110, rows: 33 }), JSON.stringify({ type: 'ack', bytes: 5 })])
    // 另一条接管：持有输入权、本次登录创建，同样原样交出。
    const next = adapter.attach(SESSION, 0, { onFrame: vi.fn(), onClose: vi.fn() })
    sockets[1]!.attached(SESSION, { from: 0, end: 0, prefixBytes: 0, input: true, own: true })
    expect(await next).toMatchObject({ id: SESSION, from: 0, end: 0, truncated: false, prefixBytes: 0, input: true, own: true })
    adapter.reset()
  })
  it('非法的会话标识或偏移不建立连接，直接拒绝', async () => {
    const adapter = make()
    for (const offset of [-1, 1.5, Number.NaN, Number.POSITIVE_INFINITY, 2 ** 53]) {
      await expect(adapter.attach(SESSION, offset, { onFrame: vi.fn(), onClose: vi.fn() })).rejects.toThrow('终端接管偏移无效')
    }
    await expect(adapter.attach('', 0, { onFrame: vi.fn(), onClose: vi.fn() })).rejects.toThrow()
    expect(sockets).toEqual([])
  })
  it('形状不符的 attached 不结算：偏移、尺寸、布尔字段与协议号逐项校验', async () => {
    const adapter = make()
    const valid = { from: 0, end: 0, truncated: false, prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: false, own: true }
    const invalid: Array<Record<string, unknown>> = [
      { from: -1 }, { from: 1.5 }, { end: -1 }, { from: 10, end: 5 }, { prefixBytes: -1 }, { prefixBytes: 1.5 },
      { cols: 0 }, { rows: 1001 }, { cols: 80.5 }, { attached: -1 }, { attached: 1.5 },
      { truncated: 'false' }, { input: 0 }, { own: undefined }, { own: 'true' }, { protocol: 2 },
      // 非本次登录创建的会话不可能随接管直接持有输入权：这样的回执与协议矛盾，不结算。
      { own: false, input: true },
      { session: { id: SESSION, kind: 'screen', user: 'root', hostLabel: 'host' } },
      { session: { id: SESSION, kind: 'host', user: 'root', hostLabel: 'host', containerId: 7 } },
    ]
    for (const fields of invalid) {
      const onFrame = vi.fn(), onClose = vi.fn()
      const pending = adapter.attach(SESSION, 0, { onFrame, onClose })
      const socket = sockets.at(-1)!
      const rejected = expect(pending).rejects.toThrow()
      socket.open()
      socket.text(JSON.stringify({ type: 'attached', protocol: 3, session: { id: SESSION, kind: 'host', user: 'root', hostLabel: 'host' }, ...valid, ...fields }))
      await rejected
      expect(onFrame).not.toHaveBeenCalled()
      expect(onClose).not.toHaveBeenCalled()
      expect(socket.closed, JSON.stringify(fields)).toBeDefined()
    }
    adapter.reset()
  })
  it('prefixBytes 大于 0 时第一个二进制消息长度不符即 1008，原因交给运行侧且不投递该消息', async () => {
    const adapter = make()
    for (const data of [new Uint8Array([1, 2, 3, 4]).buffer, new Uint8Array(0).buffer, new Uint8Array(32768).buffer]) {
      const onFrame = vi.fn(), onClose = vi.fn()
      const pending = adapter.attach(SESSION, 0, { onFrame, onClose })
      const socket = sockets.at(-1)!
      socket.attached(SESSION, { from: 0, end: 9, truncated: true, prefixBytes: 5 })
      await pending
      socket.emit('message', { data })
      expect(socket.closed?.code).toBe(1008)
      expect(onFrame).not.toHaveBeenCalled()
      expect(onClose).toHaveBeenCalledExactlyOnceWith(SESSION, { code: 1008, reason: '终端重放前缀长度不符' })
    }
    adapter.reset()
  })
  it('prefixBytes 大于 0 且长度相符时前缀照常交给运行实例，之后的流消息不再按前缀校验', async () => {
    const adapter = make()
    const onFrame = vi.fn(), onClose = vi.fn()
    const pending = adapter.attach(SESSION, 0, { onFrame, onClose })
    const socket = sockets[0]!
    socket.attached(SESSION, { from: 0, end: 9, truncated: true, prefixBytes: 5 })
    await pending
    socket.emit('message', { data: new Uint8Array([27, 91, 63, 1, 2]).buffer })
    expect(onFrame).toHaveBeenCalledTimes(1)
    expect(onFrame.mock.calls[0]).toEqual([SESSION, { type: 'output', data: Uint8Array.from([27, 91, 63, 1, 2]) }])
    // 前缀之后的流消息长度任意。
    socket.emit('message', { data: new Uint8Array([3]).buffer })
    socket.emit('message', { data: new Uint8Array(32768).buffer })
    expect(onFrame).toHaveBeenCalledTimes(3)
    expect(socket.closed).toBeUndefined()
    adapter.reset()
  })
  it('prefixBytes 为 0 时续传与全量重放的第一个流消息照常交给运行实例，不关连接', async () => {
    const adapter = make()
    for (const fields of [{ from: 4096, end: 5000, truncated: false }, { from: 8192, end: 9000, truncated: true }, { from: 0, end: 0, truncated: false }]) {
      const onFrame = vi.fn(), onClose = vi.fn()
      const pending = adapter.attach(SESSION, 4096, { onFrame, onClose })
      const socket = sockets.at(-1)!
      socket.attached(SESSION, { ...fields, prefixBytes: 0, input: true, own: true })
      await pending
      for (const data of [new Uint8Array([27, 91, 72]).buffer, new Uint8Array(1).buffer, new Uint8Array(32768).buffer]) socket.emit('message', { data })
      expect(onFrame).toHaveBeenCalledTimes(3)
      expect(onFrame.mock.calls[0]![1]).toEqual({ type: 'output', data: Uint8Array.from([27, 91, 72]) })
      expect(onClose).not.toHaveBeenCalled()
      expect(socket.closed).toBeUndefined()
    }
    adapter.reset()
  })
  it('claimInput 只发 claim；未接管的会话拒绝', async () => {
    const adapter = make()
    const connecting = adapter.connect({ onFrame: vi.fn(), onClose: vi.fn() })
    sockets[0]!.ready('s1')
    const session = await connecting
    await adapter.claimInput(session.id)
    expect(sockets[0]!.sent).toEqual([OPEN, JSON.stringify({ type: 'claim' })])
    await expect(adapter.claimInput('not-attached')).rejects.toThrow('终端会话不存在')
    const pending = adapter.attach(SESSION, 0, { onFrame: vi.fn(), onClose: vi.fn() })
    sockets[1]!.attached(SESSION, { input: false, own: false })
    await pending
    // attach 本身不带抢占语义：接管后连接上没有 claim，只有显式申请才发。
    expect(sockets[1]!.sent).toEqual([attachFrame(0)])
    await adapter.claimInput(SESSION)
    expect(sockets[1]!.sent).toEqual([attachFrame(0), JSON.stringify({ type: 'claim' })])
    adapter.reset()
  })
  it('resized／peers／control 帧原样交出，形状不符的帧忽略且不关连接', async () => {
    const adapter = make()
    const onFrame = vi.fn(), onClose = vi.fn()
    const pending = adapter.attach(SESSION, 0, { onFrame, onClose })
    const socket = sockets[0]!
    socket.attached(SESSION)
    await pending
    for (const frame of [
      { type: 'resized', cols: 132, rows: 43 }, { type: 'peers', attached: 2 }, { type: 'control', input: false }, { type: 'control', input: true },
      { type: 'exit', exitCode: 0 },
    ]) socket.text(JSON.stringify(frame))
    expect(onFrame.mock.calls.map(call => call[1])).toEqual([
      { type: 'resized', cols: 132, rows: 43 }, { type: 'peers', attached: 2 }, { type: 'control', input: false }, { type: 'control', input: true },
      { type: 'exit', exitCode: 0 },
    ])
    for (const frame of [
      { type: 'resized', cols: 0, rows: 43 }, { type: 'resized', cols: 1001, rows: 43 }, { type: 'resized', cols: '132', rows: 43 }, { type: 'resized', cols: 132 },
      { type: 'peers', attached: -1 }, { type: 'peers', attached: 1.5 }, { type: 'peers' },
      { type: 'control', input: 'yes' }, { type: 'control' }, { type: 'exit', exitCode: 1.5 }, { type: 'exit' }, { type: 'pong' }, { type: 'unknown' },
    ]) socket.text(JSON.stringify(frame))
    expect(onFrame).toHaveBeenCalledTimes(5)
    expect(onClose).not.toHaveBeenCalled()
    expect(socket.closed).toBeUndefined()
    adapter.reset()
  })
  it('4001 与 4004 关闭码连同服务端原因原样交给 onClose；attached 之前以 4004 关闭则接管失败', async () => {
    const adapter = make()
    for (const [code, reason] of [[4001, '终端输出未能及时送达，连接已断开'], [4004, '面板凭据已变更，终端会话已全部结束'], [1008, '面板会话已失效，连接已关闭'], [1006, '']] as const) {
      const onFrame = vi.fn(), onClose = vi.fn()
      const pending = adapter.attach(SESSION, 0, { onFrame, onClose })
      const socket = sockets.at(-1)!
      socket.attached(SESSION)
      await pending
      socket.close(code, reason)
      expect(onClose).toHaveBeenCalledWith(SESSION, { code, reason })
    }
    const onFrame = vi.fn(), onClose = vi.fn()
    const pending = adapter.attach(SESSION, 0, { onFrame, onClose })
    const socket = sockets.at(-1)!
    socket.open()
    socket.close(4004, '终端会话已结束')
    await expect(pending).rejects.toThrow()
    expect(onFrame).not.toHaveBeenCalled()
    expect(onClose).not.toHaveBeenCalled()
    adapter.reset()
  })
  it('结算前的关闭拒绝携带服务端关闭码：接管流程据此区分已结束与可重试', async () => {
    const adapter = make()
    const pending = adapter.attach(SESSION, 0, { onFrame: vi.fn(), onClose: vi.fn() })
    const socket = sockets.at(-1)!
    socket.open()
    const rejected = expect(pending).rejects.toMatchObject({ code: 4004, message: '终端会话已结束' })
    socket.close(4004, '终端会话已结束')
    await rejected
    adapter.reset()
  })

  it('重复接管同一会话时关闭旧连接：旧连接不再收发，输入与确认只走最新连接', async () => {
    const adapter = make()
    const first = vi.fn(), firstClose = vi.fn()
    const pendingFirst = adapter.attach(SESSION, 0, { onFrame: first, onClose: firstClose })
    sockets[0]!.attached(SESSION)
    await pendingFirst
    const second = vi.fn(), secondClose = vi.fn()
    const pendingSecond = adapter.attach(SESSION, 10, { onFrame: second, onClose: secondClose })
    expect(sockets[0]!.closed?.code).toBe(1000)
    sockets[1]!.attached(SESSION, { from: 10, end: 20 })
    await pendingSecond
    sockets[0]!.emit('message', { data: new Uint8Array([9]).buffer })
    sockets[0]!.close(1006)
    expect(first).not.toHaveBeenCalled()
    expect(firstClose).not.toHaveBeenCalled()
    await adapter.sendInput(SESSION, Uint8Array.of(3))
    adapter.acknowledge(SESSION, 4)
    expect(sockets[0]!.sent).toEqual([attachFrame(0)])
    expect(sockets[1]!.sent).toEqual([attachFrame(10), Uint8Array.of(3), JSON.stringify({ type: 'ack', bytes: 4 })])
    sockets[1]!.emit('message', { data: new Uint8Array([1]).buffer })
    expect(second).toHaveBeenCalledTimes(1)
    expect(secondClose).not.toHaveBeenCalled()
    adapter.reset()
  })
  it('两条接管都还在握手时先后结算：先结算的连接被关闭，只留最后结算的一条', async () => {
    const adapter = make()
    const closes = [vi.fn(), vi.fn()]
    const pendings = [0, 1].map(index => adapter.attach(SESSION, 0, { onFrame: vi.fn(), onClose: closes[index]! }))
    sockets[0]!.attached(SESSION)
    await pendings[0]
    sockets[1]!.attached(SESSION)
    await pendings[1]
    expect(sockets[0]!.closed?.code).toBe(1000)
    expect(closes[0]).not.toHaveBeenCalled()
    expect(sockets[1]!.closed).toBeUndefined()
    await adapter.sendInput(SESSION, Uint8Array.of(3))
    expect(sockets[1]!.sent.at(-1)).toEqual(Uint8Array.of(3))
    adapter.reset()
  })
})

describe('旧登录代次的回执丢弃', () => {
  it('代次变化后发送被拒绝，到达的帧不再投递并关闭连接', async () => {
    const adapter = make()
    const onFrame = vi.fn(), onClose = vi.fn()
    const pending = adapter.attach(SESSION, 0, { onFrame, onClose })
    const socket = sockets[0]!
    socket.attached(SESSION)
    await pending
    const before = captureAuthGeneration()
    advanceAuthGeneration()
    expect(captureAuthGeneration()).toBe(before + 1)
    await expect(adapter.sendInput(SESSION, Uint8Array.of(3))).rejects.toThrow('终端会话不存在')
    await expect(adapter.claimInput(SESSION)).rejects.toThrow('终端会话不存在')
    await expect(adapter.resize(SESSION, 80, 24)).rejects.toThrow('终端会话不存在')
    adapter.acknowledge(SESSION, 4)
    socket.emit('message', { data: JSON.stringify({ type: 'control', input: true }) })
    expect(onFrame).not.toHaveBeenCalled()
    expect(onClose).not.toHaveBeenCalled()
    expect(socket.closed?.code).toBe(1000)
    expect(socket.sent).toHaveLength(1)
    adapter.reset()
  })
  it('握手完成前代次变化：迟到的 attached 不结算，连接关闭', async () => {
    const adapter = make()
    const onFrame = vi.fn(), onClose = vi.fn()
    const pending = adapter.attach(SESSION, 0, { onFrame, onClose })
    const socket = sockets[0]!
    socket.open()
    advanceAuthGeneration()
    const rejected = expect(pending).rejects.toThrow()
    socket.attached(SESSION)
    await rejected
    expect(onFrame).not.toHaveBeenCalled()
    expect(onClose).not.toHaveBeenCalled()
    adapter.reset()
  })
})

describe('会话列表与结束端点', () => {
  it('listSessions 以 no-store 读取 /api/terminals/sessions，逐条解析 own 与会话类别', async () => {
    const fetchMock = vi.fn(async (_url: string, _init?: RequestInit) => jsonResponse({ sessions: [
      summary(),
      summary({ id: 'b', kind: 'container', containerId: 'ctr-1', createdAt: 3, lastActivityAt: 4, cols: 120, rows: 40, attached: 0, starting: true, own: false }),
    ] }))
    vi.stubGlobal('fetch', fetchMock)
    const list = await make().listSessions()
    expect(fetchMock).toHaveBeenCalledTimes(1)
    expect(fetchMock.mock.calls[0]![0]).toBe('/api/terminals/sessions')
    expect(fetchMock.mock.calls[0]![1]).toMatchObject({ cache: 'no-store', signal: expect.any(AbortSignal) })
    expect(list).toEqual([
      { id: 'a', kind: 'host', user: 'root', hostLabel: 'host', createdAt: 1, lastActivityAt: 2, cols: 100, rows: 30, attached: 1, starting: false, own: true },
      { id: 'b', kind: 'container', containerId: 'ctr-1', user: 'root', hostLabel: 'host', createdAt: 3, lastActivityAt: 4, cols: 120, rows: 40, attached: 0, starting: true, own: false },
    ])
  })
  it('列表形状漂移抛中文错误；own 缺失或不是布尔时整份拒绝，不默认当作本次登录创建', () => {
    expect(() => parseTerminalSessionList(null)).toThrow('终端会话列表响应无效')
    expect(() => parseTerminalSessionList([])).toThrow('终端会话列表响应无效')
    expect(() => parseTerminalSessionList({ sessions: null })).toThrow('终端会话列表响应无效')
    expect(() => parseTerminalSessionList({ sessions: [null] })).toThrow('终端会话列表响应无效')
    for (const fields of [
      { own: undefined }, { own: 'true' }, { own: 1 }, { id: '' }, { kind: 'screen' }, { user: 1 }, { hostLabel: null },
      { createdAt: 'yesterday' }, { lastActivityAt: -1 }, { cols: 0 }, { rows: 1.5 }, { attached: -1 }, { starting: 'no' }, { containerId: 7 },
    ]) {
      expect(() => parseTerminalSessionList({ sessions: [summary(fields)] }), JSON.stringify(fields)).toThrow('终端会话列表响应无效')
    }
    expect(parseTerminalSessionList({ sessions: [] })).toEqual([])
  })
  it('列表读取：401 上报全局监听并抛中文错误，其余失败取服务端原因，形状无效与网络失败各自报错', async () => {
    const adapter = make()
    const expired = vi.fn()
    setUnauthorizedListener(expired)
    const fetchMock = vi.fn(async () => jsonResponse({ error: '未登录或会话已过期' }, 401))
    vi.stubGlobal('fetch', fetchMock)
    await expect(adapter.listSessions()).rejects.toThrow('登录状态已失效，请重新登录')
    expect(expired).toHaveBeenCalledTimes(1)

    fetchMock.mockResolvedValue(jsonResponse({ error: '本机终端不可用' }, 503))
    await expect(adapter.listSessions()).rejects.toThrow('本机终端不可用')
    fetchMock.mockResolvedValue(new Response('', { status: 502 }))
    await expect(adapter.listSessions()).rejects.toThrow('502')
    fetchMock.mockResolvedValue(new Response('not json', { status: 200 }))
    await expect(adapter.listSessions()).rejects.toThrow('终端会话列表响应无效')
    fetchMock.mockRejectedValue(new TypeError('Failed to fetch'))
    await expect(adapter.listSessions()).rejects.toThrow('面板服务不可达')
    expect(expired).toHaveBeenCalledTimes(1)
  })
  it('endSession 把会话 ID 只放进请求体 POST 到结束端点；200 与 404 都视为已结束，其余失败抛服务端原因', async () => {
    const adapter = make()
    const fetchMock = vi.fn(async (_url: string, _init?: RequestInit) => jsonResponse({ ok: true }))
    vi.stubGlobal('fetch', fetchMock)
    await expect(adapter.endSession(SESSION)).resolves.toBeUndefined()
    expect(fetchMock).toHaveBeenCalledTimes(1)
    const [url, init] = fetchMock.mock.calls[0]!
    expect(url).toBe('/api/terminals/sessions/kill')
    expect(url).not.toContain(SESSION)
    expect(init).toEqual({ method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ session: SESSION }), signal: expect.any(AbortSignal) })

    fetchMock.mockResolvedValue(jsonResponse({ error: '终端会话不存在或已结束' }, 404))
    await expect(adapter.endSession(SESSION)).resolves.toBeUndefined()
    fetchMock.mockResolvedValue(jsonResponse({ error: '请求来源不允许' }, 403))
    await expect(adapter.endSession(SESSION)).rejects.toThrow('请求来源不允许')
    fetchMock.mockResolvedValue(jsonResponse({ error: '面板正在维护' }, 409))
    await expect(adapter.endSession(SESSION)).rejects.toThrow('面板正在维护')
    fetchMock.mockResolvedValue(new Response('', { status: 500 }))
    await expect(adapter.endSession(SESSION)).rejects.toThrow('500')
    fetchMock.mockRejectedValue(new TypeError('Failed to fetch'))
    await expect(adapter.endSession(SESSION)).rejects.toThrow('面板服务不可达')
  })
  it('结束端点的 401 上报全局监听；旧登录代次的 401 仍失败但不注销新登录', async () => {
    const adapter = make()
    const expired = vi.fn()
    setUnauthorizedListener(expired)
    const fetchMock = vi.fn(async () => jsonResponse({}, 401))
    vi.stubGlobal('fetch', fetchMock)
    await expect(adapter.endSession(SESSION)).rejects.toThrow('登录状态已失效，请重新登录')
    expect(expired).toHaveBeenCalledTimes(1)

    // 请求在途时登录代次推进：旧代次的 401 仍失败，但不注销新的登录。
    let settle!: (response: Response) => void
    fetchMock.mockImplementationOnce(() => new Promise<Response>(resolve => { settle = resolve }))
    const pending = adapter.listSessions()
    advanceAuthGeneration()
    settle(jsonResponse({}, 401))
    await expect(pending).rejects.toThrow('登录状态已失效，请重新登录')
    expect(expired).toHaveBeenCalledTimes(1)
    adapter.reset()
  })
})
