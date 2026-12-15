import { act, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { DATABASE_TAB_ENGINES } from '@elysian/contracts'
import type { ElysianGateway } from '../../contracts/adapters'
import { createMockGateway } from '../../adapters/mock/gateway'
import { useDatabaseStore } from '../../stores/databaseStore'
import { renderApp } from '../../test/renderApp'
import { stubNarrowViewport } from '../../test/viewport'

/**
 * 数据库域在 gateway 里固定走 http adapter，jsdom 下 fetch 不可达；
 * 用例只断言顶栏页签，数据区给一个空列表 fake，避免页面落进错误态的无关噪音。
 */
function switchGateway(): ElysianGateway {
  const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
  return {
    ...base,
    databases: Object.assign(Object.create(base.databases), {
      list: async () => [],
      listSqlite: async () => [],
    }),
  }
}

/** 内容区的平铺分段控件与窄屏下拉。 */
function segmentGroup(): HTMLElement {
  return within(screen.getByRole('main')).getByRole('group', { name: '数据库类型' })
}

/** 平铺形态的容器：宽度够时它参与顶栏布局，摆不下时整体隐藏。 */
function segmentSlot(): HTMLElement {
  return segmentGroup().parentElement as HTMLElement
}

function trigger(): HTMLElement {
  return screen.getByRole('button', { name: /数据库类型/, hidden: true })
}

function gooeyControl(): HTMLElement {
  return trigger().closest('.easyui-gooey-menu') as HTMLElement
}

beforeEach(() => {
  useDatabaseStore.setState({ tab: useDatabaseStore.getInitialState().tab })
})

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('数据库类型切换', () => {
  it('平铺三种容器引擎与 SQLite 页签', async () => {
    renderApp('/databases', { gateway: switchGateway() })
    await screen.findByRole('region', { name: '数据库页头' })

    const items = within(segmentGroup()).getAllByRole('button')
    expect(items.map((item) => item.textContent)).toEqual([
      'MariaDB',
      'MySQL',
      'Redis',
      'SQLite',
    ])
    expect(items[0]).toHaveAttribute('aria-pressed', 'true')
  })

  it('点击平铺项切换当前引擎，选中态随点击移动', async () => {
    const user = userEvent.setup()
    renderApp('/databases', { gateway: switchGateway() })
    await screen.findByRole('region', { name: '数据库页头' })

    await user.click(within(segmentGroup()).getByRole('button', { name: 'Redis' }))

    expect(within(segmentGroup()).getByRole('button', { name: 'Redis' })).toHaveAttribute(
      'aria-pressed',
      'true',
    )
    expect(within(segmentGroup()).getByRole('button', { name: 'MariaDB' })).toHaveAttribute(
      'aria-pressed',
      'false',
    )
    expect(useDatabaseStore.getState().tab).toBe('Redis')
  })

  it('页面未关闭时往返其他页面仍停在上次引擎，重新打开面板回到第一个', async () => {
    const user = userEvent.setup()
    const { router } = renderApp('/databases', { gateway: switchGateway() })
    await screen.findByRole('region', { name: '数据库页头' })

    await user.click(within(segmentGroup()).getByRole('button', { name: 'MySQL' }))

    // 会话内记忆：切到别的页面再回来，store 单例保留上次引擎。
    await act(async () => { await router.navigate('/') })
    await act(async () => { await router.navigate('/databases') })
    await screen.findByRole('region', { name: '数据库页头' })
    expect(within(segmentGroup()).getByRole('button', { name: 'MySQL' })).toHaveAttribute(
      'aria-pressed',
      'true',
    )
    expect(useDatabaseStore.getState().tab).toBe('MySQL')

    // 关闭页面后重新打开等于新的页面会话：内存回到初始值，引擎回到第一个。
    act(() => { useDatabaseStore.setState({ tab: useDatabaseStore.getInitialState().tab }) })
    expect(within(segmentGroup()).getByRole('button', { name: 'MariaDB' })).toHaveAttribute(
      'aria-pressed',
      'true',
    )
  })

  it('带引擎深链时落地指定引擎并从地址摘除', async () => {
    useDatabaseStore.setState({ tab: 'MariaDB' })
    const { router } = renderApp('/databases?engine=SQLite', { gateway: switchGateway() })
    await screen.findByRole('region', { name: '数据库页头' })

    await waitFor(() => expect(useDatabaseStore.getState().tab).toBe('SQLite'))
    await waitFor(() => expect(router.state.location.search).toBe(''))
    expect(within(segmentGroup()).getByRole('button', { name: 'SQLite' })).toHaveAttribute('aria-pressed', 'true')
  })

  it('窄屏下拉由界面自绘：展开可选，选中后收起并更新当前项', async () => {
    const user = userEvent.setup()
    stubNarrowViewport()
    renderApp('/databases', { gateway: switchGateway() })
    await screen.findByRole('region', { name: '数据库页头' })

    await user.click(trigger())

    const options = await screen.findAllByRole('option')
    expect(options).toHaveLength(DATABASE_TAB_ENGINES.length)
    expect(options.map((option) => option.textContent)).toEqual([...DATABASE_TAB_ENGINES])
    expect(screen.getByRole('option', { name: 'MariaDB' })).toHaveAttribute(
      'aria-selected',
      'true',
    )

    await user.click(screen.getByRole('option', { name: 'SQLite' }))

    expect(screen.queryByRole('option')).not.toBeInTheDocument()
    expect(gooeyControl()).toHaveTextContent('SQLite')
    expect(within(segmentGroup()).getByRole('button', { name: 'SQLite' })).toHaveAttribute(
      'aria-pressed',
      'true',
    )
  })

  it('内容区放得下四个页签时保持平铺，只藏胶囊菜单', async () => {
    // jsdom 量不出任何宽度、也没有媒体查询，按「宽屏且放得下」处理：平铺参与布局，下拉只在收起时出场。
    renderApp('/databases', { gateway: switchGateway() })
    await screen.findByRole('region', { name: '数据库页头' })

    expect(segmentSlot()).not.toHaveClass('hidden')
    expect(gooeyControl()).toHaveClass('hidden')
  })

  it('平铺页签与刷新按钮无法同行时，页签收进胶囊菜单', async () => {
    const original = Element.prototype.getBoundingClientRect
    vi.spyOn(Element.prototype, 'getBoundingClientRect').mockImplementation(function (
      this: Element,
    ) {
      const rect = original.call(this)
      if (this.querySelector(':scope > [aria-label="刷新"]')) Object.defineProperty(rect, 'width', { value: 32 })
      if (this.querySelector(':scope > [aria-label="数据库类型"]')) Object.defineProperty(rect, 'width', { value: 280 })
      if (this.querySelector(':scope > div > [aria-label="刷新"]')) Object.defineProperty(rect, 'width', { value: 300 })
      return rect
    })

    try {
      renderApp('/databases', { gateway: switchGateway() })
      await screen.findByRole('region', { name: '数据库页头' })

      expect(segmentSlot()).toHaveClass('hidden')
      expect(gooeyControl()).not.toHaveClass('hidden')
    } finally {
      vi.restoreAllMocks()
    }
  })

  it('视口窄于 768px 时一律收进下拉：顶栏放得下也不平铺', async () => {
    const user = userEvent.setup()
    stubNarrowViewport()

    renderApp('/databases', { gateway: switchGateway() })
    await screen.findByRole('region', { name: '数据库页头' })

    expect(segmentSlot()).toHaveClass('hidden')
    expect(gooeyControl()).not.toHaveClass('hidden')

    await user.click(trigger())
    await user.click(await screen.findByRole('option', { name: 'Redis' }))

    expect(useDatabaseStore.getState().tab).toBe('Redis')
    expect(gooeyControl()).toHaveTextContent('Redis')
  })
})
