import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { createMockGateway } from '../../adapters/mock/gateway'
import { addWebsiteProject, resetWebsitesData } from '../../adapters/mock/websitesData'
import { useDependencyProbeStore } from '../../stores/dependencyProbeStore'
import { useWebsitesStore } from '../../stores/websitesStore'
import { useWebsiteDeploymentsStore } from '../../stores/websiteDeploymentsStore'
import { useMessageStore } from '../../stores/messageStore'
import { useSessionStore } from '../../stores/sessionStore'
import { renderApp } from '../../test/renderApp'
import { MOCK_WEBSITE_RUNTIME_REPORT } from '../../adapters/mock/websiteRuntimeCatalog'
import type { WebsiteDeploymentTask, WebsiteProjectKind } from '@elysian/contracts'

beforeEach(() => {
  resetWebsitesData()
  useWebsitesStore.getState().clearDisplay()
  useWebsiteDeploymentsStore.getState().clearDisplay()
  useDependencyProbeStore.getState().reset()
})
async function open() {
  const gateway = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
  renderApp('/websites', { gateway })
  await screen.findByRole('button', { name: '添加项目' })
  return gateway
}
async function prepare(kind: WebsiteProjectKind, user: ReturnType<typeof userEvent.setup>) {
  await user.click(screen.getByRole('button', { name: '添加项目' }))
  await user.upload(screen.getByLabelText('项目压缩包'), new File(['demo'], 'docs.zip', { type: 'application/zip' }))
  await user.click(screen.getByRole('button', { name: '获取并识别' }))
  await user.click(await screen.findByRole('button', { name: /项目目录与构建工具：/ }))
  await user.click(screen.getByRole('menuitemradio', { name: new RegExp(`${kind === 'html' ? 'HTML' : kind === 'java' ? 'Java' : kind === 'node' ? 'Node' : kind === 'go' ? 'Go' : 'Python'}项目`) }))
}
describe('三步构建与部署', () => {
  it('步骤条跟随识别结果，拖放和切换来源保留文件，只有确认后才上传', async () => {
    const user = userEvent.setup()
    const gateway = await open()
    const archive = vi.spyOn(gateway.websites.deployment!, 'archive')
    await user.click(screen.getByRole('button', { name: '添加项目' }))
    const steps = await screen.findByRole('list', { name: '部署步骤' })
    expect(steps).toHaveAttribute('data-easyui', 'stepper')
    expect(within(steps).getByRole('listitem', { name: /项目来源.*进行中/ })).toHaveAttribute('aria-current', 'step')
    expect(within(steps).queryByRole('button')).not.toBeInTheDocument()
    const drop = screen.getByRole('button', { name: /拖入项目压缩包/ })
    const file = new File(['project'], 'website.tar.gz')
    fireEvent.drop(drop, { dataTransfer: { files: [file] } })
    expect(screen.getByText(file.name)).toBeInTheDocument()
    expect(screen.getByText('7 B')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: 'Git 仓库' }))
    expect(screen.queryByText(file.name)).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '上传压缩包' }))
    expect(screen.getByText(file.name)).toBeInTheDocument()
    expect(archive).not.toHaveBeenCalled()
    await user.click(screen.getByRole('button', { name: '获取并识别' }))
    expect(archive).toHaveBeenCalledExactlyOnceWith(file, 'source', expect.any(AbortSignal))
    expect(await within(steps).findByRole('listitem', { name: /项目配置.*进行中/ })).toHaveAttribute('aria-current', 'step')
    expect(screen.getAllByText(/演示环境不执行 Git 拉取/)).toHaveLength(1)
    await user.click(screen.getByRole('button', { name: '返回来源' }))
    expect(screen.getByText(file.name)).toBeInTheDocument()
    expect(within(steps).getByRole('listitem', { name: /项目来源.*进行中/ })).toHaveAttribute('aria-current', 'step')
  })

  it('压缩包可移除、重选和替换，开始准备后禁止修改文件和包内容', async () => {
    const user = userEvent.setup()
    const gateway = await open()
    const archive = vi.spyOn(gateway.websites.deployment!, 'archive').mockImplementationOnce(
      (_file, _mode, signal) => new Promise((_resolve, reject) => {
        signal?.addEventListener('abort', () => reject(new Error('取消')), { once: true })
      }),
    )
    await user.click(screen.getByRole('button', { name: '添加项目' }))
    const input = screen.getByLabelText('项目压缩包')
    const drop = screen.getByRole('button', { name: /拖入项目压缩包/ })
    const first = new File(['demo'], 'demo.zip')
    await user.upload(input, first)
    await user.click(screen.getByRole('button', { name: '移除文件' }))
    expect(drop).toHaveFocus()
    expect(screen.queryByText(first.name)).not.toBeInTheDocument()
    await user.upload(input, first)
    expect(screen.getByText(first.name)).toBeInTheDocument()
    const second = new File(['app'], 'bundle.tgz')
    fireEvent.drop(drop, { dataTransfer: { files: [second] } })
    expect(screen.queryByText(first.name)).not.toBeInTheDocument()
    await user.click(screen.getByRole('radio', { name: /已构建产物/ }))
    await user.click(screen.getByRole('button', { name: '获取并识别' }))
    expect(archive).toHaveBeenCalledExactlyOnceWith(second, 'artifact', expect.any(AbortSignal))
    expect(input).toBeDisabled()
    expect(drop).toBeDisabled()
    expect(screen.getByRole('button', { name: '移除文件' })).toBeDisabled()
    expect(screen.getByRole('radio', { name: /源码/ })).toBeDisabled()
    fireEvent.drop(drop, { dataTransfer: { files: [first] } })
    expect(screen.getByText(second.name)).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '取消准备' }))
    await waitFor(() => expect(drop).toBeEnabled())
  })

  it('拖入多个文件、不支持的格式或超大压缩包时阻止上传，重新选择后清除错误', async () => {
    const user = userEvent.setup()
    const gateway = await open()
    const archive = vi.spyOn(gateway.websites.deployment!, 'archive')
    await user.click(screen.getByRole('button', { name: '添加项目' }))
    const area = screen.getByRole('button', { name: /拖入项目压缩包/ })
    const drop = (...files: File[]) => fireEvent.drop(area, { dataTransfer: { files } })
    const valid = new File(['demo'], 'docs.ZIP')
    const oversized = new File([], 'large.tgz')
    Object.defineProperty(oversized, 'size', { value: 512 * 1024 * 1024 + 1 })
    drop(valid, valid)
    expect(screen.getByRole('alert')).toHaveTextContent('一次选择一个')
    drop(new File([], 'docs.zip.txt'))
    expect(screen.getByRole('alert')).toHaveTextContent('ZIP、tar.gz 或 tgz')
    drop(oversized)
    expect(screen.getByRole('alert')).toHaveTextContent('512 MiB')
    expect(area).toHaveAccessibleDescription('压缩包不能超过 512 MiB')
    await user.click(screen.getByRole('button', { name: '获取并识别' }))
    expect(archive).not.toHaveBeenCalled()
    drop(valid)
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
    expect(screen.getByText(valid.name)).toBeInTheDocument()
  })

  it('添加项目只在标题栏保留圆形关闭按钮，点击和 Escape 都能关闭', async () => {
    const user = userEvent.setup()
    await open()
    const add = screen.getByRole('button', { name: '添加项目' })
    await user.click(add)
    const dialog = screen.getByRole('dialog', { name: '添加项目' })
    const close = within(dialog).getByRole('button', { name: '关闭弹窗' })
    expect(close).toHaveClass('size-8', 'rounded-full', 'items-center', 'justify-center')
    const icon = close.querySelector('svg')
    expect(icon).toHaveAttribute('width', '16')
    expect(icon).toHaveAttribute('height', '16')
    expect(within(dialog).queryByRole('button', { name: '关闭' })).not.toBeInTheDocument()
    expect(within(dialog).getByRole('button', { name: '获取并识别' })).toBeEnabled()
    await user.click(close)
    expect(dialog).not.toBeInTheDocument()
    await user.click(add)
    await user.keyboard('{Escape}')
    expect(screen.queryByRole('dialog', { name: '添加项目' })).not.toBeInTheDocument()
  })

  it.each(['node', 'python'] as const)('%s 启动命令为空，采用建议才写入', async (kind) => {
    const user = userEvent.setup(); await open(); await prepare(kind, user)
    expect(screen.getByLabelText('启动命令 *')).toHaveValue('')
    await user.click(screen.getByRole('button', { name: '采用建议' }))
    expect(screen.getByLabelText('启动命令 *')).not.toHaveValue('')
  })
  it.each(['missing', 'error'] as const)('Caddy %s 时阻止静态站发布', async (state) => {
    const user = userEvent.setup(); const gateway = await open()
    act(() => useDependencyProbeStore.setState({ report: { docker: { state: 'ok', detail: null }, caddy: { state, detail: '通道不可用' } }, status: 'ready' }))
    const submit = vi.spyOn(gateway.websites.deployment!, 'submit')
    await prepare('html', user)
    expect(screen.queryByRole('button', { name: /访问方式：/ })).not.toBeInTheDocument()
    expect(screen.getByRole('button', { name: '添加并部署' })).toBeDisabled()
    expect(submit).not.toHaveBeenCalled()
  })
  it('Docker 缺失时可以发布静态目录、配置单页应用且不请求版本目录', async () => {
    const user = userEvent.setup()
    const gateway = await open()
    act(() => useDependencyProbeStore.setState({ report: { docker: { state: 'missing', detail: '不可用' }, caddy: { state: 'ok', detail: null } }, status: 'ready' }))
    const catalog = vi.spyOn(gateway.websites, 'runtimeCatalog')
    const submit = vi.spyOn(gateway.websites.deployment!, 'submit')
    await prepare('html', user)
    const spa = screen.getByRole('switch', { name: '单页应用' })
    expect(spa).toHaveAttribute('aria-checked', 'false')
    await user.click(spa)
    await user.click(screen.getByRole('button', { name: '添加并部署' }))
    await screen.findByText(/演示部署完成/)
    expect(submit).toHaveBeenCalledWith(expect.objectContaining({ access: { mode: 'direct' }, config: expect.objectContaining({ target: 'static', command: '', spaFallback: true }) }))
    expect(catalog).not.toHaveBeenCalled()
  })
  it('旧就绪报告失效后创建项目不开放域名选项', async () => {
    const user = userEvent.setup(); await open()
    act(() => useDependencyProbeStore.setState({ report: { docker: { state: 'ok', detail: null }, caddy: { state: 'ok', detail: null } }, status: 'error' }))
    await prepare('html', user)
    expect(screen.queryByRole('button', { name: /访问方式：/ })).not.toBeInTheDocument()
  })
  it('多个候选必须选择，版本搜索位于下拉中', async () => {
    const user = userEvent.setup(); await open()
    await user.click(screen.getByRole('button', { name: '添加项目' }))
    await user.upload(screen.getByLabelText('项目压缩包'), new File(['demo'], 'bundle.zip', { type: 'application/zip' }))
    await user.click(screen.getByRole('button', { name: '获取并识别' }))
    expect(await screen.findByRole('button', { name: '添加并部署' })).toBeDisabled()
    await user.click(screen.getByRole('button', { name: /项目目录与构建工具：/ }))
    await user.click(screen.getByRole('menuitemradio', { name: /Go项目/ }))
    expect(screen.queryByRole('textbox', { name: /搜索.*版本/ })).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: /构建运行时版本：/ }))
    const search = screen.getByRole('textbox', { name: '搜索构建运行时版本' })
    await user.type(search, '1.16')
    await waitFor(() => expect(screen.queryByRole('menuitemradio', { name: '1.27.1' })).not.toBeInTheDocument())
    expect(screen.getByRole('menuitemradio', { name: '1.16.7' })).toBeInTheDocument()
  })
  it('已构建产物跳过测试与构建，HTML 不依赖运行时目录', async () => {
    const user = userEvent.setup(); const gateway = await open()
    gateway.websites.runtimeCatalog = async () => { throw new Error('版本目录网络不可用') }
    await user.click(screen.getByRole('button', { name: '添加项目' }))
    await user.click(screen.getByLabelText('已构建产物（跳过测试与构建）'))
    await user.upload(screen.getByLabelText('项目压缩包'), new File(['demo'], 'docs.zip', { type: 'application/zip' }))
    await user.click(screen.getByRole('button', { name: '获取并识别' }))
    await user.click(screen.getByRole('button', { name: /项目目录与构建工具：/ }))
    await user.click(screen.getByRole('menuitemradio', { name: /HTML项目/ }))
    await user.click(screen.getByRole('button', { name: '添加并部署' }))
    expect(await screen.findByText('已明确跳过测试')).toBeInTheDocument()
  })
  it('Node 静态目标使用 Caddy，构建版本独立显示', async () => {
    const user = userEvent.setup(); await open(); await prepare('node', user)
    await user.click(screen.getByRole('button', { name: /部署目标：/ }))
    await user.click(screen.getByRole('menuitemradio', { name: '静态网站 · Caddy' }))
    expect(screen.queryByLabelText('启动命令 *')).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '添加并部署' }))
    await screen.findByText(/演示部署完成/)
    await user.click(screen.getByRole('button', { name: '关闭弹窗' }))
    const project = await screen.findByRole('article', { name: 'docs' })
    expect(project).toHaveTextContent('Caddy')
    expect(project).toHaveTextContent('构建版本')
  })
  it('无 Docker 时可将预构建 HTML 更新到已有 Node 静态项目，目标保持固定', async () => {
    const user = userEvent.setup()
    const site = addWebsiteProject('node', { name: 'spa', port: 8011, access: { mode: 'direct' } },
      { target: 'static', candidateId: 'node', command: '', skipTests: false })
    const gateway = await open()
    act(() => useDependencyProbeStore.setState({ report: { docker: { state: 'missing', detail: '不可用' }, caddy: { state: 'ok', detail: null } }, status: 'ready' }))
    const submit = vi.spyOn(gateway.websites.deployment!, 'submit')
    const catalog = vi.spyOn(gateway.websites, 'runtimeCatalog')
    await user.click(await screen.findByRole('button', { name: '详情' }))
    await user.click(screen.getByRole('button', { name: '更新版本' }))
    await user.click(screen.getByLabelText('已构建产物（跳过测试与构建）'))
    await user.upload(screen.getByLabelText('项目压缩包'), new File(['dist'], 'dist.zip'))
    await user.click(screen.getByRole('button', { name: '获取并识别' }))
    await user.click(await screen.findByRole('button', { name: /项目目录与构建工具：/ }))
    await user.click(screen.getByRole('menuitemradio', { name: /HTML项目/ }))
    expect(screen.getByRole('button', { name: /部署目标：/ })).toBeDisabled()
    await user.click(screen.getByRole('button', { name: '更新版本' }))
    await screen.findByText(/演示部署完成/)
    expect(catalog).not.toHaveBeenCalled()
    expect(submit).toHaveBeenCalledWith(expect.objectContaining({ projectId: site.id, config: expect.objectContaining({ target: 'static', candidateId: 'html' }) }))
  })
  it('公开与私有 Git 传递引用及一次性令牌', async () => {
    const user = userEvent.setup(); const gateway = await open(); const git = vi.spyOn(gateway.websites.deployment!, 'git')
    await user.click(screen.getByRole('button', { name: '添加项目' })); await user.click(screen.getByRole('button', { name: 'Git 仓库' }))
    await user.type(screen.getByLabelText('Git 地址（HTTPS）'), 'https://example.org/app.git')
    await user.type(screen.getByLabelText('分支、标签或提交（可选）'), 'v1.2.3')
    await user.type(screen.getByLabelText('私有仓库令牌（可选）'), 'secret-token')
    await user.click(screen.getByRole('button', { name: '获取并识别' }))
    await screen.findByRole('button', { name: /项目目录与构建工具：/ })
    expect(git).toHaveBeenCalledWith(expect.objectContaining({ ref: 'v1.2.3', token: 'secret-token' }), expect.any(AbortSignal))
    await user.click(screen.getByRole('button', { name: '返回来源' }))
    expect(screen.getByLabelText('私有仓库令牌（可选）')).toHaveValue('')
  })
  it('版本目录失败可以重试，表单输入保留', async () => {
    const user = userEvent.setup(); const gateway = await open()
    const catalog = vi.fn().mockRejectedValueOnce(new Error('版本目录加载失败')).mockResolvedValue(MOCK_WEBSITE_RUNTIME_REPORT)
    gateway.websites.runtimeCatalog = catalog
    await prepare('python', user)
    await user.click(screen.getByRole('button', { name: '重试版本目录' }))
    await waitFor(() => expect(screen.getByRole('button', { name: /^运行时版本：3.14.7$/ })).toBeEnabled())
    expect(screen.getByLabelText('项目名称 *')).toHaveValue('docs')
    expect(catalog).toHaveBeenCalledTimes(2)
  })
  it('关闭排队中的部署弹窗不会取消任务，仍保留单独的取消操作', async () => {
    const user = userEvent.setup()
    const gateway = await open()
    const api = gateway.websites.deployment!
    const cancel = vi.spyOn(api, 'cancel')
    // 暂停演示任务的首次回读，让弹窗保持在排队状态。
    vi.spyOn(api, 'task').mockReturnValueOnce(new Promise<WebsiteDeploymentTask>(() => {}))
    await prepare('html', user)
    await user.click(screen.getByRole('button', { name: '添加并部署' }))
    expect(await screen.findByRole('button', { name: '取消任务' })).toBeEnabled()
    expect(screen.getByRole('listitem', { name: /执行进度.*等待构建/ })).toHaveAttribute('aria-current', 'step')
    expect(screen.queryByRole('button', { name: '关闭，后台继续' })).not.toBeInTheDocument()
    expect(screen.getByText(/关闭窗口后任务仍会在后台继续/)).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '关闭弹窗' }))
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    expect(cancel).not.toHaveBeenCalled()
  })

  it('执行失败只标记最后一步，重新配置时回到第二步', async () => {
    const user = userEvent.setup()
    const gateway = await open()
    const api = gateway.websites.deployment!
    await prepare('html', user)
    const submit = api.submit.bind(api)
    vi.spyOn(api, 'submit').mockImplementationOnce(async input => {
      const task = { ...await submit(input), state: 'failed' as const, stage: '构建失败' }
      vi.spyOn(api, 'task').mockResolvedValue(task)
      return task
    })
    await user.click(screen.getByRole('button', { name: '添加并部署' }))
    const steps = within(screen.getByRole('list', { name: '部署步骤' }))
    expect(await steps.findByRole('listitem', { name: '执行进度：失败' })).toHaveAttribute('aria-current', 'step')
    expect(steps.getAllByRole('listitem', { name: /已完成/ })).toHaveLength(2)
    await user.click(screen.getByRole('button', { name: '重新配置' }))
    expect(await steps.findByRole('listitem', { name: /项目配置.*进行中/ })).toHaveAttribute('aria-current', 'step')
    expect(steps.getByRole('listitem', { name: /执行进度.*待执行/ })).toBeInTheDocument()
  })

  it('关闭任务后可从详情的部署记录恢复，键盘焦点在弹窗内', async () => {
    const user = userEvent.setup(); await open(); await prepare('html', user)
    expect(screen.queryByRole('button', { name: '关闭' })).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '添加并部署' })); await screen.findByText(/演示部署完成/)
    expect(within(screen.getByRole('list', { name: '部署步骤' })).getAllByRole('listitem', { name: /已完成/ })).toHaveLength(3)
    expect(screen.queryByRole('button', { name: '关闭' })).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '关闭弹窗' }))
    await user.click(await screen.findByRole('button', { name: '详情' }))
    await user.click(within(screen.getByRole('list', { name: '部署记录' })).getByRole('button', { name: /docs/ }))
    const dialog = await screen.findByRole('dialog')
    await user.tab(); expect(dialog).toContainElement(document.activeElement as HTMLElement)
    expect(await screen.findByRole('log', { name: '部署日志' })).toHaveTextContent('演示环境')
  })

  it.each(['成功', '失败'] as const)('失效后部署提交的迟到%s不写入共享列表或发通知', async (outcome) => {
    const user = userEvent.setup()
    const gateway = await open()
    const api = gateway.websites.deployment!
    let finish!: (task: WebsiteDeploymentTask) => void
    let fail!: (error: Error) => void
    const pending = new Promise<WebsiteDeploymentTask>((resolve, reject) => { finish = resolve; fail = reject })
    const submit = vi.spyOn(api, 'submit').mockReturnValueOnce(pending)
    await prepare('html', user)
    await user.click(screen.getByRole('button', { name: '添加并部署' }))
    expect(submit).toHaveBeenCalledTimes(1)
    const input = submit.mock.calls[0]![0]
    await act(async () => { useSessionStore.getState().expire() })
    expect(screen.queryByRole('dialog', { name: '添加项目' })).not.toBeInTheDocument()
    await act(async () => {
      if (outcome === '失败') fail(new Error('旧部署提交失败'))
      else finish({ id: 'old-deploy', sourceId: input.sourceId, name: input.name, config: input.config,
        state: 'building', stage: '构建中', testResult: 'pending', createdAt: '2026-10-04T07:30:00Z', updatedAt: '2026-10-04T07:30:00Z' })
    })

    expect(useWebsiteDeploymentsStore.getState().tasks).toEqual([])
    expect(useMessageStore.getState().messages).toEqual([])
  })

  it('会话失效后，已提交的回滚回执不重开任务弹窗或写回共享列表', async () => {
    const gateway = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
    const { project } = await gateway.websites.create('html', { name: 'docs', port: 8088, access: { mode: 'direct' } })
    const createdAt = '2026-10-04T07:30:00Z'
    const previousRelease = { id: 'previous', sourceId: 'source', createdAt, directory: '/srv/docs', target: 'static' as const, spaFallback: false }
    vi.spyOn(gateway.websites, 'list').mockResolvedValue({ projects: [{ ...project, previousRelease }], proxy: { state: 'active', detail: null } })
    let finish!: (task: WebsiteDeploymentTask) => void
    const pending = new Promise<WebsiteDeploymentTask>(resolve => { finish = resolve })
    const rollback = vi.spyOn(gateway.websites.deployment!, 'rollback').mockReturnValueOnce(pending)
    renderApp('/websites', { gateway })
    await userEvent.click(await screen.findByRole('button', { name: '详情' }))
    await userEvent.click(await screen.findByRole('button', { name: '回滚上一版本' }))
    expect(rollback).toHaveBeenCalledExactlyOnceWith(project.id)
    await act(async () => { useSessionStore.getState().expire() })
    const messages = useMessageStore.getState().messages
    await act(async () => {
      finish({ id: 'old-rollback', sourceId: previousRelease.sourceId, projectId: project.id, name: project.name,
        state: 'publishing', stage: '回滚中', testResult: 'absent', createdAt, updatedAt: createdAt,
        config: { candidateId: 'static', target: 'static', command: '', skipTests: false } })
    })
    expect(useWebsiteDeploymentsStore.getState().tasks).toEqual([])
    expect(useMessageStore.getState().messages).toEqual(messages)
    expect(screen.queryByRole('log', { name: '部署日志' })).not.toBeInTheDocument()
  })

  it('后台暂停日志，恢复后从已确认偏移补齐终态尾部', async () => {
    const user = userEvent.setup()
    const gateway = await open()
    await prepare('html', user)
    const logs = vi.spyOn(gateway.websites.deployment!, 'logs')
      .mockResolvedValueOnce({ lines: ['已开始部署\n'], next: 1, total: 2 })
      .mockRejectedValueOnce(new Error('暂时无法读取部署日志'))
      .mockResolvedValue({ lines: ['部署日志结束\n'], next: 2, total: 2 })
    const visibility = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden')
    vi.useFakeTimers()
    const advance = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms))
    try {
      fireEvent.click(screen.getByRole('button', { name: '添加并部署' }))
      await advance(0)
      const log = screen.getByRole('log', { name: '部署日志' })
      expect(screen.getByText(/演示部署完成/)).toBeInTheDocument()
      await advance(6000)
      expect(logs).not.toHaveBeenCalled()
      visibility.mockReturnValue('visible')
      document.dispatchEvent(new Event('visibilitychange'))
      await advance(0)
      expect(log).toHaveTextContent('已开始部署')
      const id = logs.mock.calls[0]![0]
      expect(logs).toHaveBeenCalledExactlyOnceWith(id, 0)
      await advance(1999)
      expect(logs).toHaveBeenCalledTimes(1)
      await advance(1)
      expect(screen.getByRole('alert')).toHaveTextContent('暂时无法读取部署日志')
      await advance(2000)
      expect(logs.mock.calls).toEqual([[id, 0], [id, 1], [id, 1]])
      expect(log).toHaveTextContent('部署日志结束')
      await advance(6000)
      expect(logs).toHaveBeenCalledTimes(3)
    } finally {
      visibility.mockRestore()
      vi.useRealTimers()
    }
  })

  it('关闭进度后仍每两秒回读，任务完成后换成一张正式卡片并停止轮询', async () => {
    const user = userEvent.setup()
    const gateway = await open()
    const api = gateway.websites.deployment!
    vi.spyOn(api, 'task').mockReturnValueOnce(new Promise<WebsiteDeploymentTask>(() => {}))
    const submit = vi.spyOn(api, 'submit')
    const list = vi.spyOn(api, 'list')
    let release!: () => void
    const slow = new Promise<void>(resolve => { release = resolve })
    const readProjects = gateway.websites.list.bind(gateway.websites)
    vi.spyOn(gateway.websites, 'list').mockImplementationOnce(async () => {
      await slow
      return readProjects()
    })
    await prepare('html', user)
    const visibility = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden')
    vi.useFakeTimers()
    const advance = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms))
    try {
      fireEvent.click(screen.getByRole('button', { name: '添加并部署' }))
      await advance(0)
      fireEvent.click(screen.getByRole('button', { name: '关闭弹窗' }))
      await advance(0)
      const article = screen.getByRole('article', { name: 'docs' })
      expect(article).toHaveTextContent('等待构建')
      expect(article.querySelector('[data-loading-orb]')).toHaveAttribute('data-paused', 'true')
      await advance(1999)
      expect(list).not.toHaveBeenCalled()
      await advance(1)
      expect(list).toHaveBeenCalledTimes(1)
      expect(screen.getByRole('article', { name: 'docs' })).toHaveTextContent('等待读取项目运行状态')
      expect(screen.queryByRole('button', { name: '重新配置' })).not.toBeInTheDocument()
      release()
      await advance(0)
      expect(screen.getAllByRole('article')).toHaveLength(1)
      expect(screen.getByRole('article', { name: 'docs' })).toHaveTextContent('运行中')
      expect(screen.queryByRole('button', { name: '重新部署' })).not.toBeInTheDocument()
      await advance(6000)
      expect(list).toHaveBeenCalledTimes(1)
      expect(submit).toHaveBeenCalledTimes(1)
    } finally {
      visibility.mockRestore()
      vi.useRealTimers()
    }
  })
})

const pending: WebsiteDeploymentTask = {
  id: 'first', sourceId: 'source', name: 'example-api', port: 8080,
  state: 'building', stage: '安装依赖、测试与构建', testResult: 'pending',
  createdAt: '2026-10-04T07:30:00Z', updatedAt: '2026-10-04T07:30:00Z',
  config: { candidateId: 'html', target: 'static', command: '', skipTests: false },
}

function restore(...tasks: WebsiteDeploymentTask[]) {
  const gateway = createMockGateway({ eventStream: 'memory' })
  const api = gateway.websites.deployment!
  vi.spyOn(api, 'list').mockResolvedValue(tasks)
  vi.spyOn(api, 'task').mockImplementation(async id => tasks.find(row => row.id === id)!)
  const submit = vi.spyOn(api, 'submit')
  renderApp('/websites', { gateway })
  return { gateway, api, submit }
}

describe('从服务端恢复部署', () => {
  it('首次发布已分配 ID 但还未登记时仍显示临时卡片，支持搜索和取消，不虚构分类', async () => {
    const user = userEvent.setup()
    const task = { ...pending, projectId: 'future', state: 'publishing', projectStatus: 'not-created', stage: '检查内部端口' } as const
    const { api, submit } = restore(task)
    const cancel = vi.spyOn(api, 'cancel').mockResolvedValue(undefined)
    const card = await screen.findByRole('article', { name: task.name })
    expect(card).toHaveTextContent('检查内部端口')
    expect(card.querySelector('[data-loading-orb]')).not.toHaveAttribute('data-paused')
    const search = screen.getByRole('searchbox', { name: '搜索项目名称或备注' })
    await user.type(search, 'other')
    expect(screen.getByText('没有匹配的项目')).toBeInTheDocument()
    await user.clear(search)
    await user.type(search, 'API')
    expect(screen.getAllByRole('article')).toHaveLength(1)
    await user.click(screen.getByRole('button', { name: '项目分类：全部分类' }))
    await user.click(screen.getByRole('option', { name: '测试环境' }))
    expect(screen.queryByRole('article')).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '项目分类：测试环境' }))
    await user.click(screen.getByRole('option', { name: '全部分类' }))
    vi.mocked(api.task).mockResolvedValue({ ...task, state: 'cancelled', stage: '已取消' })
    await user.click(screen.getByRole('button', { name: '取消任务' }))
    expect(cancel).toHaveBeenCalledExactlyOnceWith(task.id)
    expect(screen.queryByRole('article')).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '添加项目' }))
    await user.click(screen.getByText('最近部署记录'))
    expect(screen.getByRole('button', { name: /example-api.*已取消/ })).toBeInTheDocument()
    expect(submit).not.toHaveBeenCalled()
  })

  it('恢复未确认时只能查看详情和刷新，保留阶段耗时', async () => {
    const user = userEvent.setup()
    const { api, submit } = restore({ ...pending, state: 'unknown', testResult: 'unknown', error: '旧站尚未确认',
      phases: [{ name: '恢复原版本', result: 'failed', durationMs: 456 }] })
    await user.click(await screen.findByRole('button', { name: '查看待核实事项' }))
    const dialog = within(screen.getByRole('dialog'))
    expect(dialog.getByText('旧站尚未确认')).toBeInTheDocument()
    expect(dialog.getByText(/456 ms/)).toBeInTheDocument()
    expect(dialog.queryByRole('button', { name: /取消任务|重新配置|保存并继续/ })).not.toBeInTheDocument()
    await user.click(dialog.getByRole('button', { name: '刷新核实结果' }))
    expect(vi.mocked(api.list).mock.calls.length).toBeGreaterThan(1)
    expect(submit).not.toHaveBeenCalled()
  })

  it('HTTP 检查按需打开并阻止将 500 设为成功', async () => {
    const user = userEvent.setup()
    const gateway = await open()
    const submit = vi.spyOn(gateway.websites.deployment!, 'submit')
    await prepare('html', user)
    expect(screen.getByText(/始终核对 Caddy/)).toBeInTheDocument()
    await user.click(screen.getByRole('switch', { name: '追加 HTTP 检查' }))
    const status = screen.getByLabelText(/期望状态码/)
    expect(status).toHaveValue('200')
    fireEvent.change(status, { target: { value: '500' } })
    await user.click(screen.getByRole('button', { name: '添加并部署' }))
    expect(submit).not.toHaveBeenCalled()
    expect(screen.getByRole('alert')).toHaveTextContent('期望状态码')
    fireEvent.change(status, { target: { value: '204' } })
    fireEvent.change(screen.getByLabelText('检查路径'), { target: { value: '/health' } })
    await user.click(screen.getByRole('button', { name: '添加并部署' }))
    expect(submit.mock.calls[0]?.[0].config.healthCheck).toEqual({ mode: 'http', expectedStatus: 204, path: '/health', timeoutSeconds: 30 })
  })

  it('等待补充配置时只恢复产物选择，继续原任务不再创建部署', async () => {
    const user = userEvent.setup()
    const task = { ...pending, state: 'awaiting-config', artifacts: ['dist', 'out'], stage: '请选择唯一部署产物' } as const
    const { api, submit } = restore(task)
    const resumed = { ...task, state: 'publishing', stage: '检查端口' } as const
    const resume = vi.spyOn(api, 'resume').mockImplementation(async () => {
      vi.mocked(api.task).mockResolvedValue(resumed)
      return resumed
    })
    await user.click(await screen.findByRole('button', { name: '补充配置' }))
    expect(screen.queryByLabelText('项目名称 *')).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: /部署产物：/ }))
    await user.click(screen.getByRole('menuitemradio', { name: 'dist' }))
    await user.click(screen.getByRole('button', { name: '保存并继续' }))
    expect(resume).toHaveBeenCalledExactlyOnceWith(task.id, { ...pending.config, artifact: 'dist' })
    expect(submit).not.toHaveBeenCalled()
    expect(within(screen.getByRole('dialog')).getByText(/检查端口/)).toBeInTheDocument()
  })

  it.each(['failed', 'interrupted'] as const)('首次部署 %s 保留原因，来源过期提示重新提供，收起后仍能查看日志', async state => {
    const user = userEvent.setup()
    const { api, submit } = restore({ ...pending, state, error: '产物不可用' },
      { ...pending, name: 'old', id: 'deleted', projectStatus: 'deleted', projectId: 'gone', state: 'succeeded' })
    vi.spyOn(api, 'source').mockRejectedValue(new Error('来源不存在或已过期'))
    expect(await screen.findByRole('article')).toHaveTextContent('产物不可用')
    await user.click(screen.getByRole('button', { name: '重新配置' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('请重新提供源码')
    await user.click(screen.getByRole('button', { name: '关闭弹窗' }))
    await user.click(screen.getByRole('button', { name: '收起至历史' }))
    expect(screen.queryByRole('article')).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '添加项目' }))
    const recent = screen.getByText('最近部署记录')
    expect(recent.closest('details')).not.toHaveAttribute('open')
    await user.click(recent)
    expect(screen.getByRole('button', { name: /old.*项目已删除/ })).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: /example-api.*查看日志/ }))
    await waitFor(() => expect(screen.getByRole('log')).toHaveTextContent('演示环境'))
    expect(submit).not.toHaveBeenCalled()
  })
})

it('已有项目在原卡片显示更新，完成后同步当前详情、运行日志和回滚目标', async () => {
  const user = userEvent.setup()
  const project = addWebsiteProject('html', { name: pending.name, port: 8080, access: { mode: 'direct' } })
  const task = { ...pending, projectId: project.id, projectStatus: 'present' } as const
  const { gateway, api } = restore(task)
  const card = await screen.findByRole('article', { name: project.name })
  await waitFor(() => expect(card).toHaveTextContent(task.stage))
  expect(screen.getAllByRole('article')).toHaveLength(1)
  expect(within(card).getByRole('button', { name: '启动' })).toBeDisabled()
  expect(within(card).queryByRole('button', { name: '更新版本' })).not.toBeInTheDocument()
  const logs = vi.spyOn(gateway.websites, 'logs').mockResolvedValueOnce(['上一版本']).mockResolvedValue(['新版本日志'])
  await user.click(within(card).getByRole('button', { name: '详情' }))
  expect(await screen.findByText('上一版本')).toBeInTheDocument()
  expect(screen.getByRole('button', { name: '更新版本' })).toBeDisabled()
  const previousRelease = {
    id: 'release-v1', sourceId: 'old', createdAt: task.createdAt, directory: '/srv/docs', target: 'static' as const,
    spaFallback: false,
  }
  const list = vi.spyOn(gateway.websites, 'list').mockResolvedValue({
    projects: [{ ...project, previousRelease, runState: 'running' }], proxy: { state: 'active', detail: null },
  })
  vi.mocked(api.list).mockResolvedValue([{ ...task, state: 'succeeded', stage: '部署成功' }])
  await act(async () => useWebsiteDeploymentsStore.getState().load(gateway))
  expect(screen.getByText('新版本日志')).toBeInTheDocument()
  expect(screen.getByText('release-v1')).toBeInTheDocument()
  expect(screen.getByRole('button', { name: '更新版本' })).toBeEnabled()
  expect(screen.getByRole('button', { name: '回滚上一版本' })).toBeEnabled()
  expect(list).toHaveBeenCalledTimes(1)
  expect(logs).toHaveBeenCalledTimes(2)
  const rollbackTask = { ...task, id: 'rollback', state: 'publishing' as const, stage: '切换上一成功版本',
    config: { ...task.config, candidateId: 'rollback' } }
  vi.mocked(api.task).mockResolvedValue(rollbackTask)
  const rollback = vi.spyOn(api, 'rollback').mockResolvedValue(rollbackTask)
  await user.click(screen.getByRole('button', { name: '回滚上一版本' }))
  expect(rollback).toHaveBeenCalledExactlyOnceWith(project.id)
  expect(await screen.findByRole('log', { name: '部署日志' })).toBeInTheDocument()
  await user.click(screen.getByRole('button', { name: '关闭弹窗' }))
  expect(screen.getByRole('article', { name: project.name })).toHaveTextContent('切换上一成功版本')
})

it('详情更新版本保持已登记的名称、端口和访问模式，只提交一次更新', async () => {
  const user = userEvent.setup()
  const project = addWebsiteProject('html', { name: 'site', port: 8111,
    access: { mode: 'domain', domain: 'site.example.org', certificatePem: 'cert', privateKeyPem: 'key' } })
  const gateway = await open()
  const submit = vi.spyOn(gateway.websites.deployment!, 'submit')
  await user.click(await screen.findByRole('button', { name: '详情' }))
  await user.click(screen.getByRole('button', { name: '更新版本' }))
  await user.upload(screen.getByLabelText('项目压缩包'), new File(['v2'], 'site.zip'))
  await user.click(screen.getByRole('button', { name: '获取并识别' }))
  expect(await screen.findByLabelText('项目名称 *')).toBeDisabled()
  expect(screen.queryByLabelText('端口 *')).toBeNull()
  expect(screen.queryByRole('button', { name: /访问方式：/ })).not.toBeInTheDocument()
  await user.click(screen.getByRole('button', { name: '更新版本' }))
  await screen.findByText(/演示部署完成/)
  expect(submit).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({
    projectId: project.id, name: 'site', port: undefined, access: { mode: 'domain', domain: 'site.example.org' },
  }))
  await user.click(screen.getByRole('button', { name: '关闭弹窗' }))
  expect(screen.getAllByRole('article')).toHaveLength(1)
})

it('同一提交遇到网络错误后保留请求标识，快速重复点击不产生额外请求', async () => {
  const user = userEvent.setup()
  const gateway = await open()
  const submit = vi.spyOn(gateway.websites.deployment!, 'submit').mockRejectedValueOnce(new Error('请求超时'))
  await prepare('html', user)
  const confirm = screen.getByRole('button', { name: '添加并部署' })
  await user.click(confirm)
  expect(await screen.findByRole('alert')).toHaveTextContent('请求超时')
  await user.dblClick(confirm)
  await screen.findByText(/演示部署完成/)
  expect(submit).toHaveBeenCalledTimes(2)
  expect(submit.mock.calls[0]?.[0].requestId).toBeTruthy()
  expect(submit.mock.calls[1]?.[0].requestId).toEqual(submit.mock.calls[0]?.[0].requestId)
})

it('同名项目同秒重试时优先显示新任务，失败和删除记录仍可从历史查询', async () => {
  const user = userEvent.setup()
  restore({ ...pending, id: 'old', state: 'failed', error: '旧构建失败' },
    { ...pending, id: 'removed', projectStatus: 'deleted', state: 'succeeded' }, pending)
  expect(await screen.findByRole('article')).toHaveTextContent('安装依赖、测试与构建')
  expect(screen.queryByText('旧构建失败')).not.toBeInTheDocument()
  await user.click(screen.getByRole('button', { name: '添加项目' }))
  await user.click(screen.getByText('最近部署记录'))
  const history = within(screen.getByRole('list', { name: '部署记录' }))
  expect(history.getByRole('button', { name: /部署失败/ })).toBeInTheDocument()
  expect(history.getByRole('button', { name: /项目已删除/ })).toBeInTheDocument()
})
