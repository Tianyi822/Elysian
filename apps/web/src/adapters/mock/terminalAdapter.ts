import type { HostTerminalHandlers, HostTerminalSessionInfo, TerminalAdapter, TerminalAttachInfo, TerminalSessionSummary } from '../../contracts/adapters'
import { execHostCommand, hostTerminalCompletions, HOST_LABEL, HOST_PROMPT, HOST_USER } from './hostTerminal'

type MockHostTerminalSession = { createdAt: number; lastActivityAt: number; attached: boolean }

/**
 * 演示只提供确定性命令求值；不模拟字节协议或终端编辑器。
 * 与真实适配层同一接口：会话在适配层内存里跨 disconnect 保留（disconnect 只离开），
 * listSessions 列出它们（全部是本次登录创建的本机会话），endSession 才删除；
 * 刷新页面回到种子状态。演示里只有一个登录、会话没有输出流，接管恒为从头、直接持有输入权。
 */
export class MockTerminalAdapter implements TerminalAdapter {
  readonly mode = 'repl' as const
  private nextId = 1
  private readonly sessions = new Map<string, MockHostTerminalSession>()
  reset(): void { this.nextId = 1; this.sessions.clear() }
  async connect(_handlers: HostTerminalHandlers): Promise<HostTerminalSessionInfo> {
    const id = `term-${this.nextId++}`
    const now = Date.now()
    this.sessions.set(id, { createdAt: now, lastActivityAt: now, attached: true })
    return { id, kind: 'host', user: HOST_USER, hostLabel: HOST_LABEL, prompt: HOST_PROMPT }
  }
  async attach(id: string, _offset: number, _handlers: HostTerminalHandlers): Promise<TerminalAttachInfo> {
    const session = this.sessions.get(id)
    // 列表里没有就是已结束：与服务端拒绝接管已结束会话的原因一致。
    if (!session) throw new Error('终端会话已结束')
    session.attached = true
    return {
      id, kind: 'host', user: HOST_USER, hostLabel: HOST_LABEL, prompt: HOST_PROMPT,
      from: 0, end: 0, truncated: false, prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: true, own: true,
    }
  }
  async claimInput(id: string): Promise<void> { this.requireAttached(id) }
  async listSessions(): Promise<readonly TerminalSessionSummary[]> {
    return [...this.sessions].map(([id, session]) => ({
      id, kind: 'host', user: HOST_USER, hostLabel: HOST_LABEL,
      createdAt: session.createdAt, lastActivityAt: session.lastActivityAt,
      cols: 100, rows: 30, attached: session.attached ? 1 : 0, starting: false, own: true,
    }))
  }
  /** 结束是幂等的：会话不存在或已结束时同样成功。 */
  async endSession(id: string): Promise<void> { this.sessions.delete(id) }
  async sendInput(id: string, _data: Uint8Array): Promise<void> { this.requireAttached(id); throw new Error('演示终端不提供真实 PTY') }
  async resize(id: string, _cols: number, _rows: number): Promise<void> { this.requireAttached(id) }
  acknowledge(_id: string, _bytes: number): void {}
  async executeCommand(id: string, command: string) { this.requireAttached(id).lastActivityAt = Date.now(); return execHostCommand(command) }
  completions(id: string, input: string): readonly string[] { this.requireAttached(id); return hostTerminalCompletions(input) }
  /** 只离开：会话保留在列表里，没有本地连接时不能再操作。 */
  async disconnect(id: string): Promise<void> { this.requireAttached(id).attached = false }
  /** 没有本地连接时不能继续操作——会话本身可能仍在，与断开后不可再发送的现状一致。 */
  private requireAttached(id: string): MockHostTerminalSession {
    const session = this.sessions.get(id)
    if (!session?.attached) throw new Error(`终端会话不存在 ${id}`)
    return session
  }
}
