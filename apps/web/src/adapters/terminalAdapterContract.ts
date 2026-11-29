import { describe, expect, it } from 'vitest'
import type { HostTerminalFrame, HostTerminalHandlers, TerminalAdapter, TerminalAttachInfo } from '../contracts/adapters'
export const collectFrames = (frames: HostTerminalFrame[]): HostTerminalHandlers => ({ onFrame: (_id, frame) => frames.push(frame), onClose: () => {} })

/** 按运行方式证明「这条会话现在能接受输入」：repl 走受控求值，pty 走原始字节。 */
async function expectAcceptsInput(adapter: TerminalAdapter, sessionId: string): Promise<void> {
  if (adapter.mode === 'repl') expect((await adapter.executeCommand!(sessionId, 'whoami')).lines.length).toBeGreaterThan(0)
  else await adapter.sendInput(sessionId, Uint8Array.of(3))
}

type AttachFacts = Pick<TerminalAttachInfo, 'id' | 'from' | 'truncated' | 'prefixBytes'>

/**
 * 本机域与容器域共用的接管断言。本地没有缓冲、从 0 接管：服务端没有更早的内容可补，
 * 回执必须交代这一点——起点为 0、未截断、不带前缀。
 */
export async function expectAttachesFromScratch(attach: Promise<TerminalAttachInfo>, sessionId: string): Promise<TerminalAttachInfo> {
  const info = await attach
  expect(info).toMatchObject({ id: sessionId, from: 0, truncated: false, prefixBytes: 0 } satisfies AttachFacts)
  expect(info.end).toBeGreaterThanOrEqual(info.from)
  return info
}

export function runTerminalAdapterContract(make: () => TerminalAdapter): void {
  describe('TerminalAdapter 会话契约', () => {
    it('分配独立身份并能关闭', async () => {
      const adapter = make()
      const first = await adapter.connect(collectFrames([]))
      const second = await adapter.connect(collectFrames([]))
      expect(first.id).not.toBe(second.id)
      expect(first.user).not.toBe('')
      expect(first.hostLabel).not.toBe('')
      await adapter.disconnect(first.id)
      await expect(adapter.sendInput(first.id, new TextEncoder().encode('whoami\r'))).rejects.toThrow('终端会话不存在')
      await adapter.disconnect(second.id)
    })
    it('按运行方式提供真实字节通道或确定性命令求值', async () => {
      const adapter = make()
      const session = await adapter.connect(collectFrames([]))
      if (adapter.mode === 'repl') {
        expect((await adapter.executeCommand!(session.id, 'whoami')).lines.length).toBeGreaterThan(0)
        expect(adapter.completions!(session.id, '')).toContain('whoami')
      } else {
        await adapter.resize(session.id, 90, 25)
        await adapter.sendInput(session.id, Uint8Array.of(3))
      }
      await adapter.disconnect(session.id)
    })
    it('disconnect 只离开：会话仍在列表里，重新接管拿回输入，结束后才从列表消失', async () => {
      const adapter = make()
      const session = await adapter.connect(collectFrames([]))
      const listed = (await adapter.listSessions()).find(({ id }) => id === session.id)
      expect(listed).toMatchObject({ id: session.id, kind: 'host', user: session.user, hostLabel: session.hostLabel, own: true, starting: false })
      expect(listed!.attached).toBeGreaterThanOrEqual(1)
      await adapter.disconnect(session.id)
      // 只离开：没有本地连接时不能继续发送，但会话本身还在。
      await expect(adapter.sendInput(session.id, new TextEncoder().encode('whoami\r'))).rejects.toThrow('终端会话不存在')
      const afterLeave = (await adapter.listSessions()).find(({ id }) => id === session.id)
      expect(afterLeave).toMatchObject({ own: true, attached: 0 })
      // 会话由本次登录创建且此刻没有输入连接：接管者直接持有输入权。
      const attach = await expectAttachesFromScratch(adapter.attach(session.id, 0, collectFrames([])), session.id)
      expect(attach).toMatchObject({ own: true, input: true })
      await expectAcceptsInput(adapter, session.id)
      await adapter.claimInput(session.id)
      await expectAcceptsInput(adapter, session.id)
      await adapter.endSession(session.id)
      expect((await adapter.listSessions()).map(({ id }) => id)).not.toContain(session.id)
      await expect(adapter.sendInput(session.id, new TextEncoder().encode('whoami\r'))).rejects.toThrow('终端会话不存在')
    })
    it('列表里的会话都能接管；已结束的会话不能再接管，重复结束不报错', async () => {
      const adapter = make()
      const session = await adapter.connect(collectFrames([]))
      const [listed] = await adapter.listSessions()
      expect(listed).toBeDefined()
      await expectAttachesFromScratch(adapter.attach(listed!.id, 0, collectFrames([])), listed!.id)
      await adapter.endSession(session.id)
      await expect(adapter.attach(session.id, 0, collectFrames([]))).rejects.toThrow()
      await expect(adapter.endSession(session.id)).resolves.toBeUndefined()
    })
  })
}
