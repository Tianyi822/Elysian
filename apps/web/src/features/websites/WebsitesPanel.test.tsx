import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { createMockGateway } from '../../adapters/mock/gateway'
import { resetWebsitesData } from '../../adapters/mock/websitesData'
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
  useWebsitesStore.setState({ status: 'idle', projects: [], createDialogOpen: false, detailTarget: undefined, settingsTarget: undefined, removeTarget: undefined, proxyStatus: { state: 'active', detail: null }, busyProjectIds: [] })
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
    const steps = screen.getByRole('list', { name: '部署步骤' })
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
    expect(await within(steps).findByRole('listitem', { name: /识别与部署配置.*进行中/ })).toHaveAttribute('aria-current', 'step')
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
  it.each(['missing', 'error'] as const)('Caddy %s 时隐藏访问区域，提交固定直连', async (state) => {
    const user = userEvent.setup(); const gateway = await open()
    act(() => useDependencyProbeStore.setState({ report: { docker: { state: 'ok', detail: null }, caddy: { state, detail: '通道不可用' } }, status: 'ready' }))
    const submit = vi.spyOn(gateway.websites.deployment!, 'submit')
    await prepare('html', user)
    expect(screen.queryByRole('button', { name: /访问方式：/ })).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '构建并部署' }))
    await screen.findByText(/演示部署完成/)
    expect(submit).toHaveBeenCalledWith(expect.objectContaining({ access: { mode: 'direct' }, config: expect.objectContaining({ target: 'static', command: '' }) }))
    await user.click(screen.getByRole('button', { name: '关闭弹窗' }))
    expect(await screen.findByRole('article', { name: 'docs' })).toBeInTheDocument()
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
    expect(await screen.findByRole('button', { name: '构建并部署' })).toBeDisabled()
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
    await user.click(screen.getByRole('button', { name: '部署并启动' }))
    expect(await screen.findByText('已明确跳过测试')).toBeInTheDocument()
  })
  it('Node 静态目标使用 Nginx，构建版本独立显示', async () => {
    const user = userEvent.setup(); await open(); await prepare('node', user)
    await user.click(screen.getByRole('button', { name: /部署目标：/ }))
    await user.click(screen.getByRole('menuitemradio', { name: 'Nginx 静态站点' }))
    expect(screen.queryByLabelText('启动命令 *')).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '构建并部署' }))
    await screen.findByText(/演示部署完成/)
    await user.click(screen.getByRole('button', { name: '关闭弹窗' }))
    const project = await screen.findByRole('article', { name: 'docs' })
    expect(project).toHaveTextContent('Nginx')
    expect(project).toHaveTextContent('构建版本')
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
    await user.click(screen.getByRole('button', { name: '构建并部署' }))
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
    await user.click(screen.getByRole('button', { name: '构建并部署' }))
    const steps = within(screen.getByRole('list', { name: '部署步骤' }))
    expect(await steps.findByRole('listitem', { name: '执行进度：失败' })).toHaveAttribute('aria-current', 'step')
    expect(steps.getAllByRole('listitem', { name: /已完成/ })).toHaveLength(2)
    await user.click(screen.getByRole('button', { name: '重新配置并部署' }))
    expect(steps.getByRole('listitem', { name: /识别与部署配置.*进行中/ })).toHaveAttribute('aria-current', 'step')
    expect(steps.getByRole('listitem', { name: /执行进度.*待执行/ })).toBeInTheDocument()
  })

  it('关闭任务后可从任务列表恢复，键盘焦点在弹窗内', async () => {
    const user = userEvent.setup(); await open(); await prepare('html', user)
    expect(screen.queryByRole('button', { name: '关闭' })).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '构建并部署' })); await screen.findByText(/演示部署完成/)
    expect(within(screen.getByRole('list', { name: '部署步骤' })).getAllByRole('listitem', { name: /已完成/ })).toHaveLength(3)
    expect(screen.queryByRole('button', { name: '关闭' })).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '关闭弹窗' }))
    await user.click(screen.getByRole('button', { name: '部署任务' }))
    await user.click(within(screen.getByLabelText('部署任务列表')).getByRole('button', { name: /docs/ }))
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
    await user.click(screen.getByRole('button', { name: '构建并部署' }))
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
    const previousRelease = { id: 'previous', sourceId: 'source', createdAt, directory: '/srv/docs', target: 'static' as const, runtimeImage: 'nginx', command: '', containerId: 'old-web', containerName: 'old-web' }
    vi.spyOn(gateway.websites, 'list').mockResolvedValue({ projects: [{ ...project, previousRelease }], proxy: { state: 'active', detail: null } })
    let finish!: (task: WebsiteDeploymentTask) => void
    const pending = new Promise<WebsiteDeploymentTask>(resolve => { finish = resolve })
    const rollback = vi.spyOn(gateway.websites.deployment!, 'rollback').mockReturnValueOnce(pending)
    renderApp('/websites', { gateway })
    await userEvent.click(await screen.findByRole('button', { name: /^回滚$/ }))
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

  it('后台每两秒继续回读部署日志，读完终态尾部才停止', async () => {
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
      fireEvent.click(screen.getByRole('button', { name: '构建并部署' }))
      await advance(0)
      const log = screen.getByRole('log', { name: '部署日志' })
      expect(screen.getByText(/演示部署完成/)).toBeInTheDocument()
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

  it('任务列表展开时在后台每两秒回读，收起且无活动任务时停止', async () => {
    const gateway = await open()
    const list = vi.spyOn(gateway.websites.deployment!, 'list')
    const button = screen.getByRole('button', { name: '部署任务' })
    const visibility = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden')
    vi.useFakeTimers()
    const advance = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms))
    try {
      fireEvent.click(button)
      await advance(1999)
      expect(list).not.toHaveBeenCalled()
      await advance(1)
      expect(list).toHaveBeenCalledTimes(1)
      fireEvent.click(button)
      await advance(6000)
      expect(list).toHaveBeenCalledTimes(1)
    } finally {
      visibility.mockRestore()
      vi.useRealTimers()
    }
  })
})
