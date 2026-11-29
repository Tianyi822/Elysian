import type { Terminal } from '@xterm/xterm'
import type { FitAddon } from '@xterm/addon-fit'
import { observeElementSize } from '../utils/observeElementSize'
import { writeClipboardText } from '../utils/clipboardText'
import { useMessageStore } from '../stores/messageStore'
import { TERMINAL_FONT_SIZE_DEFAULT } from './terminalFontSize'
import { messageOf } from '../utils/errorMessage'
import './rawTerminal.css'

type TerminalLibrary = [typeof import('@xterm/xterm'), typeof import('@xterm/addon-fit')]

type Transport = {
  send(data: Uint8Array): Promise<void>
  resize(cols: number, rows: number): Promise<void>
  acknowledge(bytes: number): void
  onError(message: string): void
  /**
   * 用户在终端区域点击、以用户动作把焦点移进终端，或窗口回到前台而终端区域内仍保有焦点：
   * 本连接未持有输入权时申请，由 store 决定是否发送 claim（非本次登录创建的会话不响应这类触发）。
   */
  requestInput?(): void
  /** 截断的全量重放结束在备用屏幕上：画面可能有洞，由用户决定是否重绘。 */
  onRedrawNeeded?(): void
}

/** 一块已交给 xterm 的字节。stream 为假的是重放前缀：写入与确认照常，不计入流末端。 */
type Written = { bytes: number; stream: boolean; generation: number; instance: number }

/**
 * 接管后要等 xterm 处理完服务端的重放区间与前缀，才能恢复输入和实时查询应答。
 */
type Replay = {
  end: number
  truncated: boolean
  prefixBytes: number
  started: boolean
  prefixPending: boolean
  active: boolean
  redrawReported: boolean
}

const MAX_PENDING_BYTES = 1024 * 1024
/** 会话尺寸的合法范围，与 resize 帧一致。 */
const MAX_DIMENSION = 1000

let library: Promise<TerminalLibrary> | undefined
function loadLibrary() {
  library ??= Promise.all([import('@xterm/xterm'), import('@xterm/addon-fit'), import('@xterm/xterm/css/xterm.css')]).then(([terminal, fit]) => [terminal, fit])
  return library
}

/**
 * 一条会话只持有一份 xterm 缓冲区；离开页面仅移走 DOM，不回放无限日志。
 * 会话归面板持有，本实例在多次接管之间保留：已提交末端是向服务端续传的依据，
 * 重放与输入权只决定此刻 xterm 是否接受输入。
 */
class RawTerminalRuntime {
  private terminal?: Terminal
  private fit?: FitAddon
  private modules?: TerminalLibrary
  private element: HTMLElement
  private mounted?: HTMLElement
  private transport?: Transport
  /** 交给运行实例、尚未交给 xterm 的块。 */
  private pending: Array<{ data: Uint8Array; record: Written }> = []
  private pendingBytes = 0
  private disposed = false
  private interactive = true
  /** 是否持有输入权。默认不持有：由 store 按 attached 的 input 与 control 帧告知。 */
  private hasInput = false
  private stdinOff = true
  /** 程序性聚焦标志：这次聚焦产生的 focusin 不是用户动作，不申请输入权。 */
  private programmaticFocus = false
  private opened = false
  private detachObservers?: () => void
  private fontSize = TERMINAL_FONT_SIZE_DEFAULT
  private label = '命令输入'
  private lastSize?: string
  private initialRemoteSize?: { cols: number; rows: number }
  private initializationError?: string
  private ready: Promise<void>
  /** 连接代次：每次 configure 加一。旧代次的写完成回调只计数、不确认。 */
  private generation = 0
  /** xterm 实例代次：每次重建加一。旧实例迟到的回调整个作废。 */
  private instance = 0
  /** 已提交末端：已交给 xterm 的流字节末端，含仍在写队列里的块。 */
  private committedEnd = 0
  /** 已处理末端：写完成回调已触发的流字节末端，所有代次累计。 */
  private processedEnd = 0
  /** 已确认末端：已向当前代次连接发送 ack 的流字节末端。 */
  private ackedEnd = 0
  private replay?: Replay

  constructor() {
    this.element = this.createElement()
    this.ready = loadLibrary().then((modules) => {
      this.modules = modules
      if (this.disposed) return
      this.createTerminal()
      this.openIfMounted()
      this.flush()
    }).catch(error => {
      this.initializationError = messageOf(error, '终端组件加载失败')
      this.fail(error)
    })
  }

  /** 绑定一条连接（新会话的打开，或重新接管），进入新的连接代次。接管流程随后调用 beginReplay。 */
  configure(transport: Transport) {
    if (this.disposed) return
    this.generation += 1
    this.transport = transport
    this.interactive = true
    if (this.initializationError) { this.fail(new Error(this.initializationError)); return }
    // 上一条连接没收完的重放随之作废；新连接的重放窗口由随后的 beginReplay 给出。
    this.replay = undefined
    this.lastSize = undefined
    this.resize()
    this.flush()
  }

  /** 续传与自动重新接管使用的偏移：本地已提交的流末端。 */
  resumeOffset(): number { return this.committedEnd }

  /** 三个流末端的只读视图，相对会话输出流起点，前缀不计入。 */
  streamOffsets(): { committed: number; processed: number; acked: number } {
    return { committed: this.committedEnd, processed: this.processedEnd, acked: this.ackedEnd }
  }

  /**
   * 接管现有会话：服务端从 from 起补发到 end（attached 时刻的流末端），之后转入实时输出；
   * prefixBytes 大于 0 时本连接的第一个二进制消息整条是重放前缀。
   * 必须先于这条连接的任何输出字节调用（configure 之后、投递早到的帧之前）。
   * reset 为真（from 不等于本机请求的偏移：此前写入的内容已不在保留范围，或本地根本没有缓冲）时
   * 销毁旧 xterm 实例与容器节点、按原选项重建并重新挂载——不做 terminal.reset()，旧实例写缓冲里
   * 可能还有未处理的块；为假（续传）时保留实例，旧代次仍在途的块处理完也计入已处理末端。
   * truncated 缺省与 reset 相同：按协议 from = max(offset, base)，from 大于请求的偏移即发生过淘汰。
   */
  beginReplay(from: number, end: number, prefixBytes: number, reset: boolean, truncated = reset): void {
    if (this.disposed || !Number.isSafeInteger(from) || !Number.isSafeInteger(end) || !Number.isSafeInteger(prefixBytes)) return
    if (from < 0 || prefixBytes < 0 || from > end) return
    this.replay = {
      end, truncated, prefixBytes, started: false, prefixPending: prefixBytes > 0,
      active: prefixBytes > 0 || (reset ? from : this.processedEnd) < end,
      redrawReported: false,
    }
    if (reset) {
      // 从头重建屏幕：三个流末端重置为 from，排队与在途的块一并作废。
      this.committedEnd = this.processedEnd = this.ackedEnd = from
      this.pending = []
      this.pendingBytes = 0
      this.rebuild()
    } else {
      // 续传：已处理末端继续累计；新连接的确认从 from 起算，旧代次的回调不再向它确认。
      this.ackedEnd = from
    }
    this.applyStdin()
  }

  /** 是否持有输入权（attached 的 input 与 control 帧）。不持有则只读渲染，任何查询都不应答。 */
  setInput(hasInput: boolean) {
    this.hasInput = hasInput
    this.applyStdin()
  }

  /** 输出字节。每条消息的长度在交给 xterm 时计入已提交末端，重放前缀不计入。 */
  write(data: Uint8Array) {
    if (this.disposed) return
    if (this.pendingBytes + data.byteLength > MAX_PENDING_BYTES) {
      this.fail(new Error('终端输出缓冲区已满，请重新连接'))
      return
    }
    const record: Written = { bytes: data.byteLength, stream: true, generation: this.generation, instance: this.instance }
    const replay = this.replay
    if (replay && !replay.started) {
      // prefixBytes 大于 0 时，连接上的第一条消息整条是前缀。
      replay.started = true
      record.stream = replay.prefixBytes === 0
    }
    if (record.stream) this.committedEnd += data.byteLength
    this.pending.push({ data, record })
    this.pendingBytes += data.byteLength
    this.flush()
  }

  /** resized 帧：会话目标尺寸被另一条连接改变。直接调到该尺寸且不回发 resize。 */
  applyRemoteSize(cols: number, rows: number) {
    if (this.disposed || !Number.isInteger(cols) || !Number.isInteger(rows) || cols < 1 || rows < 1 || cols > MAX_DIMENSION || rows > MAX_DIMENSION) return
    // 先记下去重用的尺寸：resize 触发的 onResize 不会再上报。
    this.lastSize = `${cols}:${rows}`
    if (this.terminal) this.terminal.resize(cols, rows)
    else this.initialRemoteSize = { cols, rows }
  }

  setInteractive(interactive: boolean) {
    this.interactive = interactive
    this.applyStdin()
  }

  disconnect() {
    this.generation += 1
    this.transport = undefined
    this.hasInput = false
    this.setInteractive(false)
  }

  private createTerminal(cols?: number, rows?: number) {
    if (!this.modules) return
    const [{ Terminal: Xterm }, { FitAddon: Fit }] = this.modules
    const terminal = this.terminal = new Xterm({
      cols: cols ?? this.initialRemoteSize?.cols ?? 100, rows: rows ?? this.initialRemoteSize?.rows ?? 30,
      scrollback: 5000, cursorBlink: true, convertEol: false,
      allowTransparency: true, fontSize: this.fontSize,
      fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace',
      disableStdin: this.stdinDisabled(),
    })
    this.fit = new Fit()
    terminal.loadAddon(this.fit)
    terminal.onData(data => this.send(new TextEncoder().encode(data)))
    terminal.onBinary(data => this.send(Uint8Array.from(data, character => character.charCodeAt(0) & 255)))
    terminal.onResize(({ cols, rows }) => this.sendSize(cols, rows))
    terminal.attachCustomKeyEventHandler(event => {
      if (event.type === 'keydown' && event.metaKey && !event.ctrlKey && event.key.toLowerCase() === 'c') {
        event.preventDefault()
        this.copySelection()
        return false
      }
      return true
    })
    this.applyTheme()
  }

  /** 全量重放时重建：旧实例连同它写缓冲里的在途块一起作废，视图仍挂载则重新挂载。 */
  private rebuild() {
    const previous = this.terminal
    const size = previous && { cols: previous.cols, rows: previous.rows }
    const host = this.mounted
    if (host) this.unmountView()
    this.instance += 1
    this.terminal = undefined
    this.fit = undefined
    this.opened = false
    previous?.dispose()
    this.discardElement(this.element)
    this.element = this.createElement()
    try {
      if (size) this.createTerminal(size.cols, size.rows)
    } catch (error) {
      // 与初次加载失败同一口径：向当前连接报中文错误，之后每次 configure 都复述它。
      this.initializationError = messageOf(error, '终端组件加载失败')
      this.fail(error)
    }
    if (host) this.mountView()
  }

  private fail(error: unknown) {
    const message = messageOf(error, '终端组件加载失败')
    this.transport?.onError(message)
  }

  /** 重放阶段与只读落到同一个结果：xterm 的 disableStdin 为真。 */
  private stdinDisabled(): boolean {
    return !this.interactive || !this.hasInput || (this.replay?.active ?? false)
  }

  private applyStdin() {
    const disabled = this.stdinDisabled()
    const changed = disabled !== this.stdinOff
    this.stdinOff = disabled
    if (this.terminal) this.terminal.options.disableStdin = disabled
    // 三者重新成立且视图已挂载：自动聚焦，用户不必再点一次。
    if (changed && !disabled) {
      this.lastSize = undefined
      this.resize()
      this.focusIfAble()
    }
  }

  /** xterm 在 disableStdin 为真时已在源头丢弃；这里再拦一道，重放阶段与只读都不放行。 */
  private send(data: Uint8Array) {
    if (this.stdinDisabled() || this.disposed) return
    const transport = this.transport
    void transport?.send(data).catch(error => {
      if (this.transport === transport) this.fail(error)
    })
  }

  private flush() {
    if (!this.terminal || !this.transport || this.disposed) return
    for (const { data, record } of this.pending.splice(0)) {
      this.pendingBytes -= data.byteLength
      // 尚未绑定连接时排队的块（库加载中）归首次绑定的那条连接。
      if (record.generation === 0) record.generation = this.generation
      this.terminal.write(data, () => this.consumed(record))
    }
  }

  private consumed(record: Written) {
    // 销毁后或重建前旧实例的回调：那块已作废，不确认迟到消费。
    if (this.disposed || record.instance !== this.instance) return
    if (record.stream) this.processedEnd += record.bytes
    if (record.generation === this.generation) {
      // 回调属于当前代次才确认：前缀照常按整条消息确认，流字节再累加已确认末端。
      // 旧代次的回调只计数——那些块已计入已提交末端、服务端不会重发，向新连接确认会超出它的未确认量。
      if (record.stream) this.ackedEnd += record.bytes
      else if (this.replay) this.replay.prefixPending = false
      try { this.transport?.acknowledge(record.bytes) } catch (error) { this.fail(error) }
    }
    this.finishReplay()
  }

  private finishReplay() {
    const replay = this.replay
    // 以已处理末端判定：此刻 xterm 已解析完重放的全部内容，尾段里的终端查询不会在屏蔽解除后才被应答。
    if (!replay?.active || replay.prefixPending || this.processedEnd < replay.end) return
    replay.active = false
    this.applyStdin()
    if (replay.truncated && !replay.redrawReported && this.terminal?.buffer.active.type === 'alternate') {
      replay.redrawReported = true
      try { this.transport?.onRedrawNeeded?.() } catch (error) { this.fail(error) }
    }
  }

  private applyTheme() {
    if (!this.terminal) return
    const styles = getComputedStyle(document.documentElement)
    const color = (name: string, fallback: string) => styles.getPropertyValue(name).trim() || fallback
    const foreground = color('--t-fg', '#eaecf5')
    const selection = color('--t-line', '#39485f')
    this.terminal.options.theme = {
      background: '#00000000', foreground,
      cursor: foreground, cursorAccent: color('--t-bg', '#111827'),
      selectionBackground: selection, selectionForeground: foreground, selectionInactiveBackground: selection,
    }
  }

  private resize() {
    if (this.stdinDisabled() || !this.mounted || this.mounted.clientWidth <= 0 || this.mounted.clientHeight <= 0 || !this.opened) return
    this.fit?.fit()
    // 初次尺寸碰巧等于默认值时仍同步给服务端。
    if (this.terminal) this.sendSize(this.terminal.cols, this.terminal.rows)
  }

  private sendSize(cols: number, rows: number) {
    const size = `${cols}:${rows}`
    const transport = this.transport
    if (!transport || this.disposed || this.stdinDisabled() || this.lastSize === size) return
    this.lastSize = size
    void transport.resize(cols, rows).catch(error => {
      if (this.transport === transport) this.fail(error)
    })
  }

  /** 连接可用、不在重放阶段、持有输入权三者同时成立且视图已挂载才自动聚焦。 */
  private focusIfAble() {
    if (this.disposed || !this.mounted || !this.terminal || !this.opened || this.stdinDisabled()) return
    // 终端已保有焦点时不再重复聚焦。
    if (document.activeElement === this.terminal.textarea) return
    this.programmaticFocus = true
    try { this.terminal.focus() } finally { this.programmaticFocus = false }
  }

  /** 用户动作表明要操作这条会话：连接可用且未持有输入权时交给 store 申请。 */
  private requestInput() {
    if (this.disposed || !this.interactive || this.hasInput || !this.transport) return
    try { this.transport.requestInput?.() } catch (error) { this.fail(error) }
  }

  private onGesture = () => this.requestInput()
  private onFocusIn = () => { if (!this.programmaticFocus) this.requestInput() }
  private onWindowFocus = () => { if (this.element.contains(document.activeElement)) this.requestInput() }

  private createElement(): HTMLElement {
    const element = document.createElement('div')
    element.className = 'elysian-raw-terminal h-full min-h-0 w-full'
    element.addEventListener('click', this.onGesture)
    element.addEventListener('focusin', this.onFocusIn)
    return element
  }

  private discardElement(element: HTMLElement) {
    element.removeEventListener('click', this.onGesture)
    element.removeEventListener('focusin', this.onFocusIn)
    element.remove()
  }

  private openIfMounted() {
    if (!this.mounted || !this.terminal) return
    if (!this.opened) { this.terminal.open(this.element); this.opened = true }
    this.terminal.textarea?.setAttribute('aria-label', this.label)
    this.resize()
    this.focusIfAble()
  }

  private mountView() {
    const host = this.mounted
    if (!host) return
    host.append(this.element)
    if (this.terminal) this.terminal.options.fontSize = this.fontSize
    this.applyTheme()
    this.openIfMounted()
    const disconnectSize = observeElementSize([host], () => this.resize())
    const themeObserver = new MutationObserver(() => this.applyTheme())
    themeObserver.observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme'] })
    const copy = () => this.copySelection()
    host.addEventListener('mouseup', copy)
    // 只靠 focusin 不够：已被降级的视图里终端往往仍保有焦点，用户回到窗口不会再产生 focusin。
    window.addEventListener('focus', this.onWindowFocus)
    this.detachObservers = () => {
      disconnectSize()
      themeObserver.disconnect()
      host.removeEventListener('mouseup', copy)
      window.removeEventListener('focus', this.onWindowFocus)
    }
  }

  private unmountView() {
    this.detachObservers?.()
    this.detachObservers = undefined
    this.element.remove()
  }

  attach(host: HTMLElement, fontSize: number, label: string): () => void {
    if (this.disposed) return () => {}
    this.unmountView()
    this.mounted = host
    this.fontSize = fontSize
    this.label = label
    this.mountView()
    void this.ready.then(() => { if (this.mounted === host) this.openIfMounted() }).catch(error => this.fail(error))
    return () => {
      if (this.mounted !== host) return
      this.unmountView()
      this.mounted = undefined
    }
  }

  copySelection() {
    const text = this.terminal?.getSelection()
    if (!text) return
    void writeClipboardText(text).then(
      () => useMessageStore.getState().notify({ tone: 'success', message: '已复制终端选中文本' }),
      () => useMessageStore.getState().notify({ tone: 'danger', message: '复制终端选中文本失败，请手动复制或检查浏览器剪贴板权限。' }),
    )
  }

  dispose() {
    if (this.disposed) return
    this.disposed = true
    this.unmountView()
    this.terminal?.dispose()
    this.discardElement(this.element)
    this.pending = []
    this.pendingBytes = 0
    this.mounted = undefined
    this.transport = undefined
  }
}

const runtimes = new Map<string, RawTerminalRuntime>()
export function rawTerminalRuntime(key: string): RawTerminalRuntime {
  let runtime = runtimes.get(key)
  if (!runtime) { runtime = new RawTerminalRuntime(); runtimes.set(key, runtime) }
  return runtime
}
export function disposeRawTerminal(key: string) { runtimes.get(key)?.dispose(); runtimes.delete(key) }
export function deactivateRawTerminal(key: string) { runtimes.get(key)?.disconnect() }
export function disposeAllRawTerminals() { for (const runtime of runtimes.values()) runtime.dispose(); runtimes.clear() }
