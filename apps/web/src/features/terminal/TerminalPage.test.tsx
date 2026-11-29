import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import type { CommandTerminalProps } from '../../components/terminal/CommandTerminal'
import type { HostTerminalHandlers, HostTerminalSessionInfo, TerminalAdapter, TerminalAttachInfo, TerminalSessionSummary } from '../../contracts/adapters'
import { renderApp } from '../../test/renderApp'
import { useTerminalsStore } from '../../stores/terminalsStore'
import { createMockGateway } from '../../adapters/mock/gateway'

const runtime = vi.hoisted(() => ({
  configure: vi.fn(), write: vi.fn(), setInteractive: vi.fn(), setInput: vi.fn(),
  beginReplay: vi.fn(), applyRemoteSize: vi.fn(), resumeOffsetValue: 0,
}))
vi.mock('../../terminal/rawTerminalRuntime', () => ({
  rawTerminalRuntime: () => ({
    configure: runtime.configure, write: runtime.write, setInteractive: runtime.setInteractive,
    setInput: runtime.setInput, beginReplay: runtime.beginReplay, applyRemoteSize: runtime.applyRemoteSize,
    resumeOffset: () => runtime.resumeOffsetValue,
  }),
  disposeRawTerminal: vi.fn(), deactivateRawTerminal: vi.fn(),
}))
vi.mock('../../components/terminal/CommandTerminal', () => ({
  CommandTerminal: (props: CommandTerminalProps) => <div role="log" data-session={props.sessionKey} style={{ fontSize: props.fontSize }} onWheel={event => { if (event.ctrlKey) props.onFontZoom?.(event.deltaY < 0 ? 1 : -1) }}><button onClick={() => void props.execute('help')}>执行演示命令</button>{props.prompt}</div>,
}))
vi.mock('../../components/terminal/RawTerminalViewport', () => ({ RawTerminalViewport: ({ sessionKey }: { sessionKey: string }) => <div data-testid="raw-terminal">{sessionKey}</div> }))

const SUMMARY = (overrides: Partial<TerminalSessionSummary> & { id?: string } = {}): TerminalSessionSummary => ({
  id: 's1', kind: 'host', user: 'root', hostLabel: 'linux', createdAt: 1, lastActivityAt: 1,
  cols: 100, rows: 30, attached: 1, starting: false, own: true, ...overrides,
})

function fakePtyTerminal(overrides: Partial<TerminalAdapter> = {}) {
  const handlerMap = new Map<string, HostTerminalHandlers>()
  const { attach: attachOverride, connect: connectOverride, ...rest } = overrides
  const defaultAttach = async (sessionId: string): Promise<TerminalAttachInfo> => ({
    id: sessionId, kind: 'host', user: 'root', hostLabel: 'linux', from: 0, end: 0, truncated: false,
    prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: true, own: true,
  })
  const adapter = {
    mode: 'pty' as const,
    connect: vi.fn<(handlers: HostTerminalHandlers) => Promise<HostTerminalSessionInfo>>(async handlers => {
      handlerMap.set('opened-1', handlers)
      return connectOverride ? connectOverride(handlers) : { id: 'opened-1', kind: 'host' as const, user: 'root', hostLabel: 'linux' }
    }),
    // handlers 的登记与返回值解耦：覆盖 attach/connect 的返回值不影响帧注入。
    attach: vi.fn<(sessionId: string, offset: number, handlers: HostTerminalHandlers) => Promise<TerminalAttachInfo>>(async (sessionId, offset, handlers) => {
      handlerMap.set(sessionId, handlers)
      return attachOverride ? attachOverride(sessionId, offset, handlers) : defaultAttach(sessionId)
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
  // overrides 只补非 mock 成员；attach/connect 的返回值在工厂内经 attachOverride 处理。
  Object.assign(adapter, rest)
  return { adapter, handlers: (id: string) => handlerMap.get(id) }
}

/** pty 网关：终端片换成假适配器，其余片仍是内存演示。 */
function ptyGateway(rows: TerminalSessionSummary[], overrides: Partial<TerminalAdapter> = {}) {
  const { adapter, handlers } = fakePtyTerminal({ ...overrides })
  adapter.listSessions.mockResolvedValue(rows)
  return { gateway: { ...createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' }), terminals: adapter }, adapter, handlers }
}

beforeEach(() => { useTerminalsStore.getState().resetLocal(); vi.clearAllMocks(); runtime.resumeOffsetValue = 0 })

describe('终端页面集成', () => {
  it('空列表自动新建会话并显示第三方 REPL，命令交给演示适配器', async () => {
    const gateway = createMockGateway()
    const execute = vi.spyOn(gateway.terminals, 'executeCommand')
    renderApp('/terminals', { gateway })
    const button = await screen.findByRole('button', { name: '执行演示命令' })
    fireEvent.click(button)
    expect(execute).toHaveBeenCalledWith(expect.any(String), 'help')
    expect(screen.getByRole('log')).toHaveAttribute('data-session', expect.stringContaining('host:'))
  })

  it('建立多个会话并经过结束确认关闭，关闭最后一个保持空态', async () => {
    const user = userEvent.setup()
    const gateway = createMockGateway()
    renderApp('/terminals', { gateway })
    await screen.findByRole('log')
    await user.click(screen.getByRole('button', { name: '新建终端' }))
    await waitFor(() => expect(useTerminalsStore.getState().sessions).toHaveLength(2))
    await user.click(screen.getByRole('button', { name: '关闭 ops@elysian-demo 1' }))
    expect(screen.getByRole('dialog', { name: '结束这条终端会话？' })).toBeInTheDocument()
    expect(screen.getByText('「ops@elysian-demo 1」里正在运行的命令会立即中断，这条会话将从所有设备上移除。')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '结束会话' }))
    expect(useTerminalsStore.getState().sessions).toHaveLength(1)
    await user.click(screen.getByRole('button', { name: '关闭 ops@elysian-demo' }))
    await user.click(screen.getByRole('button', { name: '结束会话' }))
    expect(await screen.findByText('还没有终端会话')).toBeInTheDocument()
  })

  it('列出并非本页打开的会话：容器前缀、非本次登录标记与默认选中', async () => {
    const rows = [
      SUMMARY({ id: 'mine', user: 'root', hostLabel: 'linux-a', lastActivityAt: 10 }),
      SUMMARY({ id: 'foreign', user: 'root', hostLabel: 'linux-b', own: false, lastActivityAt: 30 }),
      SUMMARY({ id: 'container', kind: 'container', containerId: 'ctr-1', user: 'ops', hostLabel: 'node-a', lastActivityAt: 20 }),
    ]
    const { gateway, adapter } = ptyGateway(rows, {
      attach: async (sessionId: string) => {
        const row = rows.find(candidate => candidate.id === sessionId)!
        return {
          id: sessionId, kind: row.kind, user: row.user, hostLabel: row.hostLabel,
          ...(row.containerId ? { containerId: row.containerId } : {}),
          from: 0, end: 0, truncated: false, prefixBytes: 0, cols: 100, rows: 30, attached: 1,
          input: sessionId !== 'foreign', own: sessionId !== 'foreign',
        }
      },
    })
    renderApp('/terminals', { gateway })
    await screen.findByRole('tab', { name: 'root@linux-b（非本次登录）' })
    expect(screen.getByRole('tab', { name: 'root@linux-b（非本次登录）' })).toBeInTheDocument()
    expect(screen.getByRole('tab', { name: '容器 ops@node-a' })).toBeInTheDocument()
    expect(screen.getByRole('tab', { name: 'root@linux-a' })).toBeInTheDocument()
    expect(adapter.claimInput).not.toHaveBeenCalled()
    expect(useTerminalsStore.getState().activeId).toBe('foreign')
    expect(screen.getByTestId('raw-terminal')).toHaveTextContent('host:foreign')
  })

  it('存在非本次登录创建的会话时显示页首提示，批量结束先确认再逐条结束', async () => {
    const user = userEvent.setup()
    const { gateway, adapter } = ptyGateway([
      SUMMARY({ id: 'mine', lastActivityAt: 10 }),
      SUMMARY({ id: 'left', own: false, lastActivityAt: 30 }),
    ])
    adapter.attach.mockImplementation(async (sessionId: string) => ({
      id: sessionId, kind: 'host', user: 'root', hostLabel: 'linux', from: 0, end: 0, truncated: false,
      prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: false, own: sessionId === 'mine',
    }))
    renderApp('/terminals', { gateway })
    expect(await screen.findByText(/有 1 条终端会话不是本次登录创建的，仍在运行并占用名额。/)).toBeInTheDocument()
    expect(screen.getByText(/修改密码或在面板所在机器执行 ely resetpwd 会结束全部终端会话。/)).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '结束这些会话' }))
    expect(screen.getByRole('dialog', { name: '结束这 1 条不是本次登录创建的会话？' })).toBeInTheDocument()
    expect(screen.getByText('它们正在运行的命令会立即中断。')).toBeInTheDocument()
    // 结束之后服务端列表里不再有它（真实服务端如此；静态假列表同步更新）。
    adapter.listSessions.mockResolvedValue([SUMMARY({ id: 'mine', lastActivityAt: 10 })])
    await user.click(screen.getByRole('button', { name: '全部结束' }))
    expect(adapter.endSession).toHaveBeenCalledExactlyOnceWith('left')
    await waitFor(() => expect(useTerminalsStore.getState().sessions.map(session => session.id)).toEqual(['mine']))
    expect(screen.queryByText(/不是本次登录创建的，仍在运行并占用名额/)).not.toBeInTheDocument()
  })

  it('只读会话显示只读提示与「接管输入」，申请后等待、授予后提示消失', async () => {
    const user = userEvent.setup()
    const { gateway, adapter, handlers } = ptyGateway([SUMMARY({ id: 'busy' })], {
      attach: async (sessionId: string) => ({
        id: sessionId, kind: 'host', user: 'root', hostLabel: 'linux', from: 0, end: 0, truncated: false,
        prefixBytes: 0, cols: 100, rows: 30, attached: 2, input: false, own: true,
      }),
    })
    renderApp('/terminals', { gateway })
    expect(await screen.findByText('这条会话正在另一个连接上接受输入，当前为只读。')).toBeInTheDocument()
    expect(screen.getByText('另有 1 个连接正在查看这条会话')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '接管输入' }))
    expect(adapter.claimInput).toHaveBeenCalledExactlyOnceWith('busy')
    expect(screen.getByRole('button', { name: '正在接管输入…' })).toBeDisabled()
    act(() => handlers('busy')!.onFrame('busy', { type: 'control', input: true }))
    expect(screen.queryByText('这条会话正在另一个连接上接受输入，当前为只读。')).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: /接管输入/ })).not.toBeInTheDocument()
  })

  it('非本次登录创建的会话显示专用只读提示，「接管输入」先弹确认再申请', async () => {
    const user = userEvent.setup()
    const { gateway, adapter } = ptyGateway([SUMMARY({ id: 'left', own: false })])
    adapter.attach.mockResolvedValue({
      id: 'left', kind: 'host', user: 'root', hostLabel: 'linux', from: 0, end: 0, truncated: false,
      prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: false, own: false,
    })
    renderApp('/terminals', { gateway })
    expect(await screen.findByText('这条会话不是本次登录创建的，屏幕内容来自上一次登录，当前为只读。')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '接管输入' }))
    expect(adapter.claimInput).not.toHaveBeenCalled()
    const dialog = screen.getByRole('dialog')
    expect(within(dialog).getByText('这条会话不是本次登录创建的。接管输入后，你输入的内容会交给其中正在运行的程序，请不要在其中输入密码。')).toBeInTheDocument()
    await user.click(within(dialog).getByRole('button', { name: '继续使用' }))
    expect(adapter.claimInput).not.toHaveBeenCalled()
    await user.click(screen.getByRole('button', { name: '接管输入' }))
    await user.click(within(screen.getByRole('dialog')).getByRole('button', { name: '接管输入' }))
    expect(adapter.claimInput).toHaveBeenCalledExactlyOnceWith('left')
  })

  it('截断提示提供「重绘」与「不再提示」，重绘发送 0x0C 且只读时不可用', async () => {
    const user = userEvent.setup()
    const { gateway, adapter, handlers } = ptyGateway([SUMMARY({ id: 'vim' })], {
      attach: async (sessionId: string) => ({
        id: sessionId, kind: 'host', user: 'root', hostLabel: 'linux', from: 9000, end: 9004, truncated: true,
        prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: false, own: true,
      }),
    })
    renderApp('/terminals', { gateway })
    await screen.findByTestId('raw-terminal')
    act(() => useTerminalsStore.getState().markRedrawNeeded('vim'))
    expect(await screen.findByText('较早的输出已不在保留范围，全屏画面可能不完整')).toBeInTheDocument()
    expect(await screen.findByRole('button', { name: '重绘' })).toBeDisabled()
    await user.click(screen.getByRole('button', { name: '不再提示' }))
    expect(screen.queryByText('较早的输出已不在保留范围，全屏画面可能不完整')).not.toBeInTheDocument()
    // 重新出现且持有输入权后可用：发送单字节 0x0C。
    act(() => useTerminalsStore.getState().markRedrawNeeded('vim'))
    act(() => handlers('vim')!.onFrame('vim', { type: 'control', input: true }))
    await user.click(screen.getByRole('button', { name: '重绘' }))
    expect(adapter.sendInput).toHaveBeenCalledExactlyOnceWith('vim', Uint8Array.of(0x0c))
  })

  it('列表读取失败显示固定原因与重试，重试成功后恢复', async () => {
    const user = userEvent.setup()
    const { gateway, adapter } = ptyGateway([])
    adapter.listSessions.mockRejectedValueOnce(new Error('本机终端不可用'))
    renderApp('/terminals', { gateway })
    expect(await screen.findByRole('alert')).toHaveTextContent('读取终端会话列表失败')
    adapter.listSessions.mockResolvedValue([])
    await user.click(screen.getByRole('button', { name: '重试' }))
    await screen.findByTestId('raw-terminal')
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
  })

  it('新建超额文案带非本次登录创建的条数', async () => {
    const user = userEvent.setup()
    const { gateway, adapter } = ptyGateway([SUMMARY({ id: 'left', own: false })])
    adapter.attach.mockResolvedValue({
      id: 'left', kind: 'host', user: 'root', hostLabel: 'linux', from: 0, end: 0, truncated: false,
      prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: false, own: false,
    })
    adapter.connect.mockRejectedValue(new Error('并发终端会话已达上限（5）'))
    renderApp('/terminals', { gateway })
    await screen.findByRole('tab', { name: /（非本次登录）/ })
    await user.click(screen.getByRole('button', { name: '新建终端' }))
    expect(await screen.findByRole('alert')).toHaveTextContent(
      '并发终端会话已达上限（5），请先结束不再使用的会话，其中 1 条不是本次登录创建的',
    )
  })

  it('以 1008 断开转已断开并显示原因，重试重新接管同一会话', async () => {
    const user = userEvent.setup()
    const { gateway, adapter, handlers } = ptyGateway([SUMMARY({ id: 'mine' })])
    renderApp('/terminals', { gateway })
    await waitFor(() => expect(useTerminalsStore.getState().sessions[0]).toMatchObject({ status: 'connected' }))
    const id = useTerminalsStore.getState().activeId!
    act(() => handlers(id)!.onClose(id, { code: 1008, reason: '面板会话已失效，连接已关闭' }))
    const alert = screen.getByRole('alert')
    expect(alert).toHaveTextContent('面板会话已失效，连接已关闭')
    expect(screen.getByRole('tab', { name: /已断开/ })).toBeInTheDocument()
    expect(screen.getByTestId('raw-terminal')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '重试' }))
    expect(adapter.attach).toHaveBeenCalledWith(id, 0, expect.anything())
    await waitFor(() => expect(useTerminalsStore.getState().sessions[0]).toMatchObject({ id, status: 'connected' }))
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
    expect(screen.getByTestId('raw-terminal')).toHaveTextContent(`host:${id}`)
  })

  it('进程退出转已结束：显示退出码，关闭不再弹确认', async () => {
    const user = userEvent.setup()
    const { gateway, handlers } = ptyGateway([SUMMARY({ id: 'mine' })])
    renderApp('/terminals', { gateway })
    await screen.findByTestId('raw-terminal')
    const id = useTerminalsStore.getState().activeId!
    act(() => handlers(id)!.onFrame(id, { type: 'exit', exitCode: 7 }))
    expect(await screen.findByRole('status')).toHaveTextContent('会话已退出（退出码 7）')
    expect(screen.getByRole('tab', { name: /已结束/ })).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: `关闭 root@linux` }))
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    expect(await screen.findByText('还没有终端会话')).toBeInTheDocument()
  })

  it('接管中与重连中显示各自的状态行', async () => {
    const { gateway } = ptyGateway([SUMMARY({ id: 'slow' })], { attach: () => new Promise(() => {}) })
    renderApp('/terminals', { gateway })
    expect(await screen.findByText('正在恢复终端画面…')).toBeInTheDocument()
    act(() => useTerminalsStore.getState().handleClose('slow', { code: 1006, reason: '' }))
    expect(await screen.findByText('连接已断开，正在重新接管…')).toBeInTheDocument()
    expect(screen.getByTestId('raw-terminal')).toBeInTheDocument()
  })

  it('结束请求失败时标签保留，面板内显示原因与重试', async () => {
    const user = userEvent.setup()
    const gateway = createMockGateway()
    renderApp('/terminals', { gateway })
    await screen.findByRole('log')
    vi.spyOn(gateway.terminals, 'endSession').mockRejectedValueOnce(new Error('面板正忙'))
    await user.click(screen.getByRole('button', { name: '关闭 ops@elysian-demo' }))
    await user.click(screen.getByRole('button', { name: '结束会话' }))
    expect(useTerminalsStore.getState().sessions).toHaveLength(1)
    const alert = await screen.findByRole('alert')
    expect(alert).toHaveTextContent('结束终端会话失败：面板正忙')
    await user.click(screen.getByRole('button', { name: '重试' }))
    await waitFor(() => expect(useTerminalsStore.getState().sessions).toHaveLength(0))
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
  })

  it('首次连接失败时直接显示在终端面板内', async () => {
    const gateway = createMockGateway()
    vi.spyOn(gateway.terminals, 'connect').mockRejectedValueOnce(new Error('连接超时'))
    renderApp('/terminals', { gateway })
    const alert = await screen.findByRole('alert')
    expect(alert).toHaveTextContent('连接超时')
    expect(screen.getByRole('tabpanel').lastElementChild).toContainElement(alert)
  })

  it('字体按钮和滚轮共用像素字号', async () => {
    const user = userEvent.setup()
    renderApp('/terminals')
    const log = await screen.findByRole('log')
    expect(log).toHaveStyle({ fontSize: '12px' })
    await user.click(screen.getByRole('button', { name: '放大终端字体' }))
    expect(log).toHaveStyle({ fontSize: '14px' })
    fireEvent.wheel(log, { deltaY: -10, ctrlKey: true })
    expect(log).toHaveStyle({ fontSize: '15px' })
  })
})
