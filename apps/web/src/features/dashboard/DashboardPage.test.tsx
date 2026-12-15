import { act, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { DatabaseContainerInstance, FirewallRule } from '@elysian/contracts'
import { createMockGateway } from '../../adapters/mock/gateway'
import { createResourceMetrics } from '../../adapters/mock/resourceMetrics'
import {
  RESOURCE_METRIC_LABELS,
  RESOURCE_METRIC_UNITS,
  type ResourceMetricKey,
} from '../../contracts/resourceMetrics'
import type { ElysianGateway } from '../../contracts/adapters'
import { useDashboardStore } from '../../stores/dashboardStore'
import { useDashboardOverviewStore } from '../../stores/dashboardOverviewStore'
import { useEventStreamStore } from '../../stores/eventStreamStore'
import { useMessageStore } from '../../stores/messageStore'
import { renderApp } from '../../test/renderApp'
import { stubNarrowViewport } from '../../test/viewport'
import * as runtime from '../../utils/isDockerRuntime'
import { formatResourceMetricValue } from './formatMetricDisplay'
import { advanceAuthGeneration } from '../../utils/authGeneration'

const METRIC_KEYS: ResourceMetricKey[] = ['cpu', 'memory', 'networkIo', 'diskIo']

beforeEach(async () => {
  await useMessageStore.getState().clear()
  useDashboardOverviewStore.getState().clearDisplay()
  useDashboardStore.setState({
    status: 'idle',
    refreshing: false,
    range: '5m',
    resources: undefined,
    resourcesRange: undefined,
    errorMessage: undefined,
  })
  useEventStreamStore.getState().disconnect()
  useEventStreamStore.setState({ status: 'connecting', recent: [], receivedCount: 0 })
  vi.restoreAllMocks()
})

afterEach(async () => {
  // 窄屏视口是打桩出来的：用完收回，免得串到下一条用例。
  vi.unstubAllGlobals()
})

async function renderReady() {
  renderApp('/')
  await screen.findByLabelText('服务器状态')
}

describe('仪表盘布局', () => {
  it('在运行概览上方展示系统资源、时间选择器与统计卡', async () => {
    await renderReady()

    const resources = screen.getByRole('region', { name: '系统资源' })
    const overview = screen.getByRole('region', { name: '运行概览' })
    expect(within(resources).getByLabelText('服务器状态')).toBeInTheDocument()
    expect(within(resources).getByRole('group', { name: '时间范围' })).toBeInTheDocument()
    expect(resources.compareDocumentPosition(overview) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()

    expect(screen.queryByLabelText('关键指标')).not.toBeInTheDocument()
    expect(screen.queryByLabelText('按职责模块拆分')).not.toBeInTheDocument()
    expect(screen.queryByLabelText('最近活动')).not.toBeInTheDocument()
    expect(within(overview).getAllByRole('heading', { level: 3 })).toHaveLength(6)
    expect(screen.queryByLabelText('事故总数指标卡')).not.toBeInTheDocument()
  })

  it('非 Docker 时在页头标明演示数据', async () => {
    await renderReady()
    const header = screen.getByLabelText('仪表盘页头')
    expect(within(header).getByRole('status')).toHaveTextContent('演示数据')
    const overview = within(screen.getByRole('region', { name: '运行概览' }))
    expect(await overview.findByRole('link', { name: 'Ely 会话', description: /^0\s*个进行中$/ })).toBeInTheDocument()
    expect(overview.queryByText('当前模式不可用')).not.toBeInTheDocument()
    expect(await overview.findByText('67.2%')).toBeInTheDocument()
    expect(overview.getByText('已用 172.0 GiB / 256.0 GiB')).toBeInTheDocument()
  })

  it('Docker 时不标记为演示数据', async () => {
    vi.spyOn(runtime, 'isDockerRuntime').mockReturnValue(true)
    await renderReady()
    expect(within(screen.getByLabelText('仪表盘页头')).queryByText('演示数据')).not.toBeInTheDocument()
  })

  it('加载失败给出错误态与重试，重试成功后服务器状态出现', async () => {
    const user = userEvent.setup()
    const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    let calls = 0
    const gateway: ElysianGateway = {
      ...base,
      resources: {
        list: async (range) => {
          calls += 1
          if (calls === 1) throw new Error('演示用的读取失败')
          return base.resources.list(range)
        },
      },
    }

    renderApp('/', { gateway })

    const alert = await screen.findByRole('region', { name: '仪表盘加载失败' })
    expect(alert).toHaveTextContent('演示用的读取失败')

    await user.click(within(alert).getByRole('button', { name: '重试' }))
    expect(await screen.findByLabelText('服务器状态')).toBeInTheDocument()
  })
})

describe('仪表盘筛选栏', () => {
  it('切换时间窗只更新原位图表，不卸载顶部、统计卡或 SVG', async () => {
    const user = userEvent.setup()
    const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    const initial = await base.resources.list('5m')
    let release!: () => void
    const pending = new Promise<void>(resolve => { release = resolve })
    const gateway: ElysianGateway = { ...base, resources: { list: async range => {
      if (range === '5m') return initial
      await pending
      return initial.map(point => ({ ...point, cpu: 13 }))
    } } }
    renderApp('/', { gateway })
    await screen.findByLabelText('服务器状态')
    const header = screen.getByLabelText('筛选栏')
    const card = screen.getByRole('article', { name: 'CPU 使用率' })
    const chart = within(card).getByRole('img')
    await user.click(screen.getByRole('button', { name: '近 7 天' }))
    expect(screen.getByLabelText('筛选栏')).toBe(header)
    expect(within(card).getByRole('img')).toBe(chart)
    expect(screen.queryByText('正在加载仪表盘…')).not.toBeInTheDocument()
    release()
    await waitFor(() => expect(within(card).getByText('13%')).toBeInTheDocument())
    expect(screen.getByLabelText('筛选栏')).toBe(header)
    expect(screen.getByRole('article', { name: 'CPU 使用率' })).toBe(card)
    expect(within(card).getByRole('img')).toBe(chart)
  })

  it('时间范围可切换，默认近 5 分钟', async () => {
    const user = userEvent.setup()
    await renderReady()

    const group = screen.getByRole('group', { name: '时间范围' })
    expect(within(group).getByRole('button', { name: '近 5 分钟' })).toHaveAttribute(
      'aria-pressed',
      'true',
    )
    expect(screen.queryByText(/粒度/)).not.toBeInTheDocument()
    expect(within(group).queryByRole('button', { name: '近 10 分钟' })).not.toBeInTheDocument()
    expect(within(group).queryByRole('button', { name: '近 10 小时' })).not.toBeInTheDocument()

    await user.click(within(group).getByRole('button', { name: '近 7 天' }))

    expect(within(group).getByRole('button', { name: '近 7 天' })).toHaveAttribute(
      'aria-pressed',
      'true',
    )
    expect(within(group).getByRole('button', { name: '近 5 分钟' })).toHaveAttribute(
      'aria-pressed',
      'false',
    )
    expect(screen.queryByRole('button', { name: '复位' })).not.toBeInTheDocument()
  })

  it('视口窄于 768px 时改显下拉：分段控件与「时间范围」标签让位', async () => {
    stubNarrowViewport()
    await renderReady()

    const trigger = screen.getByRole('button', { name: '时间范围：近 5 分钟' })
    expect(trigger).not.toHaveClass('hidden')
    expect(trigger.parentElement).not.toHaveClass('@min-[39rem]:hidden')

    const group = screen.getByRole('group', { name: '时间范围' })
    expect(group).toHaveClass('hidden')
    expect(group).not.toHaveClass('@min-[39rem]:flex')
  })

  it('时间胶囊支持方向键与首尾键，并跟随外部状态回填', async () => {
    const user = userEvent.setup()
    await renderReady()
    const group = screen.getByRole('group', { name: '时间范围' })
    const first = within(group).getByRole('button', { name: '近 5 分钟' })
    first.focus()
    await user.keyboard('{ArrowRight}')
    expect(useDashboardStore.getState().range).toBe('30m')
    expect(within(group).getByRole('button', { name: '近 30 分钟' })).toHaveFocus()
    await user.keyboard('{End}')
    expect(useDashboardStore.getState().range).toBe('7d')
    await user.keyboard('{Home}')
    expect(first).toHaveFocus()
    expect(useDashboardStore.getState().range).toBe('5m')
    act(() => useDashboardStore.setState({ range: '1h' }))
    expect(within(group).getByRole('button', { name: '近 1 小时' })).toHaveAttribute('aria-pressed', 'true')
  })

  it('刷新期间保留内容；刷新失败保留内容并进入通知', async () => {
    const user = userEvent.setup()
    const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    let calls = 0
    let release!: () => void
    const barrier = new Promise<void>(resolve => { release = resolve })
    const gateway: ElysianGateway = {
      ...base,
      resources: {
        list: async (range) => {
          calls += 1
          if (calls > 1) {
            await barrier
            throw new Error('演示用的刷新失败')
          }
          return base.resources.list(range)
        },
      },
    }

    renderApp('/', { gateway })
    await screen.findByLabelText('服务器状态')

    await user.click(screen.getByRole('button', { name: '刷新' }))
    expect(screen.getByRole('button', { name: '刷新' })).toBeDisabled()
    expect(screen.getByRole('button', { name: '刷新' })).toHaveAttribute('aria-busy', 'true')
    expect(screen.getByLabelText('服务器状态')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '刷新' }))
    expect(calls).toBe(2)
    release()

    await waitFor(() => expect(useMessageStore.getState().messages).toEqual([expect.objectContaining({ tone: 'danger', message: '演示用的刷新失败' })]))
    expect(screen.getByLabelText('服务器状态')).toBeInTheDocument()
    expect(screen.queryByText('正在刷新…')).not.toBeInTheDocument()
    expect(screen.getByRole('button', { name: '刷新' })).toBeEnabled()
  })
})

describe('仪表盘运行概览', () => {
  const overview = () => within(screen.getByRole('region', { name: '运行概览' }))

  it('SQLite 文件数延迟时保留其他实例读数和全部快捷入口，零值带单位显示', async () => {
    const gateway = createMockGateway({ eventStream: 'memory' })
    let finish!: (count: number) => void
    vi.spyOn(gateway.databases, 'list').mockResolvedValue([])
    vi.spyOn(gateway.databases, 'sqliteFileCount').mockImplementation(() => new Promise(resolve => { finish = resolve }))
    renderApp('/', { gateway })
    await screen.findByRole('region', { name: '运行概览' })
    await waitFor(() => expect(overview().getAllByText('实例')).toHaveLength(3))
    expect(overview().getByText('MySQL').parentElement).toHaveTextContent('0实例')
    expect(overview().getByText('SQLite').parentElement).toHaveTextContent('SQLite 文件 正在读取')
    expect(overview().getAllByRole('link').map(link => link.getAttribute('href'))).toEqual([
      '/agent', '/security?tab=firewall', '/websites',
      '/docker?view=containers', '/docker?view=images',
      '/databases?engine=MySQL', '/databases?engine=MariaDB', '/databases?engine=Redis', '/databases?engine=SQLite',
    ])

    await act(() => finish(0))
    expect(overview().getByText('SQLite').parentElement).toHaveTextContent('0文件')
  })

  it('以真实清单口径汇总端口区间、镜像与数据库，时间范围只重读趋势', async () => {
    const gateway = createMockGateway({ eventStream: 'memory' })
    const rule: FirewallRule = {
      id: 'rule', port: 80, portTo: null, protocol: 'tcp', family: 'ipv4', status: 'normal',
      policy: 'allow', direction: 'inbound', source: '所有IP', note: null, updatedAt: null,
    }
    const db: DatabaseContainerInstance = {
      id: 'mysql', engine: 'MySQL', name: 'mysql', version: '8', status: 'running', image: 'mysql:8',
      containerId: 'mysql', ports: [], networks: [], credentialsVerified: false,
      needsAttention: false, updatedAt: '',
      databases: [{ id: 'logical', kind: 'database', name: 'app', users: ['app'], state: 'active', createdAt: '' }],
    }
    const readPorts = vi.spyOn(gateway.firewall, 'list').mockResolvedValue([
      rule, { ...rule, portTo: 82 }, { ...rule, port: 81, portTo: 83, family: 'ipv6' },
      { ...rule, protocol: 'udp', direction: 'outbound' }, { ...rule, port: 443 },
    ])
    const [image] = await gateway.containers.listImages()
    vi.spyOn(gateway.containers, 'listImages').mockResolvedValue([image!, { ...image!, tag: 'alias' }])
    vi.spyOn(gateway.databases, 'list').mockResolvedValue([db, { ...db, id: 'old', status: 'missing' }])
    vi.spyOn(gateway.databases, 'sqliteFileCount').mockResolvedValue(2)
    vi.spyOn(gateway.platformDisk, 'readRoot').mockResolvedValue({ usedBytes: 107, totalBytes: 400 })
    gateway.agentConversation = { ...gateway.agentConversation, available: true, activeSessionCount: async () => 3 }
    const user = userEvent.setup()
    renderApp('/', { gateway })

    await screen.findByRole('region', { name: '运行概览' })
    expect(await overview().findByText('26.8%')).toBeInTheDocument()
    expect(overview().getByText('个已配置').parentElement).toHaveTextContent('5个已配置')
    expect(overview().getByText('个进行中').parentElement).toHaveTextContent('3个进行中')
    expect(overview().getByText('MySQL').parentElement).toHaveTextContent('1实例')
    expect(overview().getByText('SQLite').parentElement).toHaveTextContent('2文件')
    const imagesLink = overview().getByRole('link', { name: '镜像', description: '1' })
    expect(imagesLink).toHaveAttribute('href', '/docker?view=images')
    expect(overview().getByRole('link', { name: 'Ely 会话', description: /3\s*个进行中/ })).toHaveAttribute('href', '/agent')
    await user.click(screen.getByRole('button', { name: '近 30 分钟' }))
    expect(readPorts).toHaveBeenCalledTimes(1)
  })

  it('失败时只显示占位或上次读数，统一刷新可恢复，镜像和容器链接直达对应页签', async () => {
    const gateway = createMockGateway({ eventStream: 'memory' })
    vi.spyOn(gateway.databases, 'list').mockResolvedValue([])
    vi.spyOn(gateway.databases, 'sqliteFileCount')
      .mockRejectedValueOnce(new Error('SQLite 不可读'))
      .mockResolvedValue(0)
    const disk = vi.spyOn(gateway.platformDisk, 'readRoot')
      .mockResolvedValueOnce({ usedBytes: 0, totalBytes: 400 })
      .mockRejectedValueOnce(new Error('磁盘不可读'))
      .mockResolvedValue({ usedBytes: 400, totalBytes: 400 })
    const user = userEvent.setup()
    const { router } = renderApp('/', { gateway })
    await screen.findByRole('region', { name: '运行概览' })
    expect(await overview().findByText('0%')).toBeInTheDocument()
    await waitFor(() => expect(overview().queryByText('SQLite 文件 正在读取')).not.toBeInTheDocument())
    expect(overview().getByText('SQLite').parentElement).toHaveTextContent('—')

    const refresh = screen.getByRole('button', { name: '刷新' })
    await user.click(refresh)
    await waitFor(() => expect(refresh).toBeEnabled())
    expect(overview().getByText('0%')).toBeInTheDocument()
    expect(overview().getByText('SQLite').parentElement).toHaveTextContent('0文件')
    expect(overview().queryByText(/读取失败|更新失败/)).not.toBeInTheDocument()
    expect(overview().queryByRole('button', { name: /重试/ })).not.toBeInTheDocument()
    await user.click(refresh)
    expect(await overview().findByText('100%')).toBeInTheDocument()
    expect(disk).toHaveBeenCalledTimes(3)

    overview().getByRole('link', { name: '镜像' }).focus()
    await user.keyboard('{Enter}')
    expect(router.state.location.search).toBe('?view=images')
    expect(await screen.findByRole('table', { name: '镜像列表' })).toBeInTheDocument()
    await act(() => router.navigate('/'))
    await screen.findByRole('region', { name: '运行概览' })
    overview().getByRole('link', { name: '容器' }).focus()
    await user.keyboard('{Enter}')
    expect(router.state.location.search).toBe('?view=containers')
    expect(await screen.findByRole('list', { name: '容器列表' })).toBeInTheDocument()
  })

  it('防火墙、网站与数据库引擎入口直达对应页面和引擎页签', async () => {
    const gateway = createMockGateway({ eventStream: 'memory' })
    vi.spyOn(gateway.databases, 'list').mockResolvedValue([])
    vi.spyOn(gateway.databases, 'listSqlite').mockResolvedValue([])
    const user = userEvent.setup()
    const { router } = renderApp('/', { gateway })
    await screen.findByRole('region', { name: '运行概览' })
    expect(overview().getByRole('link', { name: '防火墙端口' })).toHaveAttribute('href', '/security?tab=firewall')
    expect(overview().getByRole('link', { name: '网站' })).toHaveAttribute('href', '/websites')
    for (const engine of ['MySQL', 'MariaDB', 'Redis', 'SQLite']) {
      expect(overview().getByRole('link', { name: engine })).toHaveAttribute('href', `/databases?engine=${engine}`)
    }

    await user.click(overview().getByRole('link', { name: '防火墙端口' }))
    await waitFor(() => expect(router.state.location.pathname).toBe('/security'))
    await waitFor(() => expect(router.state.location.search).toBe(''))
    expect(await screen.findByRole('region', { name: '端口规则表' })).toBeInTheDocument()

    await act(() => router.navigate('/'))
    await screen.findByRole('region', { name: '运行概览' })
    await user.click(overview().getByRole('link', { name: '网站' }))
    await waitFor(() => expect(router.state.location.pathname).toBe('/websites'))
    expect(await screen.findByRole('button', { name: '添加项目' })).toBeInTheDocument()

    await act(() => router.navigate('/'))
    await screen.findByRole('region', { name: '运行概览' })
    await user.click(overview().getByRole('link', { name: 'MySQL' }))
    await waitFor(() => expect(router.state.location.pathname).toBe('/databases'))
    await waitFor(() => expect(router.state.location.search).toBe(''))
    const engineGroup = within(screen.getByRole('main')).getByRole('group', { name: '数据库类型' })
    await waitFor(() => expect(within(engineGroup).getByRole('button', { name: 'MySQL' })).toHaveAttribute('aria-pressed', 'true'))
  })

  it('合并同项在途回读并丢弃旧登录的迟到结果', async () => {
    const gateway = createMockGateway({ eventStream: 'memory' })
    let complete!: (disk: { usedBytes: number; totalBytes: number }) => void
    const readDisk = vi.spyOn(gateway.platformDisk, 'readRoot')
      .mockImplementationOnce(() => new Promise(resolve => { complete = resolve }))
      .mockResolvedValue({ usedBytes: 90, totalBytes: 100 })
    const store = useDashboardOverviewStore.getState()
    const first = store.load(gateway, ['disk'])
    const joined = store.load(gateway, ['disk'])
    await Promise.resolve()
    expect(readDisk).toHaveBeenCalledTimes(1)

    advanceAuthGeneration()
    await store.load(gateway, ['disk'])
    complete({ usedBytes: 1, totalBytes: 100 })
    await Promise.all([first, joined])
    expect(readDisk).toHaveBeenCalledTimes(2)
    expect(useDashboardOverviewStore.getState().metrics.disk?.value?.usedBytes).toBe(90)
  })
})

describe('仪表盘快捷操作', () => {
  it('主题切换动作生效，主题变化本身即反馈，不再发通知', async () => {
    const user = userEvent.setup()
    await renderReady()

    expect(document.documentElement.dataset['theme']).toBe('dark')
    await user.click(screen.getByRole('button', { name: /切换到浅色主题/ }))

    expect(document.documentElement.dataset['theme']).toBe('light')
    expect(screen.queryByLabelText('通知')).not.toBeInTheDocument()
  })
})

describe('仪表盘资源监控', () => {
  const latest = createResourceMetrics()[createResourceMetrics().length - 1]!

  it('四张统计卡取最后一个采样并带单位，不再渲染独立趋势区', async () => {
    await renderReady()

    const section = screen.getByLabelText('服务器状态')
    expect(within(section).queryByRole('heading', { name: '服务器状态' })).not.toBeInTheDocument()

    for (const key of METRIC_KEYS) {
      const card = within(section).getByRole('article', { name: RESOURCE_METRIC_LABELS[key] })
      expect(screen.getByLabelText('当前资源读数')).toContainElement(card)
      const unit = RESOURCE_METRIC_UNITS[key]
      expect(
        within(card).getByText(formatResourceMetricValue(latest[key], unit)),
      ).toBeInTheDocument()
    }
    expect(screen.queryByLabelText('资源趋势')).not.toBeInTheDocument()
    expect(within(section).getAllByRole('article')).toHaveLength(4)

    await waitFor(() => {
      expect(section.querySelectorAll('svg').length).toBeGreaterThanOrEqual(4)
    })
  })

  it('占用率 ≥80% 的当前值标警告色，其余用正文色；IO 吞吐不着色', async () => {
    await renderReady()

    const section = screen.getByLabelText('服务器状态')
    for (const key of ['cpu', 'memory'] as const) {
      const card = within(section).getByRole('article', { name: RESOURCE_METRIC_LABELS[key] })
      const value = within(card).getByText(`${latest[key]}%`)
      if (latest[key] >= 80) {
        expect(value).toHaveClass('text-warning')
      } else {
        expect(value).toHaveClass('text-fg')
      }
    }
    for (const key of ['networkIo', 'diskIo'] as const) {
      const card = within(section).getByRole('article', { name: RESOURCE_METRIC_LABELS[key] })
      const value = within(card).getByText(formatResourceMetricValue(latest[key], 'MB/s'))
      expect(value).toHaveClass('text-fg')
    }
  })

  it('只保留四张资源统计卡', async () => {
    await renderReady()
    const section = screen.getByLabelText('服务器状态')
    expect(within(section).queryByRole('article', { name: '运行负载' })).not.toBeInTheDocument()
    expect(within(section).queryByRole('article', { name: '磁盘占用' })).not.toBeInTheDocument()
    expect(within(screen.getByLabelText('当前资源读数')).getAllByRole('article')).toHaveLength(4)
    for (const key of METRIC_KEYS) expect(within(section).queryByRole('article', { name: `${RESOURCE_METRIC_LABELS[key]}趋势` })).not.toBeInTheDocument()
  })

  it('新增采样后当前读数立即更新，不保留拆分前的旧值', async () => {
    await renderReady()
    const resources = useDashboardStore.getState().resources!
    act(() => {
      useDashboardStore.setState({ resources: [...resources, { ...resources.at(-1)!, ts: resources.at(-1)!.ts + 3000, cpu: 87, memory: 91 }] })
    })
    const summary = screen.getByLabelText('当前资源读数')
    expect(within(summary).getByText('87%')).toHaveClass('text-warning')
    expect(within(summary).getByText('91%')).toHaveClass('text-warning')
  })
})

describe('仪表盘空态', () => {
  it('资源序列为空时给出空态而不是空白图区', async () => {
    const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    const gateway: ElysianGateway = {
      ...base,
      resources: {
        list: async () => [],
      },
    }

    renderApp('/', { gateway })

    expect(await screen.findByText('暂无资源数据')).toBeInTheDocument()
    expect(screen.queryByLabelText('服务器状态')).not.toBeInTheDocument()
    expect(screen.getByLabelText('筛选栏')).toBeInTheDocument()
    expect(screen.getByRole('group', { name: '时间范围' })).toBeInTheDocument()
    expect(screen.getByRole('button', { name: '刷新' })).toBeEnabled()
  })
})
