import type { HostTerminalHandlers, HostTerminalSessionInfo, TerminalAttachInfo } from '../../contracts/adapters'
import { containerTerminalCompletions, execContainerCommand } from './containerTerminal'
import type { MockDataset } from './dataset'

type MockContainerTerminalSession = {
  containerId: string
  hostLabel: string
  /** 本地是否仍持有这条会话的连接；只离开后为假，会话本身保留到 endTerminal。 */
  attached: boolean
}

/**
 * 容器演示终端：只提供确定性命令求值。会话跨 disconnectTerminal 保留（只离开），
 * attachTerminal 重新接管，endTerminal 才删除；与真实适配层同一接口。
 */
export class MockContainerTerminal {
  private nextTerminalId = 1
  private readonly terminalSessions = new Map<string, MockContainerTerminalSession>()

  constructor(private readonly dataset: () => MockDataset) {}

  async connectTerminal(
    containerId: string,
    _handlers: HostTerminalHandlers,
  ): Promise<HostTerminalSessionInfo> {
    const container = this.container(containerId)
    const id = `ctr-term-${this.nextTerminalId}`
    this.nextTerminalId += 1
    this.terminalSessions.set(id, { containerId, hostLabel: container.name, attached: true })
    return { id, kind: 'container', containerId, user: 'demo', hostLabel: container.name, prompt: '$ ' }
  }

  async attachTerminal(
    sessionId: string,
    _offset: number,
    _handlers: HostTerminalHandlers,
  ): Promise<TerminalAttachInfo> {
    const session = this.session(sessionId)
    session.attached = true
    return {
      id: sessionId, kind: 'container', containerId: session.containerId, user: 'demo', hostLabel: session.hostLabel, prompt: '$ ',
      from: 0, end: 0, truncated: false, prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: true, own: true,
    }
  }

  async claimTerminalInput(sessionId: string): Promise<void> {
    this.requireTerminalSession(sessionId)
  }

  /** 结束是幂等的：会话不存在或已结束时同样成功。 */
  async endTerminal(sessionId: string): Promise<void> {
    this.terminalSessions.delete(sessionId)
  }

  async executeTerminalCommand(sessionId: string, command: string) {
    const session = this.requireTerminalSession(sessionId)
    const container = this.container(session.containerId)
    const image = this.dataset().images.find((candidate) => candidate.id === container.imageId)
    if (!image) throw new Error('容器所用镜像不存在，无法执行演示终端命令')
    return execContainerCommand(container, image, command)
  }

  async sendTerminalInput(sessionId: string, _data: Uint8Array): Promise<void> {
    this.requireTerminalSession(sessionId)
    throw new Error('演示终端不提供真实 PTY')
  }

  async resizeTerminal(sessionId: string, _cols: number, _rows: number): Promise<void> {
    this.requireTerminalSession(sessionId)
  }

  acknowledgeTerminal(_sessionId: string, _bytes: number): void {}

  terminalCompletions(sessionId: string, input: string): readonly string[] {
    this.requireTerminalSession(sessionId)
    return containerTerminalCompletions(input)
  }

  /** 只离开：会话保留，没有本地连接时不能再操作。 */
  async disconnectTerminal(sessionId: string): Promise<void> {
    this.requireTerminalSession(sessionId).attached = false
  }

  cancelTerminalConnect(): void {}

  private container(containerId: string) {
    const container = this.dataset().containers.find((candidate) => candidate.id === containerId)
    if (!container) throw new Error('容器不存在，无法执行演示终端命令')
    return container
  }

  /** 会话不存在即已结束：与服务端拒绝接管已结束会话的原因一致。 */
  private session(sessionId: string): MockContainerTerminalSession {
    const session = this.terminalSessions.get(sessionId)
    if (!session) throw new Error('终端会话已结束')
    return session
  }

  /** 没有本地连接时不能继续操作——会话本身可能仍在。 */
  private requireTerminalSession(sessionId: string): MockContainerTerminalSession {
    const session = this.terminalSessions.get(sessionId)
    if (!session?.attached) throw new Error(`终端会话不存在 ${sessionId}`)
    return session
  }
}
