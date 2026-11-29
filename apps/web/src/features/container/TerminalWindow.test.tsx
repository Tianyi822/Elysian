import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { GatewayProvider } from '../../adapters/GatewayProvider'
import { createMockGateway } from '../../adapters/mock/gateway'
import { CONTAINERS } from '../../adapters/mock/containersData'
import { useContainersStore } from '../../stores/containersStore'
import type { ContainerTerminalSession } from '../../stores/containerTerminal'
import type { CommandTerminalProps } from '../../components/terminal/CommandTerminal'
import type { ElysianGateway } from '../../contracts/adapters'
import { TerminalWindow } from './TerminalWindow'

vi.mock('../../components/terminal/CommandTerminal', () => ({ CommandTerminal: (props: CommandTerminalProps) => <div role="log" style={{ fontSize: props.fontSize }} data-interactive={props.interactive} onWheel={event => { if (event.ctrlKey) props.onFontZoom?.(event.deltaY < 0 ? 1 : -1) }} /> }))
vi.mock('../../components/terminal/RawTerminalViewport', () => ({ RawTerminalViewport: ({ sessionKey }: { sessionKey: string }) => <div data-testid="raw-terminal">{sessionKey}</div> }))

const CONNECTED = { containerId: 'ctr-nginx-proxy', sessionId: 'sess-1', prompt: '$ ', own: true, hasInput: true, claiming: false, attached: 1 }
type Mountable = Omit<ContainerTerminalSession, 'containerId' | 'sessionId'>

function mount(terminal: Partial<Mountable> & { sessionId?: string } = {}, gateway: ElysianGateway = createMockGateway()) {
  useContainersStore.setState({ containers: [...CONTAINERS], terminal: { ...CONNECTED, sessionId: 'sess-1', status: 'connected', ...terminal } as ContainerTerminalSession })
  return render(<GatewayProvider gateway={gateway}><TerminalWindow /></GatewayProvider>)
}
beforeEach(() => useContainersStore.setState({ terminal: undefined }))

describe('容器终端弹窗', () => {
  it('第三方 REPL 接收字号缩放并限制边界', () => {
    mount()
    const log = screen.getByRole('log')
    fireEvent.wheel(log, { deltaY: -100, ctrlKey: true })
    expect(log).toHaveStyle({ fontSize: '13px' })
    for (let index = 0; index < 30; index++) fireEvent.wheel(log, { deltaY: -100, ctrlKey: true })
    expect(log).toHaveStyle({ fontSize: '24px' })
  })
  it('连接中、恢复中与断开原因明确展示，断开后第三方 REPL 禁止输入', () => {
    mount({ status: 'connecting' })
    expect(screen.getByRole('status')).toHaveTextContent('正在连接容器终端…')
    mount({ status: 'attaching' })
    expect(screen.getByRole('status')).toHaveTextContent('正在恢复终端画面…')
    mount({ status: 'disconnected', errorMessage: '连接已中断' })
    const alert = screen.getByRole('alert')
    expect(alert).toHaveTextContent('连接已中断')
    expect(screen.getByRole('dialog').lastElementChild).toContainElement(alert)
    expect(screen.getByRole('log')).toHaveAttribute('data-interactive', 'false')
  })
  it('已结束显示原因，画面冻结只可关闭', () => {
    mount({ status: 'ended', errorMessage: '会话已退出（退出码 7）' })
    expect(screen.getByRole('status')).toHaveTextContent('会话已退出（退出码 7）')
    expect(screen.getByRole('log')).toHaveAttribute('data-interactive', 'false')
  })

  it('标题栏提供关闭、另开一条与结束会话：关闭只离开不弹确认，另开一条绕过列表新建', async () => {
    const user = userEvent.setup()
    const disconnectTerminal = vi.fn(async () => {})
    const connectTerminal = vi.fn(async () => ({ id: 'sess-2', kind: 'container' as const, containerId: 'ctr-nginx-proxy', user: 'demo', hostLabel: 'ctr', prompt: '$ ' }))
    const endTerminal = vi.fn(async () => {})
    const listSessions = vi.fn(async () => {
      throw new Error('不应在另开一条时读取列表')
    })
    const gateway = {
      ...createMockGateway(),
      terminals: { listSessions },
      containers: Object.assign(createMockGateway().containers, { disconnectTerminal, connectTerminal, endTerminal }),
    } as unknown as ElysianGateway
    mount({}, gateway)
    const dialog = screen.getByRole('dialog', { name: 'nginx-proxy 终端' })
    for (const name of ['关闭终端', '另开一条', '结束会话']) expect(within(dialog).getByRole('button', { name })).toBeInTheDocument()
    await user.click(within(dialog).getByRole('button', { name: '关闭终端' }))
    expect(disconnectTerminal).toHaveBeenCalledExactlyOnceWith('sess-1')
    expect(endTerminal).not.toHaveBeenCalled()
    expect(useContainersStore.getState().terminal).toBeUndefined()
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()

    // 重开窗口后另开一条：直接新建，不改读会话列表。
    mount({}, gateway)
    await user.click(screen.getByRole('button', { name: '另开一条' }))
    await waitFor(() => expect(useContainersStore.getState().terminal).toMatchObject({ sessionId: 'sess-2', status: 'connected', own: true, hasInput: true }))
    expect(listSessions).not.toHaveBeenCalled()
  })

  it('结束会话先弹与终端页相同的确认，确认后调用 endTerminal 并关闭窗口', async () => {
    const user = userEvent.setup()
    const endTerminal = vi.fn(async () => {})
    const gateway = { ...createMockGateway(), containers: Object.assign(createMockGateway().containers, { endTerminal }) } as unknown as ElysianGateway
    mount({}, gateway)
    await user.click(screen.getByRole('button', { name: '结束会话' }))
    // 与终端页相同的确认文案；Radix 叠层对话框下按说明文本定位确认框。
    const confirmOfEnd = screen.getByText('「nginx-proxy」里正在运行的命令会立即中断，这条会话将从所有设备上移除。').closest<HTMLElement>('[role=dialog]')!
    expect(within(confirmOfEnd).getByText('结束这条终端会话？')).toBeInTheDocument()
    expect(endTerminal).not.toHaveBeenCalled()
    await user.click(within(confirmOfEnd).getByRole('button', { name: '继续使用' }))
    expect(endTerminal).not.toHaveBeenCalled()
    expect(useContainersStore.getState().terminal).toMatchObject({ sessionId: 'sess-1' })
    await user.click(screen.getByRole('button', { name: '结束会话' }))
    const confirmOfEndAgain = screen.getByText('「nginx-proxy」里正在运行的命令会立即中断，这条会话将从所有设备上移除。').closest<HTMLElement>('[role=dialog]')!
    await user.click(within(confirmOfEndAgain).getByRole('button', { name: '结束会话' }))
    expect(endTerminal).toHaveBeenCalledExactlyOnceWith('sess-1')
    await waitFor(() => expect(useContainersStore.getState().terminal).toBeUndefined())
  })

  it('结束请求失败时窗口保留并显示原因与重试', async () => {
    const user = userEvent.setup()
    const endTerminal = vi.fn(async () => { throw new Error('面板正忙') })
    const gateway = { ...createMockGateway(), containers: Object.assign(createMockGateway().containers, { endTerminal }) } as unknown as ElysianGateway
    mount({}, gateway)
    await user.click(screen.getByRole('button', { name: '结束会话' }))
    await user.click(within(screen.getByRole('dialog', { name: '结束这条终端会话？' })).getByRole('button', { name: '结束会话' }))
    const alert = await screen.findByRole('alert')
    expect(alert).toHaveTextContent('结束终端会话失败：面板正忙')
    expect(useContainersStore.getState().terminal).toMatchObject({ sessionId: 'sess-1' })
    await user.click(within(screen.getByRole('dialog')).getByRole('button', { name: '重试' }))
    expect(endTerminal).toHaveBeenCalledTimes(2)
  })

  it('未持有输入权时显示只读提示与「接管输入」：本次登录创建的直接申请，非本次登录创建的先弹确认', async () => {
    const user = userEvent.setup()
    const claimTerminalInput = vi.fn(async () => {})
    const gateway = { ...createMockGateway(), containers: Object.assign(createMockGateway().containers, { claimTerminalInput }) } as unknown as ElysianGateway
    const own = mount({ status: 'connected', own: true, hasInput: false, attached: 2 }, gateway)
    expect(screen.getByText('这条会话正在另一个连接上接受输入，当前为只读。')).toBeInTheDocument()
    expect(screen.getByText('另有 1 个连接正在查看这条会话')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '接管输入' }))
    expect(claimTerminalInput).toHaveBeenCalledExactlyOnceWith('sess-1')
    expect(screen.getByRole('button', { name: '正在接管输入…' })).toBeDisabled()
    act(() => useContainersStore.getState().applyTerminalFrame('sess-1', { type: 'control', input: true }))
    expect(screen.queryByText('这条会话正在另一个连接上接受输入，当前为只读。')).not.toBeInTheDocument()
    own.unmount()
    claimTerminalInput.mockClear()

    mount({ status: 'connected', own: false, hasInput: false, attached: 1 }, gateway)
    expect(screen.getByText('这条会话不是本次登录创建的，屏幕内容来自上一次登录，当前为只读。')).toBeInTheDocument()
    // 非本次登录创建的会话：点击先弹确认，不直接发送 claim。
    await user.click(screen.getByRole('button', { name: '接管输入' }))
    expect(claimTerminalInput).not.toHaveBeenCalled()
    expect(screen.getByText('这条会话不是本次登录创建的。接管输入后，你输入的内容会交给其中正在运行的程序，请不要在其中输入密码。')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '继续使用' }))
    expect(claimTerminalInput).not.toHaveBeenCalled()
    await user.click(screen.getByRole('button', { name: '接管输入' }))
    await user.click(within(screen.getByRole('dialog', { name: '接管输入' })).getByRole('button', { name: '接管输入' }))
    expect(claimTerminalInput).toHaveBeenCalledExactlyOnceWith('sess-1')
  })
})
