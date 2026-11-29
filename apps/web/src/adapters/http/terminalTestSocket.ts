import type { TerminalSocket } from './terminalWsAdapter'
/** 协议测试的最小 WS 接缝，不模拟终端渲染。 */
export class TestTerminalSocket implements TerminalSocket {
  readyState = 0
  binaryType = ''
  bufferedAmount = 0
  sent: Array<string | Uint8Array<ArrayBuffer>> = []
  closed?: { code: number; reason: string }
  private listeners = new Map<string, Array<(event: never) => void>>()
  constructor(readonly url: string) {}
  addEventListener(type: string, listener: ((event: never) => void) | (() => void)): void {
    const listeners = this.listeners.get(type) ?? []
    listeners.push(listener)
    this.listeners.set(type, listeners)
  }
  emit(type: string, event = {}) { for (const listener of this.listeners.get(type) ?? []) listener(event as never) }
  open() { this.readyState = 1; this.emit('open') }
  /** 服务端首帧 ready（protocol=3）：open 的回执。 */
  ready(id = 'session-1', session: Record<string, unknown> = {}) {
    this.open()
    this.emit('message', { data: JSON.stringify({
      type: 'ready', protocol: 3, session: { id, kind: 'host', user: 'root', hostLabel: 'host', ...session },
      cols: 100, rows: 30, attached: 1, input: true, own: true,
    }) })
  }
  /** 服务端首帧 attached（protocol=3）：attach 的回执，默认是只读接管、全量重放自 0 起、无前缀。 */
  attached(id = 'session-1', fields: Record<string, unknown> = {}, session: Record<string, unknown> = {}) {
    this.open()
    this.emit('message', { data: JSON.stringify({
      type: 'attached', protocol: 3, session: { id, kind: 'host', user: 'root', hostLabel: 'host', ...session },
      from: 0, end: 0, truncated: false, prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: false, own: true, ...fields,
    }) })
  }
  /** 以给定文本原样作为服务端消息送达（不经 JSON 改写）。 */
  text(data: string) { this.emit('message', { data }) }
  send(data: string | Uint8Array<ArrayBuffer>) { this.sent.push(data) }
  close(code = 1000, reason = '') { this.readyState = 3; this.closed = { code, reason }; this.emit('close', { code, reason }) }
}
