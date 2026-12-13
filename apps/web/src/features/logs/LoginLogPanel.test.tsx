import { act, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { LoginLogListQuery } from '@elysian/contracts'
import { createMockGateway } from '../../adapters/mock/gateway'
import { SEED_LOGIN_LOGS } from '../../adapters/mock/logsData'
import type { ElysianGateway } from '../../contracts/adapters'
import { formatLoginTime } from '../../components/format'
import { useLoginLogStore } from '../../stores/loginLogStore'
import { useLogsStore } from '../../stores/logsStore'
import { renderApp } from '../../test/renderApp'

/**
 * 平台登录日志面板：经 renderApp('/logs') 走真实路由与顶栏页签打开，
 * 数据走默认 mock 种子；时间期望值用与组件相同的 formatter 计算，机器时区无关。
 */

beforeEach(() => {
  useLoginLogStore.setState(useLoginLogStore.getInitialState())
  useLogsStore.setState({ tab: 'runtime' })
})

afterEach(() => {
  vi.useRealTimers()
})

async function openLoginTab() {
  const user = userEvent.setup()
  await screen.findByRole('group', { name: '日志页签' })
  await user.click(within(screen.getByRole('main')).getByRole('button', { name: '登录日志' }))
}

/** 限定工具栏筛选组，避免与表格内的状态标签混淆。 */
function statusFilterButton(name: string) {
  return within(screen.getByRole('group', { name: '登录状态筛选' })).getByRole('button', { name })
}

/** 表格数据行。 */
function loginRows(table: HTMLElement): HTMLElement[] {
  return within(table).getAllByRole('row').slice(1)
}

/** 按断言口径从种子推导数量，不硬编码。 */
function seedCount(predicate: (entry: (typeof SEED_LOGIN_LOGS)[number]) => boolean): number {
  return SEED_LOGIN_LOGS.filter(predicate).length
}

describe('平台登录日志面板', () => {
  it('搜索与刷新之间直接获取全部归属地，按 IP 去重，自动开关保持关闭', async () => {
    const gateway = createMockGateway({ eventStream: 'memory' })
    const refresh = vi.spyOn(gateway.logs, 'refreshLoginLocations')
    const list = vi.spyOn(gateway.logs, 'loginLogs')
    renderApp('/logs', { gateway })
    await openLoginTab()
    const button = await screen.findByRole('button', { name: '获取归属地' })
    const search = screen.getByRole('searchbox', { name: '搜索登录日志' })
    expect(search.closest('label')?.nextElementSibling).toContainElement(button)
    expect(button.nextElementSibling).toBe(screen.getByRole('button', { name: '刷新日志' }))
    list.mockClear()
    await userEvent.setup().click(button)
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    expect(refresh).toHaveBeenCalledOnce()
    expect(list).toHaveBeenCalledOnce()
    const ipCount = new Set(SEED_LOGIN_LOGS.map(row => row.ip)).size
    await expect(refresh.mock.results[0]!.value).resolves.toMatchObject({
      totalIPs: ipCount, resolvedIPs: ipCount, updatedRows: SEED_LOGIN_LOGS.length,
    })
    expect(screen.getAllByText('中国 贵州 遵义 电信')).toHaveLength(2)
    expect(screen.getByRole('switch', { name: '在线归属地' })).toHaveAttribute('aria-checked', 'false')
  })

  it('告知公网 IP 的接收方，确认才开启在线归属地，关闭无需再次确认', async () => {
    const user = userEvent.setup()
    const gateway = createMockGateway({ eventStream: 'memory' })
    const save = vi.spyOn(gateway.logs, 'setOnlineLocation')
    renderApp('/logs', { gateway })
    await openLoginTab()
    const toggle = await screen.findByRole('switch', { name: '在线归属地' })
    expect(toggle).toHaveAttribute('aria-checked', 'false')
    await user.click(toggle)
    expect(screen.getByRole('dialog')).toHaveTextContent('历史记录中归属地未知的公网 IP 发送给 IP 数据云')
    await user.click(screen.getByRole('button', { name: '取消' }))
    expect(save).not.toHaveBeenCalled()
    await user.click(toggle)
    await user.click(screen.getByRole('button', { name: '确认开启' }))
    await waitFor(() => expect(toggle).toHaveAttribute('aria-checked', 'true'))
    await user.click(toggle)
    await waitFor(() => expect(toggle).toHaveAttribute('aria-checked', 'false'))
    expect(save.mock.calls).toEqual([[true], [false]])
  })

  it('列出全部登录记录：IP 与归属地分列，状态与时间正确', async () => {
    renderApp('/logs')
    await openLoginTab()

    const table = within(await screen.findByRole('region', { name: '登录日志表' })).getByRole('table')
    expect(within(table).getAllByRole('columnheader').slice(1).map((cell) => cell.textContent)).toEqual([
      'IP 地址',
      '归属地',
      '用户代理',
      '登录状态',
      '时间',
    ])

    const rows = within(table).getAllByRole('row').slice(1)
    expect(rows).toHaveLength(SEED_LOGIN_LOGS.length)

    const first = SEED_LOGIN_LOGS[0]!
    const cells = within(rows[0] as HTMLElement).getAllByRole('cell').slice(1)
    expect(cells[0]).toHaveTextContent(first.ip)
    expect(cells[1]).toHaveTextContent(first.location)
    expect(cells[2]).toHaveTextContent('Chrome/152.0.0.0')
    expect(cells[3]).toHaveTextContent('登录成功')
    expect(cells[4]).toHaveTextContent(formatLoginTime(first.time))

    // 失败登录以文字标签呈现，不只靠颜色；存在至少一条供演示。
    expect(within(table).getAllByText('登录失败').length).toBeGreaterThan(0)
  })

  it('加载失败时给出错误态与重试，重试成功后内容出现', async () => {
    const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    let calls = 0
    const gateway: ElysianGateway = {
      ...base,
      logs: {
        runtimeLog: (query) => base.logs.runtimeLog(query),
        operationLogs: (query) => base.logs.operationLogs(query),
        clearLogs: (category) => base.logs.clearLogs(category),
        refreshLoginLocations: base.logs.refreshLoginLocations.bind(base.logs),
        setOnlineLocation: base.logs.setOnlineLocation.bind(base.logs),
        loginLogs: () => {
          calls += 1
          if (calls === 1) throw new Error('演示用的读取失败')
          return base.logs.loginLogs()
        },
      },
    }
    renderApp('/logs', { gateway })
    await openLoginTab()

    expect(await screen.findByRole('alert')).toHaveTextContent('演示用的读取失败')

    const user = userEvent.setup()
    await user.click(screen.getByRole('button', { name: '重试' }))
    expect(await screen.findByRole('region', { name: '登录日志表' })).toBeInTheDocument()
  })

  it('空数据时给出空状态', async () => {
    const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    const gateway: ElysianGateway = {
      ...base,
      logs: {
        runtimeLog: (query) => base.logs.runtimeLog(query),
        operationLogs: (query) => base.logs.operationLogs(query),
        clearLogs: (category) => base.logs.clearLogs(category),
        refreshLoginLocations: base.logs.refreshLoginLocations.bind(base.logs),
        setOnlineLocation: base.logs.setOnlineLocation.bind(base.logs),
        loginLogs: async () => ({ onlineLocationEnabled: false, entries: [], total: 0, truncated: false, skippedLines: 0, skippedFiles: 0 }),
      },
    }
    renderApp('/logs', { gateway })
    await openLoginTab()

    expect(await screen.findByText('还没有登录日志')).toBeInTheDocument()
  })

  it('状态筛选：只显示所选结果的记录，全部恢复全量', async () => {
    const user = userEvent.setup()
    renderApp('/logs')
    await openLoginTab()
    await screen.findByRole('region', { name: '登录日志表' })

    await user.click(statusFilterButton('登录失败'))
    const failureCount = seedCount((entry) => entry.status === 'failure')
    expect(failureCount).toBeGreaterThan(0)
    await waitFor(() => {
      const table = within(screen.getByRole('region', { name: '登录日志表' })).getByRole('table')
      expect(loginRows(table)).toHaveLength(failureCount)
    })
    const table = within(screen.getByRole('region', { name: '登录日志表' })).getByRole('table')
    expect(within(table).getAllByText('登录失败')).toHaveLength(failureCount)
    expect(within(table).queryByText('登录成功')).not.toBeInTheDocument()
    expect(statusFilterButton('登录失败')).toHaveAttribute('aria-pressed', 'true')

    await user.click(statusFilterButton('全部'))
    await waitFor(() => {
      const restored = within(screen.getByRole('region', { name: '登录日志表' })).getByRole('table')
      expect(loginRows(restored)).toHaveLength(SEED_LOGIN_LOGS.length)
    })
    expect(statusFilterButton('全部')).toHaveAttribute('aria-pressed', 'true')
  })

  it('刷新按当前条件重新读取，等待期间保留结果，不显示行数或清空按钮', async () => {
    const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    let finishRefresh!: () => void
    const refreshing = new Promise<void>(resolve => { finishRefresh = resolve })
    const loginLogs = vi.fn((query?: LoginLogListQuery) => base.logs.loginLogs(query))
    const gateway: ElysianGateway = {
      ...base,
      logs: {
        runtimeLog: (query) => base.logs.runtimeLog(query),
        operationLogs: (query) => base.logs.operationLogs(query),
        clearLogs: (category) => base.logs.clearLogs(category),
        refreshLoginLocations: base.logs.refreshLoginLocations.bind(base.logs),
        setOnlineLocation: base.logs.setOnlineLocation.bind(base.logs),
        loginLogs,
      },
    }
    useLoginLogStore.setState({ statusFilter: 'failure', search: 'Safari' })
    renderApp('/logs', { gateway })
    await openLoginTab()

    const region = within(await screen.findByRole('region', { name: '登录日志表' }))
    const search = region.getByRole('searchbox', { name: '搜索登录日志' })
    const refresh = region.getByRole('button', { name: '刷新日志' })
    const table = region.getByRole('table')
    expect(search.closest('label')?.nextElementSibling).toContainElement(refresh)
    expect(search.closest('.dt-toolbar-search-group')?.nextElementSibling)
      .toContainElement(region.getByRole('group', { name: '登录状态筛选' }))
    expect(region.queryByText(/^\d+ 行$/)).not.toBeInTheDocument()
    expect(region.queryByRole('button', { name: '清空日志' })).not.toBeInTheDocument()
    const rows = loginRows(table)
    expect(rows.length).toBeGreaterThan(0)

    loginLogs.mockClear()
    loginLogs.mockImplementationOnce(async query => {
      await refreshing
      return base.logs.loginLogs(query)
    })
    await userEvent.setup({ delay: null }).click(refresh)
    expect(loginLogs).toHaveBeenCalledExactlyOnceWith({ status: 'failure', q: 'Safari' })
    expect(refresh).toBeDisabled()
    expect(loginRows(table)).toEqual(rows)

    finishRefresh()
    await waitFor(() => expect(refresh).toBeEnabled())
  })

  it('搜索按 IP 与用户代理匹配，可与状态筛选叠加', async () => {
    const user = userEvent.setup()
    renderApp('/logs')
    await openLoginTab()
    await screen.findByRole('region', { name: '登录日志表' })
    const searchBox = screen.getByLabelText('搜索登录日志')

    await user.type(searchBox, '114.135')
    await waitFor(() => {
      const table = within(screen.getByRole('region', { name: '登录日志表' })).getByRole('table')
      expect(loginRows(table)).toHaveLength(seedCount((entry) => entry.ip.includes('114.135')))
    })

    await user.clear(searchBox)
    await user.type(searchBox, 'Safari')
    await waitFor(() => {
      const table = within(screen.getByRole('region', { name: '登录日志表' })).getByRole('table')
      expect(loginRows(table)).toHaveLength(seedCount((entry) => entry.userAgent.includes('Safari')))
    })

    await user.click(statusFilterButton('登录失败'))
    await waitFor(() => {
      const table = within(screen.getByRole('region', { name: '登录日志表' })).getByRole('table')
      expect(loginRows(table)).toHaveLength(
        seedCount((entry) => entry.userAgent.includes('Safari') && entry.status === 'failure'),
      )
    })
  })

  it('宿主机演示态在工具栏外标注「演示数据」，不再包一层面板', async () => {
    renderApp('/logs')
    await openLoginTab()
    const region = await screen.findByRole('region', { name: '登录日志表' })
    const demo = screen.getByText('演示数据')
    expect(demo).toHaveAttribute('role', 'status')
    expect(demo.closest('.panel-surface')).toBeNull()
    expect(region).not.toContainElement(demo)
  })

  it('筛选与搜索无匹配时给出表内空提示', async () => {
    const user = userEvent.setup()
    renderApp('/logs')
    await openLoginTab()
    await screen.findByRole('region', { name: '登录日志表' })

    await user.type(screen.getByLabelText('搜索登录日志'), '绝不存在的关键字')
    await waitFor(() =>
      expect(
        within(screen.getByRole('region', { name: '登录日志表' })).getByText('没有结果'),
      ).toBeInTheDocument(),
    )
    const table = within(screen.getByRole('region', { name: '登录日志表' })).getByRole('table')
    await waitFor(() => expect(loginRows(table)).toHaveLength(0))
    expect(screen.getByRole('searchbox', { name: '搜索登录日志' })).toHaveValue('绝不存在的关键字')
    expect(screen.getByRole('button', { name: '清除搜索' })).toBeInTheDocument()
  })

  it('页面未关闭时往返其他页面仍停在上次页签，重新打开面板回到第一个', async () => {
    const { router } = renderApp('/logs')
    await openLoginTab()
    await screen.findByRole('region', { name: '登录日志表' })

    // 会话内记忆：切到别的页面再回来，store 单例保留上次页签。
    await act(async () => { await router.navigate('/') })
    await act(async () => { await router.navigate('/logs') })
    expect(await screen.findByRole('region', { name: '登录日志表' })).toBeInTheDocument()
    expect(
      within(screen.getByRole('main')).getByRole('button', { name: '登录日志' }),
    ).toHaveAttribute('aria-pressed', 'true')

    // 关闭页面后重新打开等于新的页面会话：内存回到初始值，页签回到第一个。
    act(() => { useLogsStore.setState({ tab: 'runtime' }) })
    expect(
      within(screen.getByRole('main')).getByRole('button', { name: '运行日志' }),
    ).toHaveAttribute('aria-pressed', 'true')
  })

  it('搜索 300 毫秒后请求带 q，离开页面取消未触发的搜索', async () => {
    const calls: LoginLogListQuery[] = []
    const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    const gateway: ElysianGateway = {
      ...base,
      logs: {
        runtimeLog: (query) => base.logs.runtimeLog(query),
        operationLogs: (query) => base.logs.operationLogs(query),
        clearLogs: (category) => base.logs.clearLogs(category),
        refreshLoginLocations: base.logs.refreshLoginLocations.bind(base.logs),
        setOnlineLocation: base.logs.setOnlineLocation.bind(base.logs),
        loginLogs: async (query) => {
          calls.push(query ?? {})
          return base.logs.loginLogs(query)
        },
      },
    }
    const { unmount } = renderApp('/logs', { gateway })
    await openLoginTab()
    await screen.findByRole('region', { name: '登录日志表' })
    const initialCalls = calls.length
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
    act(() => {
      useLoginLogStore.getState().setSearch('114.135')
    })
    await act(async () => { await vi.advanceTimersByTimeAsync(300) })
    expect(calls.slice(initialCalls)).toEqual([{ q: '114.135' }])

    act(() => { useLoginLogStore.getState().setSearch('另一条搜索') })
    unmount()
    await act(async () => { await vi.advanceTimersByTimeAsync(300) })
    expect(calls).toHaveLength(initialCalls + 1)
  })

  it('登录状态筛选让请求带 status', async () => {
    const calls: LoginLogListQuery[] = []
    const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    const gateway: ElysianGateway = {
      ...base,
      logs: {
        runtimeLog: (query) => base.logs.runtimeLog(query),
        operationLogs: (query) => base.logs.operationLogs(query),
        clearLogs: (category) => base.logs.clearLogs(category),
        refreshLoginLocations: base.logs.refreshLoginLocations.bind(base.logs),
        setOnlineLocation: base.logs.setOnlineLocation.bind(base.logs),
        loginLogs: async (query) => {
          calls.push(query ?? {})
          return base.logs.loginLogs(query)
        },
      },
    }
    const user = userEvent.setup()
    renderApp('/logs', { gateway })
    await openLoginTab()
    await screen.findByRole('region', { name: '登录日志表' })
    await user.click(statusFilterButton('登录失败'))
    await waitFor(() => expect(calls.at(-1)?.status).toBe('failure'))
  })
})
