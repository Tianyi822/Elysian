import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import type { DependencyProbeReport } from '@elysian/contracts'
import { createMockGateway } from '../../adapters/mock/gateway'
import { addWebsiteProject, resetWebsitesData, setWebsiteProjectRunning } from '../../adapters/mock/websitesData'
import { CTL_CARD_GRID } from '../../components/formControl'
import { useDependencyProbeStore } from '../../stores/dependencyProbeStore'
import { useWebsiteDeploymentsStore } from '../../stores/websiteDeploymentsStore'
import { useWebsitesStore } from '../../stores/websitesStore'
import { renderApp } from '../../test/renderApp'

beforeEach(() => {
  resetWebsitesData()
  useWebsitesStore.getState().clearDisplay()
  useWebsiteDeploymentsStore.getState().clearDisplay()
  useDependencyProbeStore.getState().reset()
})

const READY: DependencyProbeReport = { docker: { state: 'ok', detail: null }, caddy: { state: 'ok', detail: null } }
const CADDY_MISSING: DependencyProbeReport = { docker: READY.docker, caddy: { state: 'missing', detail: '未接通' } }

describe('网站项目列表', () => {
  it('空列表显示无框图标与文案，保留工具栏添加入口，隐藏项目总数', async () => {
    renderApp('/websites')
    const empty = await screen.findByText('还没有网站项目')
    expect(empty.closest('.panel-surface')).toBeNull()
    const icon = empty.parentElement?.querySelector('svg')
    expect(icon).toHaveAttribute('aria-hidden', 'true')
    expect(icon).toHaveAttribute('width', '56')
    expect(screen.getByText(/上传压缩包或从 Git 仓库导入代码/)).toHaveTextContent('查看运行状态和日志')
    expect(screen.getByRole('button', { name: '添加项目' })).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '添加一个项目' })).not.toBeInTheDocument()
    expect(screen.queryByText(/共\s*\d+\s*个项目/)).not.toBeInTheDocument()
  })

  it('已有项目使用共享卡片网格，搜索无匹配与未部署分开提示', async () => {
    const user = userEvent.setup()
    const docs = addWebsiteProject('html', { name: 'docs', port: 8088, access: { mode: 'direct' } })
    setWebsiteProjectRunning(docs.id, true)
    addWebsiteProject('html', { name: 'portal', port: 8089, access: { mode: 'direct' } })
    renderApp('/websites')
    const list = await screen.findByRole('list', { name: '网站项目列表' })
    expect(list).toHaveClass(CTL_CARD_GRID)
    expect(within(list).getByRole('article', { name: 'docs' })).toHaveTextContent('运行中')
    expect(within(list).getByRole('article', { name: 'portal' })).toHaveTextContent('已停止')
    expect(screen.queryByText(/共\s*\d+\s*个项目/)).not.toBeInTheDocument()
    const search = screen.getByRole('searchbox', { name: '搜索项目名称或备注' })
    await user.type(search, 'other')
    expect(screen.getByText('没有匹配的项目').closest('.panel-surface')).toBeNull()
    expect(screen.getByText('试试其他关键词，或切换项目分类。')).toBeInTheDocument()
    expect(screen.queryByText(/上传压缩包或从 Git 仓库导入代码/)).not.toBeInTheDocument()
    await user.clear(search)
    expect(screen.getAllByRole('article')).toHaveLength(2)
  })

  it('从搜索框按 Tab 依次进入分类、刷新和添加项目', async () => {
    const user = userEvent.setup()
    const gateway = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    vi.spyOn(gateway.dependencies, 'probe').mockResolvedValue(READY)
    renderApp('/websites', { gateway })
    await screen.findByRole('button', { name: '添加项目' })
    const controls = within(screen.getByRole('group', { name: '网站项目工具栏' }))
    await user.click(controls.getByRole('searchbox', { name: '搜索项目名称或备注' }))
    for (const name of ['项目分类：全部分类', '刷新', '添加项目']) {
      await user.tab()
      expect(controls.getByRole('button', { name })).toHaveFocus()
    }
  })

  it('无外框工具栏关闭按压回弹，分类菜单支持点击和键盘筛选', async () => {
    const user = userEvent.setup()
    const gateway = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    vi.spyOn(gateway.dependencies, 'probe').mockResolvedValue(READY)
    renderApp('/websites', { gateway })
    await screen.findByRole('button', { name: '添加项目' })
    const toolbar = screen.getByRole('group', { name: '网站项目工具栏' })
    expect(toolbar).not.toHaveClass('panel-surface')
    expect(within(toolbar).queryByRole('button', { name: /部署任务|访问配置/ })).not.toBeInTheDocument()
    expect(within(toolbar).getByRole('button', { name: '添加项目' })).toHaveClass('bg-transparent', 'border-control-line', 'text-fg')
    const controls = within(toolbar)
    const search = controls.getByRole('searchbox', { name: '搜索项目名称或备注' })
    await user.type(search, 'demo')
    for (const button of controls.getAllByRole('button')) {
      expect(button).not.toHaveAttribute('data-press-button')
    }
    await user.click(controls.getByRole('button', { name: '清空搜索' }))
    const trigger = controls.getByRole('button', { name: '项目分类：全部分类' })
    expect(trigger.closest('[data-easyui="gooey-menu"]')).toBeInTheDocument()
    await user.click(trigger)
    await user.click(screen.getByRole('option', { name: '测试环境' }))
    expect(useWebsitesStore.getState().category).toBe('testing')
    expect(trigger).toHaveAccessibleName('项目分类：测试环境')
    expect(trigger).toHaveFocus()
    await user.keyboard('{Enter}{Home}{Enter}')
    expect(useWebsitesStore.getState().category).toBe('all')
    expect(trigger).toHaveAttribute('aria-expanded', 'false')
  })
})

async function openAccess() {
  await userEvent.click(await screen.findByRole('button', { name: '设置' }))
  await userEvent.click(await screen.findByRole('button', { name: '访问设置' }))
}

describe('网站页依赖入口', () => {
  beforeEach(() => { addWebsiteProject('html', { name: 'docs', port: 8088, access: { mode: 'direct' } }) })
  it('Caddy 缺失时可在项目内重新检测', async () => {
    const gateway = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    vi.spyOn(gateway.dependencies, 'probe').mockResolvedValueOnce(CADDY_MISSING).mockResolvedValue(READY)
    renderApp('/websites', { gateway })
    expect(await screen.findByRole('button', { name: '添加项目' })).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '访问配置' })).not.toBeInTheDocument()
    await openAccess()
    expect(screen.getByText(/Caddy 管理通道异常/)).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: '重新检测' }))
    expect(await screen.findByText('Caddy 管理通道已连接')).toBeInTheDocument()
  })

  it('Caddy 就绪时可在项目设置中配置访问方式', async () => {
    const gateway = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    vi.spyOn(gateway.dependencies, 'probe').mockResolvedValue(READY)
    renderApp('/websites', { gateway })
    await openAccess()
    expect(await screen.findByText('Caddy 管理通道已连接')).toBeInTheDocument()
  })

  it.each(['missing', 'error', 'http'] as const)('Caddy %s 后点击刷新重检，恢复访问配置', async (failure) => {
    const gateway = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    const probe = vi.spyOn(gateway.dependencies, 'probe')
    if (failure === 'http') probe.mockRejectedValueOnce(new Error('探测网络失败'))
    else probe.mockResolvedValueOnce({ docker: READY.docker, caddy: { state: failure, detail: '通道异常' } })
    probe.mockResolvedValue(READY)
    const list = vi.spyOn(gateway.websites, 'list')
    renderApp('/websites', { gateway })
    await screen.findByRole('button', { name: '添加项目' })
    await waitFor(() => expect(useDependencyProbeStore.getState().status).toBe(failure === 'http' ? 'error' : 'ready'))
    expect(screen.queryByRole('button', { name: '访问配置' })).not.toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: '刷新' }))
    await openAccess()
    expect(await screen.findByText('Caddy 管理通道已连接')).toBeInTheDocument()
    expect(probe).toHaveBeenCalledTimes(2)
    expect(list).toHaveBeenCalledTimes(2)
    expect(screen.queryByRole('button', { name: '安装 Caddy' })).not.toBeInTheDocument()
  })

  it('网站错误态重试同时恢复业务数据和依赖报告', async () => {
    const gateway = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    const list = vi.spyOn(gateway.websites, 'list').mockRejectedValueOnce(new Error('Docker 未接通'))
    const probe = vi.spyOn(gateway.dependencies, 'probe').mockResolvedValueOnce(CADDY_MISSING).mockResolvedValue(READY)
    renderApp('/websites', { gateway })
    await screen.findByText('网站数据加载失败')
    await waitFor(() => expect(useDependencyProbeStore.getState().status).toBe('ready'))
    await userEvent.click(screen.getByRole('button', { name: '重试' }))
    await openAccess()
    expect(await screen.findByText('Caddy 管理通道已连接')).toBeInTheDocument()
    expect(list).toHaveBeenCalledTimes(2)
    expect(probe).toHaveBeenCalledTimes(2)
  })

  it('网站列表刷新失败不阻止依赖恢复', async () => {
    const gateway = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    const probe = vi.spyOn(gateway.dependencies, 'probe').mockResolvedValueOnce(CADDY_MISSING).mockResolvedValue(READY)
    renderApp('/websites', { gateway })
    await screen.findByRole('button', { name: '添加项目' })
    await waitFor(() => expect(useDependencyProbeStore.getState().status).toBe('ready'))
    vi.spyOn(gateway.websites, 'list').mockRejectedValueOnce(new Error('列表刷新失败'))
    await userEvent.click(screen.getByRole('button', { name: '刷新' }))
    await openAccess()
    expect(await screen.findByText('Caddy 管理通道已连接')).toBeInTheDocument()
    expect(probe).toHaveBeenCalledTimes(2)
  })

  it('依赖刷新失败保留旧报告但阻止域名保存，按钮等待探测结束', async () => {
    const gateway = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    let reject: ((error: Error) => void) | undefined
    vi.spyOn(gateway.dependencies, 'probe').mockResolvedValueOnce(READY).mockImplementationOnce(() => new Promise((_resolve, fail) => { reject = fail }))
    const list = vi.spyOn(gateway.websites, 'list')
    renderApp('/websites', { gateway })
    await screen.findByRole('button', { name: '添加项目' })
    await userEvent.click(screen.getByRole('button', { name: '刷新' }))
    expect(screen.getByRole('button', { name: '刷新' })).toBeDisabled()
    reject?.(new Error('探测网络失败'))
    await waitFor(() => expect(useDependencyProbeStore.getState().status).toBe('error'))
    expect(useDependencyProbeStore.getState().report).toEqual(READY)
    expect(screen.queryByRole('button', { name: '访问配置' })).not.toBeInTheDocument()
    expect(screen.getByRole('button', { name: '刷新' })).toBeEnabled()
    expect(list).toHaveBeenCalledTimes(2)
    await openAccess()
    expect(screen.getByText(/Caddy 管理通道异常/)).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: /访问方式：/ }))
    await userEvent.click(screen.getByRole('menuitemradio', { name: /域名访问/ }))
    expect(screen.getByRole('button', { name: '保存访问配置' })).toBeDisabled()
  })
})

it('项目设置绑定当前卡片，两个页签分别保存，静态站切换路由并选择端口', async () => {
  const user = userEvent.setup()
  const gateway = createMockGateway({ eventStream: 'memory' })
  const project = addWebsiteProject('html', { name: 'docs', port: 8088, access: { mode: 'direct' } })
  addWebsiteProject('html', { name: 'portal', port: 8089, access: { mode: 'direct' } })
  vi.spyOn(gateway.dependencies, 'probe').mockResolvedValue(READY)
  const save = vi.spyOn(gateway.websites, 'update')
  const access = vi.spyOn(gateway.websites, 'setAccess')
  renderApp('/websites', { gateway })
  await user.click(within(await screen.findByRole('article', { name: 'docs' })).getByRole('button', { name: '设置' }))
  const dialog = within(screen.getByRole('dialog', { name: '设置项目 docs' }))
  await user.type(dialog.getByLabelText('备注'), '站点说明')
  await user.click(dialog.getByRole('button', { name: '访问设置' }))
  expect(dialog.queryByText('portal')).not.toBeInTheDocument()
  await user.click(dialog.getByRole('button', { name: /访问方式：/ }))
  await user.click(screen.getByRole('menuitemradio', { name: /域名访问/ }))
  expect(dialog.getByText(/保存后将切换 Caddy 路由/)).toBeInTheDocument()
  const saveAccess = dialog.getByRole('button', { name: '保存访问配置' })
  const domain = dialog.getByLabelText('访问域名 *')
  await user.type(domain, 'docs')
  expect(saveAccess).toBeDisabled()
  await user.type(domain, '.Example.com')
  const pem = (name: string) => Object.assign(new File([name], name), { text: async () => name })
  await user.upload(dialog.getByLabelText('PEM 证书链'), pem('certificate.pem'))
  await user.click(saveAccess)
  expect(await dialog.findByRole('alert')).toHaveTextContent('请同时上传')
  expect(access).not.toHaveBeenCalled()
  await user.upload(dialog.getByLabelText('PEM 私钥'), pem('private.key'))
  await user.click(saveAccess)
  expect(await dialog.findByText(/当前证书有效至/)).toBeInTheDocument()
  expect(access).toHaveBeenCalledExactlyOnceWith(project.id, {
    mode: 'domain', domain: 'docs.example.com', certificatePem: 'certificate.pem', privateKeyPem: 'private.key',
  })
  expect(save).not.toHaveBeenCalled()
  await user.click(dialog.getByRole('button', { name: '基础设置' }))
  expect(dialog.getByLabelText('备注')).toHaveValue('站点说明')
  await user.click(dialog.getByRole('button', { name: '保存修改' }))
  expect(save).toHaveBeenCalledExactlyOnceWith(project.id, { note: '站点说明', expiryAt: null })
  expect(access).toHaveBeenCalledTimes(1)
  await user.click(dialog.getByRole('button', { name: '访问设置' }))
  await user.click(dialog.getByRole('button', { name: /访问方式：/ }))
  await user.click(screen.getByRole('menuitemradio', { name: /端口直连/ }))
  expect(dialog.getByRole('button', { name: '保存访问配置' })).toBeDisabled()
  await user.type(dialog.getByLabelText('直连端口 *'), '8087')
  await user.click(dialog.getByRole('button', { name: '保存访问配置' }))
  expect(access).toHaveBeenLastCalledWith(project.id, { mode: 'direct', port: 8087 })
  expect(save).toHaveBeenCalledTimes(1)
})
