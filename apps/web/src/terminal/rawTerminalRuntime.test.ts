import { waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { deactivateRawTerminal, disposeAllRawTerminals, disposeRawTerminal, rawTerminalRuntime } from './rawTerminalRuntime'

const library = vi.hoisted(() => {
  let constructionError: string | undefined
  const failed: string[] = []
  class FakeTerminal {
    options: Record<string, unknown>
    cols = 100
    rows = 30
    textarea = document.createElement('textarea')
    openedOn: HTMLElement[] = []
    /** 只读视图：备用屏幕处于激活态时 type 为 alternate（重放结束时的「需要重绘」判定读取它）。 */
    buffer = { active: { type: 'normal' as 'normal' | 'alternate' } }
    writes: Array<{ data: Uint8Array; consumed: () => void }> = []
    onDataCallback?: (data: string) => void
    onBinaryCallback?: (data: string) => void
    onResizeCallback?: (size: { cols: number; rows: number }) => void
    open = vi.fn((element: HTMLElement) => { element.append(this.textarea); this.openedOn.push(element) })
    /** 真实浏览器里 focus() 会聚焦 textarea 并同步派发冒泡的 focusin；照此模拟，用来分辨程序性聚焦与用户聚焦。 */
    focus = vi.fn(() => { this.textarea.focus(); this.textarea.dispatchEvent(new FocusEvent('focusin', { bubbles: true })) })
    resize = vi.fn((cols: number, rows: number) => { this.cols = cols; this.rows = rows; this.onResizeCallback?.({ cols, rows }) })
    reset = vi.fn()
    dispose = vi.fn()
    getSelection = vi.fn(() => '')
    constructor(options: Record<string, unknown>) {
      this.options = options
      if (constructionError) {
        const message = constructionError
        constructionError = undefined
        failed.push(message)
        throw new Error(message)
      }
      terminals.push(this)
    }
    loadAddon(addon: FakeFit) { addon.terminal = this }
    onData(callback: (data: string) => void) { this.onDataCallback = callback }
    onBinary(callback: (data: string) => void) { this.onBinaryCallback = callback }
    onResize(callback: (size: { cols: number; rows: number }) => void) { this.onResizeCallback = callback }
    attachCustomKeyEventHandler() {}
    write(data: Uint8Array, consumed: () => void) { this.writes.push({ data, consumed }) }
  }
  class FakeFit {
    terminal?: FakeTerminal
    fit() {
      if (!this.terminal) return
      this.terminal.cols = 120
      this.terminal.rows = 40
      this.terminal.onResizeCallback?.({ cols: 120, rows: 40 })
    }
  }
  const terminals: FakeTerminal[] = []
  return { FakeTerminal, FakeFit, terminals, failed, failNextConstruction: (message: string) => { constructionError = message } }
})
vi.mock('@xterm/xterm', () => ({ Terminal: library.FakeTerminal }))
vi.mock('@xterm/addon-fit', () => ({ FitAddon: library.FakeFit }))

function transport() {
  return {
    send: vi.fn(async (_data: Uint8Array) => {}), resize: vi.fn(async (_cols: number, _rows: number) => {}),
    acknowledge: vi.fn(), onError: vi.fn(), requestInput: vi.fn(), onRedrawNeeded: vi.fn(),
  }
}
function host() {
  const element = document.createElement('div')
  Object.defineProperties(element, { clientWidth: { value: 960 }, clientHeight: { value: 600 } })
  document.body.append(element)
  return element
}
/** 挂载并等 xterm 打开，返回运行实例当前使用的库实例。 */
async function opened(runtime: ReturnType<typeof rawTerminalRuntime>, hostElement = host()) {
  runtime.attach(hostElement, 12, '主机命令输入')
  await waitFor(() => expect(library.terminals.at(-1)?.open).toHaveBeenCalledOnce())
  return library.terminals.at(-1)!
}
const bytes = (length: number, fill = 1) => new Uint8Array(length).fill(fill)
async function terminal() { await waitFor(() => expect(library.terminals).toHaveLength(1)); return library.terminals[0]! }
beforeEach(() => { disposeAllRawTerminals(); library.terminals.length = 0; library.failed.length = 0 })
afterEach(() => { disposeAllRawTerminals(); document.documentElement.style.removeProperty('--t-fg') })

describe('xterm 原始终端运行实例', () => {
  it('输出按原字节排队，等 xterm 实际消费后才确认；销毁后不确认迟到消费', async () => {
    const runtime = rawTerminalRuntime('host:one')
    const channel = transport()
    const data = Uint8Array.of(0, 27, 91, 50, 74, 255)
    runtime.write(data)
    runtime.configure(channel)
    const instance = await terminal()
    expect(instance.writes[0]?.data).toBe(data)
    expect(channel.acknowledge).not.toHaveBeenCalled()
    instance.writes[0]!.consumed()
    expect(channel.acknowledge).toHaveBeenCalledExactlyOnceWith(data.length)
    runtime.write(Uint8Array.of(7))
    disposeRawTerminal('host:one')
    instance.writes[1]!.consumed()
    expect(channel.acknowledge).toHaveBeenCalledTimes(1)
    expect(instance.dispose).toHaveBeenCalledOnce()
  })

  it('离开页面只 detach，重新挂载保留同一缓冲区并同步尺寸、字号与输入标签', async () => {
    const runtime = rawTerminalRuntime('host:one')
    const channel = transport()
    runtime.configure(channel)
    runtime.setInput(true)
    const first = host()
    const detach = runtime.attach(first, 12, '主机命令输入')
    const instance = await terminal()
    await waitFor(() => expect(instance.open).toHaveBeenCalledOnce())
    runtime.write(Uint8Array.of(27, 91, 72))
    expect(channel.resize).toHaveBeenCalledExactlyOnceWith(120, 40)
    detach()
    expect(first).toBeEmptyDOMElement()
    expect(instance.dispose).not.toHaveBeenCalled()
    const second = host()
    document.documentElement.style.setProperty('--t-fg', '#112233')
    runtime.attach(second, 16, '容器命令输入')
    expect(rawTerminalRuntime('host:one')).toBe(runtime)
    expect(instance.open).toHaveBeenCalledOnce()
    expect(instance.writes).toHaveLength(1)
    expect(instance.options.fontSize).toBe(16)
    expect(instance.options.theme).toMatchObject({ foreground: '#112233' })
    expect(instance.textarea).toHaveAttribute('aria-label', '容器命令输入')
    expect(second).toContainElement(instance.textarea)
    expect(channel.resize).toHaveBeenCalledTimes(1)
  })

  it('输入由库生成 UTF-8 和二进制字节，断开后屏蔽输入', async () => {
    const runtime = rawTerminalRuntime('container:one')
    const channel = transport()
    runtime.configure(channel)
    // 输入权默认不持有；打开者由 store 告知自己持有输入权。
    runtime.setInput(true)
    const instance = await terminal()
    instance.onDataCallback!('中文\r\x03')
    instance.onBinaryCallback!('\x00\x80\xff')
    expect([...channel.send.mock.calls[0]![0]]).toEqual([...new TextEncoder().encode('中文\r\x03')])
    expect([...channel.send.mock.calls[1]![0]]).toEqual([0, 128, 255])
    deactivateRawTerminal('container:one')
    instance.onDataCallback!('ignored')
    expect(channel.send).toHaveBeenCalledTimes(2)
    expect(instance.options.disableStdin).toBe(true)
  })

  it('关闭不存在的演示会话不创建终端，初始化输出队列有上限', async () => {
    deactivateRawTerminal('mock:one')
    expect(library.terminals).toHaveLength(0)
    const runtime = rawTerminalRuntime('host:one')
    const channel = transport()
    runtime.configure(channel)
    runtime.write(new Uint8Array(1024 * 1024 + 1))
    expect(channel.onError).toHaveBeenCalledWith('终端输出缓冲区已满，请重新连接')
    const instance = await terminal()
    expect(instance.writes).toHaveLength(0)
  })

  it('库初始化失败早于连接绑定时，仍向稍后绑定的 transport 报错', async () => {
    library.failNextConstruction('终端组件初始化失败')
    const runtime = rawTerminalRuntime('host:error')
    await waitFor(() => expect(library.failed).toEqual(['终端组件初始化失败']))
    const channel = transport()
    runtime.configure(channel)
    expect(channel.onError).toHaveBeenCalledExactlyOnceWith('终端组件初始化失败')
    expect(channel.send).not.toHaveBeenCalled()
    expect(channel.resize).not.toHaveBeenCalled()
  })
})

describe('流末端记账', () => {
  it('resumeOffset 等于已提交末端：已处理末端落后时仍取前者，确认只按已处理的块发', async () => {
    const runtime = rawTerminalRuntime('host:offset')
    const channel = transport()
    runtime.configure(channel)
    const instance = await terminal()
    runtime.write(bytes(10))
    runtime.write(bytes(6))
    expect(runtime.resumeOffset()).toBe(16)
    expect(runtime.streamOffsets()).toEqual({ committed: 16, processed: 0, acked: 0 })
    expect(channel.acknowledge).not.toHaveBeenCalled()
    instance.writes[0]!.consumed()
    expect(runtime.resumeOffset()).toBe(16)
    expect(runtime.streamOffsets()).toEqual({ committed: 16, processed: 10, acked: 10 })
    expect(channel.acknowledge).toHaveBeenCalledExactlyOnceWith(10)
  })

  it('prefixBytes 大于 0 时第一个二进制消息整条是前缀：照常写入与确认，但不进任何流末端', async () => {
    const runtime = rawTerminalRuntime('host:prefix')
    const channel = transport()
    runtime.configure(channel)
    await terminal()
    runtime.beginReplay(8192, 8202, 4, true)
    const instance = library.terminals.at(-1)!
    const prefix = Uint8Array.of(27, 91, 63, 109)
    runtime.write(prefix)
    expect(instance.writes).toHaveLength(1)
    expect(instance.writes[0]!.data).toBe(prefix)
    expect(runtime.resumeOffset()).toBe(8192)
    instance.writes[0]!.consumed()
    expect(channel.acknowledge).toHaveBeenCalledExactlyOnceWith(4)
    expect(runtime.streamOffsets()).toEqual({ committed: 8192, processed: 8192, acked: 8192 })
    runtime.write(bytes(10))
    expect(runtime.resumeOffset()).toBe(8202)
    expect(runtime.streamOffsets()).toEqual({ committed: 8202, processed: 8192, acked: 8192 })
    instance.writes[1]!.consumed()
    expect(runtime.streamOffsets()).toEqual({ committed: 8202, processed: 8202, acked: 8202 })
    expect(channel.acknowledge).toHaveBeenLastCalledWith(10)
    expect(channel.acknowledge).toHaveBeenCalledTimes(2)
  })

  it('prefixBytes 为 0 时第一个二进制消息就是流数据，照常计入已提交末端', async () => {
    const runtime = rawTerminalRuntime('host:noprefix')
    const channel = transport()
    runtime.configure(channel)
    const instance = await terminal()
    runtime.beginReplay(0, 10, 0, false)
    runtime.write(bytes(10))
    expect(runtime.resumeOffset()).toBe(10)
    expect(runtime.streamOffsets()).toEqual({ committed: 10, processed: 0, acked: 0 })
    instance.writes[0]!.consumed()
    expect(channel.acknowledge).toHaveBeenCalledExactlyOnceWith(10)
    expect(runtime.streamOffsets()).toEqual({ committed: 10, processed: 10, acked: 10 })
  })
})

describe('接管与重放', () => {
  it('续传保留实例；全量重放销毁旧实例与容器节点并按原选项重建、重新挂载，不做 reset', async () => {
    const runtime = rawTerminalRuntime('host:rebuild')
    const channel = transport()
    runtime.configure(channel)
    runtime.setInput(true)
    const first = await terminal()
    const hostElement = host()
    const detach = runtime.attach(hostElement, 12, '主机命令输入')
    await waitFor(() => expect(first.open).toHaveBeenCalledOnce())
    runtime.write(bytes(30))
    first.writes[0]!.consumed()
    runtime.write(bytes(5))
    expect(runtime.streamOffsets()).toEqual({ committed: 35, processed: 30, acked: 30 })
    // 续传：保留实例，连同它写缓冲里的在途块。
    runtime.beginReplay(35, 40, 0, false)
    expect(library.terminals).toHaveLength(1)
    expect(first.dispose).not.toHaveBeenCalled()
    expect(runtime.streamOffsets()).toEqual({ committed: 35, processed: 30, acked: 35 })
    // 全量重放：此前写入的内容已不在保留范围，三个流末端从头算，屏幕从头重建。
    runtime.beginReplay(20, 60, 0, true)
    const second = library.terminals[1]!
    expect(second).toBeDefined()
    expect(first.dispose).toHaveBeenCalledOnce()
    expect(first.reset).not.toHaveBeenCalled()
    expect(second.reset).not.toHaveBeenCalled()
    expect(hostElement).not.toContainElement(first.textarea)
    expect(hostElement).toContainElement(second.textarea)
    expect(second.openedOn).toHaveLength(1)
    expect(first.openedOn[0]).not.toBe(second.openedOn[0])
    expect(second.options).toMatchObject({ fontSize: 12, scrollback: 5000, cursorBlink: true, convertEol: false, allowTransparency: true })
    expect(second.textarea).toHaveAttribute('aria-label', '主机命令输入')
    expect(runtime.streamOffsets()).toEqual({ committed: 20, processed: 20, acked: 20 })
    // 旧实例的在途块随旧实例作废：它迟到的回调不计数、不确认。
    first.writes[1]!.consumed()
    expect(runtime.streamOffsets()).toEqual({ committed: 20, processed: 20, acked: 20 })
    expect(channel.acknowledge).toHaveBeenCalledTimes(1)
    // 新实例照常接收重放，运行实例本身不变。
    runtime.write(bytes(40))
    expect(second.writes).toHaveLength(1)
    expect(runtime.resumeOffset()).toBe(60)
    expect(rawTerminalRuntime('host:rebuild')).toBe(runtime)
    detach()
    expect(hostElement).toBeEmptyDOMElement()
  })

  it('未挂载时重建沿用原实例的尺寸与选项，挂载后在新节点上打开', async () => {
    const runtime = rawTerminalRuntime('host:rebuild-idle')
    const channel = transport()
    runtime.configure(channel)
    const first = await terminal()
    runtime.applyRemoteSize(110, 33)
    runtime.beginReplay(0, 0, 0, true)
    const second = library.terminals[1]!
    expect(second).toBeDefined()
    expect(second.options).toMatchObject({ cols: 110, rows: 33, scrollback: 5000 })
    expect(second.open).not.toHaveBeenCalled()
    const hostElement = host()
    runtime.attach(hostElement, 14, '容器命令输入')
    await waitFor(() => expect(second.open).toHaveBeenCalledOnce())
    expect(hostElement).toContainElement(second.textarea)
    expect(first.open).not.toHaveBeenCalled()
    expect(second.options.fontSize).toBe(14)
  })

  it('库尚未加载时发生全量重放：在新容器节点上只创建一个实例，重建前排队的块作废', async () => {
    const runtime = rawTerminalRuntime('host:early-replay')
    runtime.configure(transport())
    runtime.write(bytes(3))
    runtime.beginReplay(100, 200, 0, true)
    expect(runtime.resumeOffset()).toBe(100)
    const instance = await terminal()
    expect(library.terminals).toHaveLength(1)
    expect(instance.writes).toHaveLength(0)
    const hostElement = host()
    runtime.attach(hostElement, 12, '主机命令输入')
    await waitFor(() => expect(instance.open).toHaveBeenCalledOnce())
    expect(hostElement).toContainElement(instance.textarea)
  })

  it('重建时库构造失败：向当前连接报中文错误而不向调用方抛出，之后的连接仍能听到这个错误', async () => {
    const runtime = rawTerminalRuntime('host:rebuild-fail')
    const channel = transport()
    runtime.configure(channel)
    const first = await terminal()
    const hostElement = host()
    runtime.attach(hostElement, 12, '主机命令输入')
    await waitFor(() => expect(first.open).toHaveBeenCalledOnce())
    library.failNextConstruction('终端组件重建失败')
    expect(() => runtime.beginReplay(0, 0, 0, true)).not.toThrow()
    await waitFor(() => expect(library.failed).toEqual(['终端组件重建失败']))
    expect(channel.onError).toHaveBeenCalledExactlyOnceWith('终端组件重建失败')
    expect(first.dispose).toHaveBeenCalledOnce()
    // 旧实例的节点已离开视图；与初次加载失败时一样只留下空白节点。
    expect(hostElement).not.toContainElement(first.textarea)
    expect(hostElement.children).toHaveLength(1)
    expect(hostElement).toHaveTextContent('')
    expect(runtime.resumeOffset()).toBe(0)
    const next = transport()
    runtime.configure(next)
    expect(next.onError).toHaveBeenCalledExactlyOnceWith('终端组件重建失败')
  })

  it('续传重连且断线期间有新输出：旧代次的在途块处理完才结束重放，期间不转发输入，旧代次的回调只计数不确认', async () => {
    const runtime = rawTerminalRuntime('host:resume')
    const first = transport()
    runtime.configure(first)
    runtime.setInput(true)
    const instance = await terminal()
    runtime.write(bytes(5, 1))
    instance.writes[0]!.consumed()
    runtime.write(bytes(5, 2))
    // 断线瞬间：第二块已交给 xterm、回调未触发。
    expect(runtime.streamOffsets()).toEqual({ committed: 10, processed: 5, acked: 5 })
    deactivateRawTerminal('host:resume')
    // 带已提交末端重新接管，服务端从 10 续传；断线期间又有 10 字节输出。
    const second = transport()
    runtime.configure(second)
    runtime.setInteractive(true)
    runtime.setInput(true)
    runtime.beginReplay(10, 20, 0, false)
    expect(runtime.resumeOffset()).toBe(10)
    expect(instance.options.disableStdin).toBe(true)
    runtime.write(bytes(10, 3))
    expect(runtime.resumeOffset()).toBe(20)
    expect(instance.options.disableStdin).toBe(true)
    instance.onDataCallback!('typed-during-replay')
    instance.onBinaryCallback!('\x01')
    expect(second.send).not.toHaveBeenCalled()
    // 新代次的块先处理完：已处理末端 15 还没到 20，仍在重放。
    instance.writes[2]!.consumed()
    expect(runtime.streamOffsets()).toEqual({ committed: 20, processed: 15, acked: 20 })
    expect(second.acknowledge).toHaveBeenCalledExactlyOnceWith(10)
    expect(instance.options.disableStdin).toBe(true)
    // 旧代次的在途块处理完：已处理末端到 20，重放结束；它不向新连接确认。
    instance.writes[1]!.consumed()
    expect(runtime.streamOffsets()).toEqual({ committed: 20, processed: 20, acked: 20 })
    expect(second.acknowledge).toHaveBeenCalledTimes(1)
    expect(first.acknowledge).toHaveBeenCalledTimes(1)
    expect(instance.options.disableStdin).toBe(false)
    instance.onDataCallback!('typed-after-replay')
    expect(second.send).toHaveBeenCalledTimes(1)
  })

  it('重放尾段含设备属性查询：最后一个确认窗口处理完之前不转发应答，处理完之后才解除屏蔽', async () => {
    const runtime = rawTerminalRuntime('host:query')
    const channel = transport()
    runtime.configure(channel)
    runtime.setInput(true)
    const instance = await terminal()
    runtime.beginReplay(0, 12, 0, false)
    runtime.write(bytes(9))
    runtime.write(Uint8Array.of(27, 91, 63))
    // 已提交末端已到 end，但最后一块尚未被 xterm 解析：此刻解析出的查询应答必须被丢弃。
    expect(runtime.resumeOffset()).toBe(12)
    expect(runtime.streamOffsets()).toEqual({ committed: 12, processed: 0, acked: 0 })
    instance.writes[0]!.consumed()
    expect(instance.options.disableStdin).toBe(true)
    instance.onDataCallback!('\x1b[?1;2c')
    instance.onBinaryCallback!('\x00')
    expect(channel.send).not.toHaveBeenCalled()
    instance.writes[1]!.consumed()
    expect(instance.options.disableStdin).toBe(false)
    // 实时阶段：持有输入权的连接照常应答程序新发出的查询。
    instance.onDataCallback!('\x1b[?1;2c')
    expect(channel.send).toHaveBeenCalledTimes(1)
  })

  it('重放阶段与只读都让 disableStdin 为真，onData／onBinary 处再丢弃一次；重放结束后不持有输入权的仍只读', async () => {
    const runtime = rawTerminalRuntime('host:stdin')
    const channel = transport()
    runtime.configure(channel)
    const instance = await terminal()
    expect(instance.options.disableStdin).toBe(true)
    instance.onDataCallback!('x')
    instance.onBinaryCallback!('\x00')
    expect(channel.send).not.toHaveBeenCalled()
    runtime.setInput(true)
    expect(instance.options.disableStdin).toBe(false)
    runtime.setInput(false)
    expect(instance.options.disableStdin).toBe(true)
    runtime.setInput(true)
    runtime.beginReplay(0, 4, 0, false)
    runtime.write(bytes(4))
    expect(instance.options.disableStdin).toBe(true)
    instance.onDataCallback!('x')
    instance.onBinaryCallback!('\x00')
    expect(channel.send).not.toHaveBeenCalled()
    instance.writes[0]!.consumed()
    expect(instance.options.disableStdin).toBe(false)
    // 重放结束：不持有输入权的连接保持只读。
    runtime.setInput(false)
    runtime.beginReplay(4, 8, 0, false)
    runtime.write(bytes(4))
    instance.writes[1]!.consumed()
    expect(instance.options.disableStdin).toBe(true)
    instance.onDataCallback!('x')
    expect(channel.send).not.toHaveBeenCalled()
  })

  it('没有待重放内容时不进入重放阶段：连接可用且持有输入权即可输入', async () => {
    const runtime = rawTerminalRuntime('host:nopending')
    const channel = transport()
    runtime.configure(channel)
    const instance = await terminal()
    runtime.setInput(true)
    runtime.beginReplay(0, 0, 0, false)
    expect(instance.options.disableStdin).toBe(false)
    instance.onDataCallback!('ready')
    expect(channel.send).toHaveBeenCalledTimes(1)
  })

  it('续传无需补发数据时仍等待上一条连接交给 xterm 的字节，旧连接关闭后不再确认', async () => {
    const runtime = rawTerminalRuntime('host:resume-without-delta')
    const first = transport()
    runtime.configure(first)
    const instance = await terminal()
    runtime.write(bytes(4))
    runtime.write(bytes(4))
    deactivateRawTerminal('host:resume-without-delta')
    instance.writes[0]!.consumed()
    expect(first.acknowledge).not.toHaveBeenCalled()

    const next = transport()
    runtime.configure(next)
    runtime.beginReplay(8, 8, 0, false)
    runtime.setInteractive(true)
    runtime.setInput(true)
    expect(instance.options.disableStdin).toBe(true)
    instance.onDataCallback!('\x1b[?1;2c')
    expect(next.send).not.toHaveBeenCalled()
    instance.writes[1]!.consumed()
    expect(next.acknowledge).not.toHaveBeenCalled()
    expect(instance.options.disableStdin).toBe(false)
  })

  it('截断的全量重放结束在备用屏幕上时报告需要重绘，每次重放至多一次；未截断或普通屏幕不报告', async () => {
    const runtime = rawTerminalRuntime('host:redraw')
    const channel = transport()
    runtime.configure(channel)
    runtime.setInput(true)
    await terminal()
    const current = () => library.terminals.at(-1)!
    // 截断且落在备用屏幕：重放结束才报告。
    runtime.beginReplay(5000, 5004, 0, true)
    current().buffer.active.type = 'alternate'
    runtime.write(bytes(4))
    expect(channel.onRedrawNeeded).not.toHaveBeenCalled()
    current().writes[0]!.consumed()
    expect(channel.onRedrawNeeded).toHaveBeenCalledTimes(1)
    // 重放结束后的实时输出不再报告。
    runtime.write(bytes(2))
    current().writes[1]!.consumed()
    expect(channel.onRedrawNeeded).toHaveBeenCalledTimes(1)
    // 截断但落在普通屏幕：不报告。
    runtime.beginReplay(6000, 6004, 0, true)
    runtime.write(bytes(4))
    current().writes[0]!.consumed()
    expect(channel.onRedrawNeeded).toHaveBeenCalledTimes(1)
    // 未截断的续传即使停在备用屏幕：不报告。
    runtime.beginReplay(6004, 6008, 0, false)
    current().buffer.active.type = 'alternate'
    runtime.write(bytes(4))
    current().writes[1]!.consumed()
    expect(channel.onRedrawNeeded).toHaveBeenCalledTimes(1)
    // 调用方显式给出 truncated 时以调用方为准。
    runtime.beginReplay(6008, 6012, 0, false, true)
    runtime.write(bytes(4))
    current().writes[2]!.consumed()
    expect(channel.onRedrawNeeded).toHaveBeenCalledTimes(2)
  })
})

describe('输入权、聚焦与申请', () => {
  it('无输入权时挂载不自动聚焦；取得输入权后自动聚焦，程序性聚焦产生的 focusin 不申请', async () => {
    const runtime = rawTerminalRuntime('host:focus')
    const channel = transport()
    runtime.configure(channel)
    const instance = await terminal()
    runtime.attach(host(), 12, '主机命令输入')
    await waitFor(() => expect(instance.open).toHaveBeenCalledOnce())
    expect(instance.focus).not.toHaveBeenCalled()
    runtime.setInput(true)
    expect(instance.focus).toHaveBeenCalledOnce()
    expect(channel.requestInput).not.toHaveBeenCalled()
    runtime.setInput(true)
    expect(instance.focus).toHaveBeenCalledOnce()
    // 失去又拿回输入权而终端仍保有焦点：不重复聚焦。
    runtime.setInput(false)
    runtime.setInput(true)
    expect(instance.focus).toHaveBeenCalledOnce()
    // 焦点已被移到别处后重新拿回输入权：三者重新成立时再次自动聚焦。
    const elsewhere = document.createElement('button')
    document.body.append(elsewhere)
    elsewhere.focus()
    runtime.setInput(false)
    runtime.setInput(true)
    expect(instance.focus).toHaveBeenCalledTimes(2)
    expect(channel.requestInput).not.toHaveBeenCalled()
  })

  it('重放期间挂载不聚焦，重放结束后才聚焦', async () => {
    const runtime = rawTerminalRuntime('host:focus-replay')
    const channel = transport()
    runtime.configure(channel)
    const instance = await terminal()
    runtime.setInput(true)
    runtime.beginReplay(0, 4, 0, false)
    // 重放的第一块先于视图到达：挂载时已处于重放阶段。
    runtime.write(bytes(4))
    await opened(runtime)
    expect(instance.focus).not.toHaveBeenCalled()
    instance.writes[0]!.consumed()
    expect(instance.focus).toHaveBeenCalledOnce()
    expect(channel.requestInput).not.toHaveBeenCalled()
  })

  it('容器节点的 click、用户 focusin 与窗口回到前台的 focus 在未持有输入权时申请', async () => {
    const runtime = rawTerminalRuntime('host:gesture')
    const channel = transport()
    runtime.configure(channel)
    const instance = await terminal()
    await opened(runtime)
    const focusIn = () => instance.textarea.dispatchEvent(new FocusEvent('focusin', { bubbles: true }))
    const click = () => instance.textarea.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    focusIn()
    expect(channel.requestInput).toHaveBeenCalledTimes(1)
    click()
    expect(channel.requestInput).toHaveBeenCalledTimes(2)
    // 已被降级的视图往往仍保有焦点：窗口回到前台时终端区域内仍有焦点即申请。
    instance.textarea.focus()
    channel.requestInput.mockClear()
    window.dispatchEvent(new Event('focus'))
    expect(channel.requestInput).toHaveBeenCalledTimes(1)
    const elsewhere = document.createElement('button')
    document.body.append(elsewhere)
    elsewhere.focus()
    window.dispatchEvent(new Event('focus'))
    expect(channel.requestInput).toHaveBeenCalledTimes(1)
    // 焦点在别处时，终端区域内的点击仍算用户动作。
    click()
    expect(channel.requestInput).toHaveBeenCalledTimes(2)
    // 持有输入权后这些动作不再申请。
    runtime.setInput(true)
    focusIn()
    click()
    window.dispatchEvent(new Event('focus'))
    expect(channel.requestInput).toHaveBeenCalledTimes(2)
    // 连接不可用时不申请。
    runtime.setInput(false)
    deactivateRawTerminal('host:gesture')
    focusIn()
    click()
    window.dispatchEvent(new Event('focus'))
    expect(channel.requestInput).toHaveBeenCalledTimes(2)
  })

  it('离开视图后不再监听窗口焦点；销毁后不申请', async () => {
    const runtime = rawTerminalRuntime('host:gesture-off')
    const channel = transport()
    runtime.configure(channel)
    const instance = await terminal()
    const hostElement = host()
    const detach = runtime.attach(hostElement, 12, '主机命令输入')
    await waitFor(() => expect(instance.open).toHaveBeenCalledOnce())
    instance.textarea.focus()
    const removed = vi.spyOn(window, 'removeEventListener')
    detach()
    // 泄漏的窗口焦点监听会让已离开的会话在用户回到窗口时申请输入权。
    expect(removed).toHaveBeenCalledWith('focus', expect.any(Function))
    channel.requestInput.mockClear()
    window.dispatchEvent(new Event('focus'))
    expect(channel.requestInput).not.toHaveBeenCalled()
    disposeRawTerminal('host:gesture-off')
    instance.textarea.dispatchEvent(new FocusEvent('focusin', { bubbles: true }))
    instance.textarea.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    expect(channel.requestInput).not.toHaveBeenCalled()
  })

  it('重建后手势监听只在新容器节点上生效，旧节点的监听随之移除', async () => {
    const runtime = rawTerminalRuntime('host:gesture-rebuild')
    const channel = transport()
    runtime.configure(channel)
    const instance = await terminal()
    const hostElement = host()
    runtime.attach(hostElement, 12, '主机命令输入')
    await waitFor(() => expect(instance.open).toHaveBeenCalledOnce())
    const oldElement = instance.textarea.parentElement!
    runtime.beginReplay(0, 0, 0, true)
    const next = library.terminals[1]!
    expect(next).toBeDefined()
    const newElement = next.textarea.parentElement!
    expect(newElement).not.toBe(oldElement)
    newElement.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    newElement.dispatchEvent(new FocusEvent('focusin', { bubbles: true }))
    expect(channel.requestInput).toHaveBeenCalledTimes(2)
    oldElement.dispatchEvent(new MouseEvent('click', { bubbles: true }))
    oldElement.dispatchEvent(new FocusEvent('focusin', { bubbles: true }))
    expect(channel.requestInput).toHaveBeenCalledTimes(2)
  })
})

describe('远端尺寸', () => {
  it('只读与重放期间保持共享尺寸，取得输入权后才上报可见尺寸', async () => {
    const runtime = rawTerminalRuntime('host:watcher-size')
    const channel = transport()
    runtime.configure(channel)
    const instance = await terminal()
    runtime.applyRemoteSize(132, 43)
    runtime.attach(host(), 12, '主机命令输入')
    await waitFor(() => expect(instance.open).toHaveBeenCalled())
    expect([instance.cols, instance.rows]).toEqual([132, 43])
    expect(channel.resize).not.toHaveBeenCalled()
    runtime.beginReplay(0, 4, 0, false)
    runtime.setInput(true)
    runtime.write(bytes(4))
    expect(channel.resize).not.toHaveBeenCalled()
    instance.writes[0]!.consumed()
    expect(channel.resize).toHaveBeenCalledExactlyOnceWith(120, 40)
  })

  it('resized 帧直接调到会话目标尺寸且不回发 resize，尺寸去重沿用会话目标尺寸', async () => {
    const runtime = rawTerminalRuntime('host:size')
    const channel = transport()
    runtime.configure(channel)
    runtime.setInput(true)
    const instance = await terminal()
    const hostElement = host()
    const detach = runtime.attach(hostElement, 12, '主机命令输入')
    await waitFor(() => expect(channel.resize).toHaveBeenCalledExactlyOnceWith(120, 40))
    runtime.applyRemoteSize(132, 43)
    expect([instance.cols, instance.rows]).toEqual([132, 43])
    expect(channel.resize).toHaveBeenCalledTimes(1)
    // 另一条连接改回本地自然尺寸：去重生效，再次 fit 到同一尺寸不重复上报。
    runtime.applyRemoteSize(120, 40)
    detach()
    runtime.attach(hostElement, 12, '主机命令输入')
    expect(channel.resize).toHaveBeenCalledTimes(1)
    // 非法尺寸忽略。
    const invalid: Array<[number, number]> = [[0, 40], [132, 0], [1001, 40], [132, 1001], [132.5, 43], [Number.NaN, 43]]
    for (const [cols, rows] of invalid) runtime.applyRemoteSize(cols, rows)
    expect([instance.cols, instance.rows]).toEqual([120, 40])
    expect(channel.resize).toHaveBeenCalledTimes(1)
    // 本地容器尺寸变化仍经 fit 上报：与去重用的尺寸不同才发。
    runtime.applyRemoteSize(110, 33)
    detach()
    runtime.attach(hostElement, 12, '主机命令输入')
    expect(channel.resize).toHaveBeenLastCalledWith(120, 40)
    expect(channel.resize).toHaveBeenCalledTimes(2)
  })
})
