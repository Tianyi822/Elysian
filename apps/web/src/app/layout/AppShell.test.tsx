import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { createMockGateway } from '../../adapters/mock/gateway'
import { useEventStreamStore } from '../../stores/eventStreamStore'
import { useSessionStore } from '../../stores/sessionStore'
import { renderApp } from '../../test/renderApp'
import { importers } from '../../test/lazyRoutesStatic'
import { NAV_ITEMS } from '../navigation'
import { moveNavItem } from '../navigationOrder'
import { writeStoredNavOrder } from '../theme/themePreferences'

beforeEach(() => {
  useEventStreamStore.getState().disconnect()
  useEventStreamStore.setState({ status: 'connecting', recent: [], receivedCount: 0 })
  // 主题切换会写偏好存储：不清的话，前一条用例的选择会让后一条多出一个动作。
  localStorage.clear()
  delete document.documentElement.dataset['theme']
})

describe('模板外壳', () => {
  it('导航预取等待鼠标停留，离开取消，键盘与触摸立即预取', () => {
    renderApp('/')
    const link = screen.getByRole('link', { name: 'Docker' })
    const load = vi.spyOn(importers, 'container')
    vi.useFakeTimers()
    try {
      fireEvent.pointerOver(link, { pointerType: 'mouse' })
      act(() => vi.advanceTimersByTime(119))
      expect(load).not.toHaveBeenCalled()
      fireEvent.pointerOut(link)
      act(() => vi.advanceTimersByTime(130))
      expect(load).not.toHaveBeenCalled()
      fireEvent.pointerOver(link, { pointerType: 'mouse' })
      act(() => vi.advanceTimersByTime(120))
      expect(load).toHaveBeenCalledOnce()
      fireEvent.focus(link)
      fireEvent.pointerDown(link, { pointerType: 'touch' })
      expect(load).toHaveBeenCalledTimes(3)
      vi.stubGlobal('navigator', { ...navigator, connection: { saveData: true } })
      fireEvent.focus(link)
      expect(load).toHaveBeenCalledTimes(3)
    } finally {
      vi.unstubAllGlobals()
      load.mockRestore()
      vi.useRealTimers()
    }
  })

  it('真实用户名同时用于展开侧栏、折叠按钮与窄屏抽屉', async () => {
    const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    const name = 'Operations_User-With-A-Long-Name'
    useSessionStore.setState({ phase: 'unknown', mode: undefined, username: undefined })
    renderApp('/settings?tab=account', { gateway: { ...base, session: { ...base.session,
      canView: async () => true, login: async () => {}, logout: async () => {},
      listSessions: async () => [], changePassword: async () => {}, changeUsername: async () => {}, logoutOtherSessions: async () => {},
      status: async () => ({ mode: 'real', authenticated: true, devAccount: false, username: name }),
    } } })
    const user = userEvent.setup()
    expect(await screen.findByTitle(name)).toHaveTextContent(name)
    await user.click(screen.getByRole('button', { name: '收起侧边栏' }))
    expect(within(screen.getByLabelText('快捷操作')).getByRole('button', { name })).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '打开主导航' }))
    expect(within(screen.getByRole('dialog', { name: '主导航' })).getByTitle(name)).toHaveTextContent(name)
  })
  it('侧边栏包含仪表盘、安全、Docker、数据库、文件管理、平台日志、终端、网站、定时任务、Ely 智能体与设置十一项', () => {
    renderApp('/')
    const nav = screen.getByRole('navigation', { name: '主导航' })
    const links = within(nav).getAllByRole('link')
    expect(links).toHaveLength(NAV_ITEMS.length)
    expect(links.map((link) => link.textContent)).toEqual([
      '仪表盘',
      '安全',
      'Docker',
      '数据库',
      '文件管理',
      '平台日志',
      '终端',
      '网站',
      '定时任务',
      'Ely 智能体',
      '设置',
    ])
    expect(links[0]).toHaveAttribute('aria-current', 'page')
  })

  it('点击 Docker 入口切换到容器页，页签放在内容区', async () => {
    const user = userEvent.setup()
    renderApp('/')

    await user.click(screen.getByRole('link', { name: 'Docker' }))

    expect(await screen.findByRole('group', { name: '视图切换' })).toBeInTheDocument()
    expect(screen.getByRole('heading', { level: 1, name: 'Docker' })).toHaveClass('sr-only')
    expect(screen.getByRole('link', { name: 'Docker' })).toHaveAttribute('aria-current', 'page')
    expect(screen.getByRole('link', { name: 'Docker' }).querySelector('[data-sidebar-active]')).toBeInTheDocument()
    expect(screen.getByRole('link', { name: '仪表盘' }).querySelector('[data-sidebar-active]')).not.toBeInTheDocument()
  })

  it('点击数据库入口进入数据库卡片页，页签放在内容区', async () => {
    const user = userEvent.setup()
    // 数据库域固定走 http adapter（jsdom 下 fetch 不可达），与 DatabasePage 测试同法注入自建 fake，
    // 否则页面停在错误态，「数据库实例」区不会出现；本用例只验证导航落位，列表给空即可。
    const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    renderApp('/', {
      gateway: {
        ...base,
        databases: {
          ...base.databases,
          async list() {
            return []
          },
          async listSqlite() {
            return []
          },
          async create() {
            throw new Error('本用例不创建数据库')
          },
          async removeSqlite() {},
          async removeContainer() {},
          async adopt() {
            throw new Error('本用例不接管数据库')
          },
          async releaseAdoption() {},
          async reveal() {
            throw new Error('本用例不读取凭据')
          },
          async reconcile() {
            throw new Error('本用例不核对容器')
          },
          async reconcileSqlite() {
            throw new Error('本用例不核对文件')
          },
          async forget() {},
          async forgetSqlite() {},
          async downloadSqlite() {},
        },
      },
    })

    await user.click(screen.getByRole('link', { name: '数据库' }))

    expect(await screen.findByRole('group', { name: '数据库类型' })).toBeInTheDocument()
    expect(screen.getByRole('heading', { level: 1, name: '数据库' })).toHaveClass('sr-only')
    expect(screen.getByRole('link', { name: '数据库' })).toHaveAttribute('aria-current', 'page')
    expect(await screen.findByRole('region', { name: '数据库' })).toBeInTheDocument()
  })

  it('外壳不渲染重复标题顶栏，系统负载放在导航底部', async () => {
    renderApp('/')
    const navigation = screen.getByRole('complementary', { name: '桌面主导航' })
    expect(screen.queryByRole('banner')).not.toBeInTheDocument()
    expect(screen.getByText('Elysian')).toBeInTheDocument()
    expect(screen.getByRole('heading', { level: 1, name: '仪表盘' })).toHaveClass('sr-only')
    expect(within(navigation).getByRole('button', { name: '系统负载' })).not.toHaveAttribute('data-press-button')
    expect(within(navigation).getByText('admin')).toBeInTheDocument()
  })

  it('侧边栏底部只保留切换主题，其下显示admin', () => {
    renderApp('/')
    const section = screen.getByLabelText('快捷操作')
    expect(within(section).getByRole('button', { name: /切换到浅色主题/ })).toBeInTheDocument()
    expect(within(section).getByText('admin')).toBeInTheDocument()
    expect(within(section).queryByRole('button', { name: /重置演示数据/ })).not.toBeInTheDocument()
    expect(within(section).queryByRole('button', { name: /重新连接事件源/ })).not.toBeInTheDocument()
    expect(within(section).queryByRole('button', { name: /刷新仪表盘/ })).not.toBeInTheDocument()
    expect(within(section).queryByRole('status')).not.toBeInTheDocument()
  })

  it('主题快捷操作在深浅之间切换，主题变化本身即反馈，不再发通知', async () => {
    const user = userEvent.setup()
    renderApp('/')

    expect(document.documentElement.dataset['theme']).toBe('dark')
    await user.click(screen.getByRole('button', { name: /切换到浅色主题/ }))
    expect(document.documentElement.dataset['theme']).toBe('light')
    expect(screen.getByRole('button', { name: /切换到深色主题/ })).toBeInTheDocument()

    expect(screen.queryByLabelText('通知')).not.toBeInTheDocument()
  })

  it('存过主题偏好后出现「跟随系统主题」动作，点它清掉偏好并回到系统档', async () => {
    const user = userEvent.setup()
    renderApp('/')
    const section = screen.getByLabelText('快捷操作')
    expect(within(section).queryByRole('button', { name: /跟随系统主题/ })).not.toBeInTheDocument()

    await user.click(screen.getByRole('button', { name: /切换到浅色主题/ }))
    expect(localStorage.getItem('elysian.ui-preferences')).toContain('"theme":"light"')

    // 跟随入口是主题项行内的图标按钮，不再是一条独立动作：与主题切换同处一个行容器。
    const followButton = within(section).getByRole('button', { name: '跟随系统主题' })
    const themeButton = within(section).getByRole('button', { name: /切换到(浅色|深色)主题/ })
    expect(followButton).not.toHaveAttribute('data-press-button')
    expect(themeButton).not.toHaveAttribute('data-press-button')
    expect(followButton.parentElement).toBe(themeButton.parentElement)
    expect(within(followButton.parentElement as HTMLElement).getAllByRole('button')).toHaveLength(2)

    // 系统档显式置为深色（jsdom 默认报浅色），否则断言看不出回落方向。
    vi.stubGlobal('matchMedia', (query: string) => ({ matches: false, media: query }))
    await user.click(within(section).getByRole('button', { name: /跟随系统主题/ }))

    expect(localStorage.getItem('elysian.ui-preferences')).toBeNull()
    expect(document.documentElement.dataset['theme']).toBe('dark')
    expect(within(section).queryByRole('button', { name: /跟随系统主题/ })).not.toBeInTheDocument()
    vi.unstubAllGlobals()
  })

  it('折叠侧栏后底部只留两枚图标，点开主题才列出带文字的动作', async () => {
    const user = userEvent.setup()
    renderApp('/')
    const collapse = await screen.findByRole('button', { name: '收起侧边栏' })
    expect(collapse).not.toHaveAttribute('data-press-button')
    await user.click(collapse)

    const section = screen.getByLabelText('快捷操作')
    // 折叠态不再常驻文字按钮：40px 里摆不下，动作收进浮层。
    expect(within(section).queryByRole('button', { name: /切换到浅色主题/ })).not.toBeInTheDocument()
    expect(within(section).queryByRole('button', { name: /跟随系统主题/ })).not.toBeInTheDocument()

    const themeSettings = within(section).getByRole('button', { name: '主题设置' })
    expect(themeSettings).not.toHaveAttribute('data-press-button')
    await user.click(themeSettings)
    const themeAction = await screen.findByRole('button', { name: '切换到浅色主题' })
    expect(themeAction).not.toHaveAttribute('data-press-button')
    await user.click(themeAction)
    expect(document.documentElement.dataset['theme']).toBe('light')
    // 动作完成即收起浮层，不留悬空菜单。
    expect(screen.queryByRole('button', { name: /切换到(浅色|深色)主题/ })).not.toBeInTheDocument()

    // 存过手动偏好，「交回系统」才成为一件可做的事。
    await user.click(within(section).getByRole('button', { name: '主题设置' }))
    expect(await screen.findByRole('button', { name: '跟随系统主题' })).toBeInTheDocument()
  })

  it('演示模式折叠态的头像没有可列动作，因此不弹空浮层', async () => {
    const user = userEvent.setup()
    renderApp('/')
    await user.click(await screen.findByRole('button', { name: '收起侧边栏' }))
    await user.click(within(screen.getByLabelText('快捷操作')).getByRole('button', { name: 'admin' }))
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
  })

  it('窄屏抽屉可以打开导航并关闭', async () => {
    const user = userEvent.setup()
    renderApp('/')

    const trigger = screen.getByRole('button', { name: '打开主导航' })
    expect(trigger).toHaveClass('size-8', 'rounded-full', 'shell-circle-control')
    await user.click(trigger)
    const drawer = screen.getByRole('dialog', { name: '主导航' })
    expect(within(drawer).getAllByRole('link')).toHaveLength(NAV_ITEMS.length)
    expect(within(drawer).getByRole('button', { name: '系统负载' })).not.toHaveAttribute('data-press-button')

    await user.click(screen.getByRole('button', { name: '关闭主导航' }))
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
  })

  it('从页签页面经抽屉进入仪表盘后清除页签并恢复导航入口焦点', async () => {
    const user = userEvent.setup()
    const { router } = renderApp('/docker')
    await user.click(screen.getByRole('button', { name: '打开主导航' }))
    const drawer = screen.getByRole('dialog', { name: '主导航' })
    await user.click(within(drawer).getByRole('link', { name: '仪表盘' }))

    await waitFor(() => expect(router.state.location.pathname).toBe('/'))
    expect(screen.queryByRole('dialog', { name: '主导航' })).not.toBeInTheDocument()
    expect(screen.queryByRole('group', { name: '视图切换' })).not.toBeInTheDocument()
    await waitFor(() => expect(screen.getByRole('button', { name: '打开主导航' })).toHaveFocus())
  })

  it('拖拽手柄默认隐藏，指针离开该项后不再显示', async () => {
    const user = userEvent.setup()
    renderApp('/')
    const nav = screen.getByRole('navigation', { name: '主导航' })
    const handles = within(nav).getAllByRole('button', { name: /拖拽排序：/ })
    expect(handles).toHaveLength(NAV_ITEMS.length - 1)
    expect(within(nav).queryByRole('button', { name: '拖拽排序：仪表盘' })).not.toBeInTheDocument()
    for (const handle of handles) {
      expect(handle.parentElement).toHaveClass('opacity-0')
    }

    const logs = within(nav).getByRole('link', { name: '平台日志' })
    await user.hover(logs)
    expect(within(nav).getByRole('button', { name: '拖拽排序：平台日志' }).parentElement).toHaveClass(
      'opacity-100',
    )
    expect(within(nav).queryByRole('button', { name: '拖拽排序：仪表盘' })).not.toBeInTheDocument()

    await user.unhover(logs)
    expect(within(nav).getByRole('button', { name: '拖拽排序：平台日志' }).parentElement).toHaveClass(
      'opacity-0',
    )
    expect(within(nav).getByRole('button', { name: '拖拽排序：平台日志' }).parentElement).not.toHaveClass(
      'opacity-100',
    )
  })

  it('拖拽时其余项按身位让开，松手后顺序写入本地并在重新进入后保持', () => {
    const { unmount } = renderApp('/')
    const nav = screen.getByRole('navigation', { name: '主导航' })
    const restore = installNavRects()
    const handle = within(nav).getByRole('button', { name: '拖拽排序：安全' })

    try {
      fireEvent.pointerDown(handle, { button: 0, pointerId: 1, clientY: 64 })
      fireEvent.pointerMove(window, { pointerId: 1, clientY: 63 })
      expect(nav.querySelector<HTMLElement>('[data-nav-item="/"]')?.style.transform).toBe('')
      expect(nav.querySelector<HTMLElement>('[data-nav-item="/docker"]')?.style.transform).toBe('')

      fireEvent.pointerMove(window, { pointerId: 1, clientY: 87 })
      expect(nav.querySelector<HTMLElement>('[data-nav-item="/docker"]')?.style.transform).toBe('')

      fireEvent.pointerMove(window, { pointerId: 1, clientY: 120 })

      const shifted = nav.querySelector<HTMLElement>('[data-nav-item="/docker"]')
      const dragged = nav.querySelector<HTMLElement>('[data-nav-item="/security"]')
      expect(shifted?.style.transform).toBe('translateY(-48px)')
      expect(shifted?.className).toContain('transition-transform')
      expect(dragged?.style.transform).toBe('translateY(56px)')
      expect(dragged?.className).not.toContain('transition-transform')
      expect(nav.querySelector<HTMLElement>('[data-nav-item="/"]')?.style.transform).toBe('')

      fireEvent.pointerUp(window, { pointerId: 1, clientY: 120 })
    } finally {
      restore()
    }

    const expected = moveNavItem(
      NAV_ITEMS.map((item) => item.to),
      1,
      2,
    )
    expect(within(nav).getAllByRole('link').map((link) => link.textContent)).toEqual(
      expected?.map((path) => NAV_ITEMS.find((item) => item.to === path)?.label),
    )
    expect(JSON.parse(localStorage.getItem('elysian.ui-preferences') ?? '{}').nav).toEqual(expected)
    if (!expected) return

    unmount()
    renderApp('/')
    expect(
      within(screen.getByRole('navigation', { name: '主导航' }))
        .getAllByRole('link')
        .map((link) => link.textContent),
    ).toEqual(expected.map((path) => NAV_ITEMS.find((item) => item.to === path)?.label))
  })

  it('拖到仪表盘上松手不会把它挤下去', () => {
    renderApp('/')
    const nav = screen.getByRole('navigation', { name: '主导航' })
    const restore = installNavRects()
    try {
      fireEvent.pointerDown(within(nav).getByRole('button', { name: '拖拽排序：安全' }), {
        button: 0,
        pointerId: 1,
        clientY: 64,
      })
      fireEvent.pointerMove(window, { pointerId: 1, clientY: 10 })
      expect(nav.querySelector<HTMLElement>('[data-nav-item="/"]')?.style.transform).toBe('')
      fireEvent.pointerUp(window, { pointerId: 1, clientY: 10 })
    } finally {
      restore()
    }

    const labels = within(nav).getAllByRole('link').map((link) => link.textContent)
    expect(labels[0]).toBe('仪表盘')
    expect(labels[1]).toBe('安全')
  })

  it('方向键可以调整导航顺序，焦点留在同一项上', async () => {
    const user = userEvent.setup()
    renderApp('/')
    const nav = screen.getByRole('navigation', { name: '主导航' })
    const handle = within(nav).getByRole('button', { name: '拖拽排序：安全' })
    handle.focus()
    await user.keyboard('{ArrowUp}')
    expect(within(nav).getAllByRole('link').map((link) => link.textContent)?.[0]).toBe('仪表盘')
    expect(within(nav).getAllByRole('link').map((link) => link.textContent)?.[1]).toBe('安全')

    await user.keyboard('{ArrowDown}')

    expect(document.activeElement).toHaveAccessibleName('拖拽排序：安全')
    expect(within(nav).getAllByRole('link').map((link) => link.textContent)?.[2]).toBe('安全')
  })

  it('已存的导航顺序在侧边栏里生效，收起后不再显示拖拽手柄', async () => {
    const user = userEvent.setup()
    writeStoredNavOrder(
      localStorage,
      ['/websites', '/', '/security', '/docker', '/databases', '/files', '/logs', '/terminals'],
      '2026-09-22T00:00:00.000Z',
    )
    renderApp('/')
    const nav = screen.getByRole('navigation', { name: '主导航' })
    const labels = within(nav).getAllByRole('link')
    expect(labels[0]).toHaveTextContent('仪表盘')
    expect(labels[1]).toHaveTextContent('网站')

    await user.click(screen.getByRole('button', { name: '收起侧边栏' }))
    expect(screen.queryByRole('button', { name: /拖拽排序：/ })).not.toBeInTheDocument()
  })

  it('抽屉里的拖拽与侧边栏共用同一份顺序', async () => {
    const user = userEvent.setup()
    renderApp('/')
    await user.click(screen.getByRole('button', { name: '打开主导航' }))
    const drawer = screen.getByRole('dialog', { name: '主导航' })
    const restore = installNavRects()
    try {
      fireEvent.pointerDown(within(drawer).getByRole('button', { name: '拖拽排序：安全' }), {
        button: 0,
        pointerId: 1,
        clientY: 64,
      })
      fireEvent.pointerMove(window, { pointerId: 1, clientY: 120 })
      fireEvent.pointerUp(window, { pointerId: 1, clientY: 120 })
    } finally {
      restore()
    }

    await user.click(screen.getByRole('button', { name: '关闭主导航' }))
    const labels = within(await screen.findByRole('navigation', { name: '主导航' }))
      .getAllByRole('link')
      .map((link) => link.textContent)
    expect(labels[0]).toBe('仪表盘')
    expect(labels[1]).toBe('Docker')
    expect(labels[2]).toBe('安全')
  })

  it('官方底部折叠按钮持续挂载，收展保留焦点和键盘激活', async () => {
    const user = userEvent.setup()
    renderApp('/')

    const collapse = screen.getByRole('button', { name: '收起侧边栏' })
    expect(collapse).toHaveAttribute('data-sidebar-toggle')
    expect(collapse).toHaveAttribute('aria-expanded', 'true')
    expect(collapse).not.toHaveAttribute('aria-keyshortcuts')
    expect(collapse).not.toHaveTextContent('⌘B')
    await user.click(collapse)
    expect(screen.getByRole('button', { name: '展开侧边栏' })).toBe(collapse)
    expect(collapse).toHaveFocus()

    await user.keyboard('{Enter}')
    expect(screen.getByRole('button', { name: '收起侧边栏' })).toBe(collapse)
    expect(collapse).toHaveFocus()
    await user.keyboard(' ')
    expect(screen.getByRole('button', { name: '展开侧边栏' })).toBe(collapse)
    await user.click(collapse)
    expect(screen.getByRole('button', { name: '收起侧边栏' })).toBe(collapse)
  })

  it('展开时悬停已离开的导航项在折叠后不残留提示', async () => {
    const user = userEvent.setup()
    renderApp('/')
    const docker = screen.getByRole('link', { name: 'Docker' })
    await user.hover(docker)
    await waitFor(() => expect(docker).toHaveAttribute('data-state', 'delayed-open'))
    await user.unhover(docker)
    await user.click(screen.getByRole('button', { name: '收起侧边栏' }))
    expect(screen.queryByRole('tooltip')).not.toBeInTheDocument()
  })

  it('Cmd/Ctrl+B 不拦截按键或改变桌面侧栏收展', async () => {
    const user = userEvent.setup()
    vi.stubGlobal('matchMedia', (query: string) => ({ matches: query === '(min-width: 768px)', media: query,
      addEventListener() {}, removeEventListener() {}, addListener() {}, removeListener() {},
    }))
    try {
      renderApp('/security')
      const desktop = screen.getByRole('complementary', { name: '桌面主导航' })
      expect(fireEvent.keyDown(window, { key: 'b', metaKey: true })).toBe(true)
      expect(desktop).not.toHaveAttribute('data-collapsed')
      await user.click(screen.getByRole('button', { name: '收起侧边栏' }))
      expect(fireEvent.keyDown(window, { key: 'b', ctrlKey: true })).toBe(true)
      expect(desktop).toHaveAttribute('data-collapsed')
    } finally { vi.unstubAllGlobals() }
  })

  it('窄屏通过可见按钮打开抽屉，Escape 关闭并归还焦点', async () => {
    const user = userEvent.setup()
    renderApp('/')
    expect(fireEvent.keyDown(window, { key: 'b', ctrlKey: true })).toBe(true)
    expect(screen.queryByRole('dialog', { name: '主导航' })).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '打开主导航' }))
    expect(screen.getByRole('dialog', { name: '主导航' })).toBeInTheDocument()
    await user.keyboard('{Escape}')
    await waitFor(() => expect(screen.queryByRole('dialog', { name: '主导航' })).not.toBeInTheDocument())
    await waitFor(() => expect(screen.getByRole('button', { name: '打开主导航' })).toHaveFocus())
  })

  it('宽屏调整侧栏宽度，成功提交后跨收展、切页和重新挂载恢复', async () => {
    const user = userEvent.setup()
    const viewport = Object.assign(new EventTarget(), { matches: true, media: '(min-width: 1024px)' })
    vi.stubGlobal('matchMedia', (query: string) => query === viewport.media ? viewport : { matches: false, media: query })
    const key = 'elysian.sidebar-width.v1'
    const handle = () => screen.getByRole('separator', { name: '主导航宽度' })
    const startDrag = () => fireEvent.pointerDown(handle(), { pointerId: 1, button: 0, isPrimary: true, clientX: 246 })
    const move = (clientX: number) => fireEvent.pointerMove(handle(), { pointerId: 1, clientX })
    try {
      const app = renderApp('/')
      expect(handle()).toHaveAttribute('aria-valuenow', '248')
      expect(handle()).toHaveAttribute('aria-controls', screen.getByRole('complementary', { name: '桌面主导航' }).id)

      startDrag()
      move(500)
      expect(handle()).toHaveAttribute('aria-valuenow', '352')
      expect(localStorage.getItem(key)).toBeNull()
      fireEvent.pointerUp(handle(), { pointerId: 1, clientX: 500 })
      expect(localStorage.getItem(key)).toBe('352')

      handle().focus()
      await user.keyboard('{Home}{ArrowRight}{ArrowRight}{ArrowLeft}')
      expect(handle()).toHaveAttribute('aria-valuetext', '256 像素')
      expect(localStorage.getItem(key)).toBe('256')
      await user.keyboard('{End}')
      expect(handle()).toHaveAttribute('aria-valuenow', '352')
      await user.keyboard('{ArrowLeft}')

      for (const cancel of [() => fireEvent.pointerCancel(handle(), { pointerId: 1 }), () => fireEvent.blur(window)]) {
        startDrag()
        move(100)
        expect(handle()).toHaveAttribute('aria-valuenow', '248')
        cancel()
        expect(handle()).toHaveAttribute('aria-valuenow', '344')
        expect(localStorage.getItem(key)).toBe('344')
      }

      const setWide = (matches: boolean) => act(() => {
        viewport.matches = matches
        viewport.dispatchEvent(new Event('change'))
      })
      startDrag()
      move(100)
      setWide(false)
      expect(screen.queryByRole('separator', { name: '主导航宽度' })).not.toBeInTheDocument()
      setWide(true)
      expect(handle()).toHaveAttribute('aria-valuenow', '344')

      await user.click(screen.getByRole('button', { name: '收起侧边栏' }))
      expect(screen.queryByRole('separator', { name: '主导航宽度' })).not.toBeInTheDocument()
      await user.click(screen.getByRole('button', { name: '展开侧边栏' }))
      await user.click(screen.getByRole('link', { name: '设置' }))
      expect(handle()).toHaveAttribute('aria-valuenow', '344')
      app.unmount()
      renderApp('/')
      expect(handle()).toHaveAttribute('aria-valuenow', '344')
    } finally { vi.unstubAllGlobals() }
  })
})

describe('侧边栏登出', () => {
  beforeEach(() => {
    useSessionStore.setState({ phase: 'authed', mode: 'real', devAccount: false })
  })

  it('真实会话模式在admin行渲染登出按钮，顶栏不再有，点击后回到登录页', async () => {
    const user = userEvent.setup()
    const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    // 底座装配会同步落位演示放行；注入的 fake session 是事实源，重置后交 probe。
    useSessionStore.setState({ phase: 'unknown', mode: undefined, devAccount: false })
    const { router } = renderApp('/', {
      gateway: {
        ...base,
        session: {
          canView: async () => true,
          status: async () => ({ mode: 'real', authenticated: true, devAccount: false }),
          login: async () => {},
          logout: async () => {},
          listSessions: async () => [
            { createdAt: '2026-01-01T00:00:00.000Z', lastUsedAt: '2026-01-01T00:00:00.000Z', current: true },
            { createdAt: '2025-12-30T00:00:00.000Z', lastUsedAt: '2025-12-31T00:00:00.000Z', current: false },
          ],
          changeUsername: async () => {},
          changePassword: async () => {
            throw new Error('演示模式不支持修改面板密码')
          },
          logoutOtherSessions: async () => {},
        },
      },
    })

    const logout = await screen.findByRole('button', { name: '退出登录' })
    expect(screen.getByLabelText('快捷操作')).toContainElement(logout)
    expect(logout).not.toHaveAttribute('data-press-button')
    expect(screen.queryByRole('banner')).not.toBeInTheDocument()
    await user.click(logout)

    await waitFor(() => expect(router.state.location.pathname).toBe('/login'))
    expect(await screen.findByRole('heading', { level: 1, name: '登录 Elysian' })).toBeInTheDocument()
  })

  it('演示模式（本地无后端）不渲染登出按钮', async () => {
    renderApp('/')
    await screen.findByRole('navigation', { name: '主导航' })
    expect(screen.getByText('admin')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '退出登录' })).not.toBeInTheDocument()
  })
})

/** jsdom 没有布局，拖拽槽位按 1440px 起的固定行高模拟：每项 40px，8px 行距并进 48px 的步长。 */
function installNavRects() {
  const original = HTMLElement.prototype.getBoundingClientRect
  HTMLElement.prototype.getBoundingClientRect = function () {
    const index = this.getAttribute('data-nav-index')
    if (index === null) return original.call(this)
    const top = Number(index) * 48
    return {
      x: 0,
      y: top,
      top,
      left: 0,
      right: 231,
      bottom: top + 40,
      width: 231,
      height: 40,
      toJSON() {
        return {}
      },
    } as DOMRect
  }
  return () => {
    HTMLElement.prototype.getBoundingClientRect = original
  }
}
