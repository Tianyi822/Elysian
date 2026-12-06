import * as Tooltip from '@radix-ui/react-tooltip'
import { act, fireEvent, render, screen, within } from '@testing-library/react'
import { createMemoryRouter, RouterProvider } from 'react-router'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { GatewayProvider } from '../../adapters/GatewayProvider'
import { createMockGateway } from '../../adapters/mock/gateway'
import { Button } from '../../components/Button'
import { useEventStreamStore } from '../../stores/eventStreamStore'
import { platformMemorySample } from '../../test/platformMemorySample'
import { ThemeProvider } from '../theme/ThemeProvider'
import { AppShell } from './AppShell'
import { ShellPageFallback, useShellLayout, type ShellLayout } from './ShellLayoutContext'

let currentLayout: ShellLayout
function Probe() {
  currentLayout = useShellLayout()
  return <ShellPageFallback><div role="status">测试页面状态</div><Button type="button">测试页面操作</Button></ShellPageFallback>
}

function renderShell(path = '/', gateway = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })) {
  const router = createMemoryRouter([{
    element: <AppShell />,
    children: [
      { path: '/', element: <Probe /> },
      { path: '/agent', handle: { hideHeader: true, flushMain: true }, element: <Probe /> },
      { path: '/agent/approvals', element: <Probe /> },
    ],
  }], { initialEntries: [path] })
  render(<ThemeProvider><Tooltip.Provider><GatewayProvider gateway={gateway}>
    <RouterProvider router={router} />
  </GatewayProvider></Tooltip.Provider></ThemeProvider>)
  return router
}

afterEach(() => {
  useEventStreamStore.getState().disconnect()
  vi.useRealTimers()
})

describe('业务页与外壳布局接缝', () => {
  it('Agent 页面、主导航和 Portal 中的按钮停用按压回弹，离开后恢复默认反馈', async () => {
    const router = renderShell('/agent')
    expect(screen.getByRole('button', { name: '测试页面操作' })).not.toHaveAttribute('data-press-button')
    expect(screen.getByRole('button', { name: '收起侧边栏' })).not.toHaveAttribute('data-press-button')
    const messages = screen.getByRole('button', { name: '消息' })
    expect(messages).not.toHaveAttribute('data-press-button')
    fireEvent.click(messages)
    const close = within(screen.getByRole('dialog', { name: '消息' })).getByRole('button', { name: '关闭消息' })
    expect(close).not.toHaveAttribute('data-press-button')
    fireEvent.click(close)

    await act(() => router.navigate('/'))
    expect(screen.getByRole('button', { name: '测试页面操作' })).toHaveAttribute('data-press-button')
    expect(messages).toHaveAttribute('data-press-button')
  })

  it('桌面与窄屏抽屉共享进程内存快照，失败后由同一个采样器恢复', async () => {
    vi.useFakeTimers()
    const gateway = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    const read = vi.fn(async () => platformMemorySample()).mockRejectedValueOnce(new Error('offline'))
    renderShell('/', { ...gateway, platformMemory: { read } })
    await act(async () => {})
    const desktop = within(screen.getByRole('complementary', { name: '桌面主导航' })).getByRole('button', { name: '系统负载' })
    expect(desktop).toHaveTextContent('采集失败')

    act(() => currentLayout.openNavigation())
    const drawer = within(screen.getByRole('dialog', { name: '主导航' })).getByRole('button', { name: '系统负载' })
    expect(drawer).toHaveTextContent('采集失败')
    expect(read).toHaveBeenCalledTimes(1)

    await act(async () => { await vi.advanceTimersByTimeAsync(5_000) })
    expect(read).toHaveBeenCalledTimes(2)
    expect(desktop).toHaveTextContent('80.0 MiB')
    expect(drawer).toHaveTextContent('80.0 MiB')
  })

  it('聊天页不折叠主导航，继承进入前收展，聊天内改动离开后还原', async () => {
    const router = renderShell()
    expect(screen.getByRole('complementary', { name: '桌面主导航' })).not.toHaveAttribute('data-collapsed')
    await act(() => router.navigate('/agent'))
    expect(currentLayout.isAgentChat).toBe(true)
    expect(screen.getByRole('complementary', { name: '桌面主导航' })).not.toHaveAttribute('data-collapsed')
    act(() => currentLayout.setSidebarCollapsed(true))
    expect(currentLayout.sidebarCollapsed).toBe(true)
    await act(() => router.navigate('/agent?session=another'))
    expect(currentLayout.sidebarCollapsed).toBe(true)
    await act(() => router.navigate('/agent/approvals'))
    expect(currentLayout.isAgentChat).toBe(false)
    expect(screen.getByRole('complementary', { name: '桌面主导航' })).not.toHaveAttribute('data-collapsed')
    await act(() => router.navigate('/agent'))
    expect(screen.getByRole('complementary', { name: '桌面主导航' })).not.toHaveAttribute('data-collapsed')
  })

  it('聊天里的临时收起不覆盖用户进入前展开的主导航', async () => {
    const router = renderShell()
    expect(currentLayout.sidebarCollapsed).toBe(false)
    await act(() => router.navigate('/agent'))
    act(() => currentLayout.setSidebarCollapsed(true))
    await act(() => router.navigate('/'))
    expect(currentLayout.sidebarCollapsed).toBe(false)
    expect(screen.getByRole('complementary', { name: '桌面主导航' })).not.toHaveAttribute('data-collapsed')
  })

  it('用户进入前已收起的主导航在聊天页保持收起', async () => {
    const router = renderShell()
    act(() => currentLayout.setSidebarCollapsed(true))
    await act(() => router.navigate('/agent'))
    expect(screen.getByRole('complementary', { name: '桌面主导航' })).toHaveAttribute('data-collapsed')
    act(() => currentLayout.setSidebarCollapsed(false))
    await act(() => router.navigate('/'))
    expect(currentLayout.sidebarCollapsed).toBe(true)
    expect(screen.getByRole('complementary', { name: '桌面主导航' })).toHaveAttribute('data-collapsed')
  })

  it('主导航和会话抽屉互斥，旧抽屉关闭事件不会关掉新抽屉', async () => {
    const router = renderShell('/agent')
    act(() => currentLayout.openNavigation())
    expect(screen.getByRole('dialog', { name: '主导航' })).toBeInTheDocument()
    expect(currentLayout.conversationDrawerOpen).toBe(false)
    act(() => currentLayout.openConversationDrawer())
    expect(screen.queryByRole('dialog', { name: '主导航' })).not.toBeInTheDocument()
    expect(currentLayout.navigationOpen).toBe(false)
    expect(currentLayout.conversationDrawerOpen).toBe(true)
    act(() => currentLayout.closeNavigation())
    expect(currentLayout.conversationDrawerOpen).toBe(true)
    fireEvent.keyDown(window, { key: 'b', ctrlKey: true })
    expect(currentLayout.conversationDrawerOpen).toBe(true)
    expect(currentLayout.navigationOpen).toBe(false)
    act(() => currentLayout.openNavigation())
    expect(currentLayout.navigationOpen).toBe(true)
    expect(currentLayout.conversationDrawerOpen).toBe(false)
    act(() => currentLayout.closeConversationDrawer())
    expect(currentLayout.navigationOpen).toBe(true)
    await act(() => router.navigate('/'))
    expect(currentLayout.navigationOpen).toBe(false)
    expect(currentLayout.conversationDrawerOpen).toBe(false)
  })

  it('全屏页状态补齐页面内距与窄屏导航高度，普通页不重复添加', async () => {
    const router = renderShell('/agent')
    expect(screen.getByText('测试页面状态').parentElement).toHaveClass('p-4', 'md:p-6', 'pt-[calc(var(--shell-header-height)+1rem)]', 'md:pt-6')
    expect(screen.getByRole('main')).not.toHaveClass('p-4')
    await act(() => router.navigate('/'))
    expect(screen.getByText('测试页面状态').parentElement).toBe(screen.getByRole('main'))
    expect(screen.getByRole('main')).toHaveClass('p-4', 'md:p-6')
  })
})
