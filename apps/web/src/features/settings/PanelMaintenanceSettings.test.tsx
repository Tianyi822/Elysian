import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { createMockGateway } from '../../adapters/mock/gateway'
import { createHttpPanelAdapter, PanelHttpError, PanelNetworkError } from '../../adapters/http/panelHttpAdapter'
import { usePanelStore } from '../../stores/panelStore'
import { useMessageStore } from '../../stores/messageStore'
import { renderApp } from '../../test/renderApp'
import type { PanelInfo, PanelTask, PanelTaskReport, PanelUpdate, PanelUpdatePreflight } from '@elysian/contracts'
import { openPanelAddress, reloadPanelPage } from '../../utils/panelNavigation'
import { PANEL_PENDING_KEY, savePanelPending } from '../../stores/panelPending'
import { advanceAuthGeneration } from '../../utils/authGeneration'
vi.mock('../../utils/panelNavigation', () => ({ openPanelAddress: vi.fn(), reloadPanelPage: vi.fn() }))
const ports = { frontendPort: 48100, backendPort: 48101 }
const info: PanelInfo = { ports, commit: 'a'.repeat(40), buildTime: '', repository: 'Tianyi822/Elysian', available: true, reason: '', activeTask: null, lastTask: null }
const task: PanelTask = { id: 'b'.repeat(32), kind: 'ports', state: 'queued', phase: 'checking', createdAt: '2026-10-03T00:00:00Z', updatedAt: '2026-10-03T00:00:00Z', oldPorts: ports, newPorts: { frontendPort: 49000, backendPort: 49001 }, targetCommit: '', error: '' }
const releaseUpdate: PanelUpdate = { channel: 'release', source: 'github', releaseTag: 'v1.2.0', repository: info.repository, branch: '', currentCommit: info.commit, targetCommit: 'd'.repeat(40), available: true, message: '正式版说明' }
beforeEach(() => { vi.clearAllMocks(); sessionStorage.removeItem(PANEL_PENDING_KEY); usePanelStore.getState().clearDisplay() })
function gateway() {
  const result = createMockGateway({ eventStream: 'memory', eventIntervalMs: 60000 })
  result.panel = { ...result.panel, info: async () => info, ports: vi.fn(async () => task) }
  return result
}
describe('端口与更新设置', () => {
  it('面板更新直接显示运行版本，检查更新后与目标版本分别展示', async () => {
    const g = gateway()
    const buildTime = '2026-11-22T10:03:05Z'
    g.panel.info = async () => ({ ...info, releaseTag: 'v1.1.0', buildTime })
    g.panel.checkUpdate = async () => releaseUpdate
    renderApp('/settings?tab=maintenance', { gateway: g })
    const card = within(await screen.findByRole('region', { name: '面板更新' }))
    expect(await card.findByText('v1.1.0')).toBeInTheDocument()
    expect(card.getByText('2026-11-22 18:03 北京时间')).toHaveAttribute('datetime', buildTime)
    expect(card.queryByRole('button', { name: '更新并重启' })).not.toBeInTheDocument()
    expect(card.queryByText('使用正式发版，不包含预发布版本。')).not.toBeInTheDocument()
    await userEvent.click(card.getByRole('button', { name: '检查更新' }))
    expect(await card.findByText('可更新至 v1.2.0')).toHaveAttribute('data-easyui', 'badge')
    expect(card.getByText('v1.1.0')).toBeInTheDocument()
    expect(card.queryByText(releaseUpdate.message)).not.toBeInTheDocument()
    expect(card.queryByText(new RegExp(`${info.commit}|${releaseUpdate.targetCommit}`))).not.toBeInTheDocument()
    expect(useMessageStore.getState().messages).not.toContainEqual(expect.objectContaining({ message: expect.stringMatching(/^检查更新：/) }))
  })

  it('失败回执进入维护日志后只显示一次，日志未到时保留错误', async () => {
    const g = gateway()
    const failed: PanelTask = {
      ...task, kind: 'update', state: 'failed', phase: 'finished', failedPhase: 'downloading-release',
      error: 'GitHub 安装包下载失败：unexpected EOF', targetCommit: releaseUpdate.targetCommit,
      updateSource: 'github', releaseTag: releaseUpdate.releaseTag,
    }
    let finishLog!: (report: PanelTaskReport) => void
    g.panel.info = async () => ({ ...info, lastTask: failed })
    g.panel.task = () => new Promise(resolve => { finishLog = resolve })
    renderApp('/settings?tab=maintenance', { gateway: g })
    const progress = within(await screen.findByRole('region', { name: '面板维护进度' }))
    expect(progress.getByRole('alert')).toHaveTextContent(failed.error)
    expect(progress.queryByText(failed.targetCommit)).not.toBeInTheDocument()
    expect(progress.queryByRole('button', { name: '复制提交' })).not.toBeInTheDocument()

    const logs = `更新来源：GitHub\n版本：${failed.releaseTag}\n目标提交：${failed.targetCommit}\n维护失败：${failed.error}\n`
    await act(async () => finishLog({ task: failed, logs, nextOffset: logs.length }))
    const log = within(progress.getByRole('region', { name: '维护任务日志' }))
    expect(log.getByRole('alert')).toHaveTextContent(failed.error)
    expect(progress.getAllByRole('alert')).toHaveLength(1)
    expect(log.getByText(`目标提交：${failed.targetCommit}`)).toBeInTheDocument()
    expect(progress.queryByText(failed.targetCommit)).not.toBeInTheDocument()
  })

  it('下载阶段失败后显示原版本目标并允许检查更新，重新下载仍沿用原任务', async () => {
    const g = gateway()
    const failed: PanelTask = {
      ...task, kind: 'update', state: 'failed', phase: 'finished', failedPhase: 'downloading-release',
      error: 'GitHub 安装包下载连续 2 分钟未收到数据，未切换版本', targetCommit: releaseUpdate.targetCommit,
      updateSource: 'github', releaseTag: releaseUpdate.releaseTag,
      download: { fileName: 'elysian-linux-amd64.tar.gz', status: 'downloading', completedBytes: 5, totalBytes: 100, bytesPerSecond: 0, updatedAt: '2026-10-03T00:01:00Z' },
    }
    const { failedPhase: _failedPhase, download: _download, ...base } = failed
    const queued: PanelTask = { ...base, state: 'queued', phase: 'downloading-release', error: '', updatedAt: '2026-10-03T00:02:00Z' }
    let currentTask = failed
    g.panel.info = async () => ({ ...info, lastTask: failed })
    g.panel.task = vi.fn(async () => ({ task: currentTask, logs: '', nextOffset: 0 }))
    g.panel.retryDownload = vi.fn(async () => { currentTask = queued; return queued })
    g.panel.update = vi.fn()
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    const card = within(await screen.findByRole('region', { name: '面板更新' }))
    expect(card.getByRole('button', { name: '检查更新' })).toBeEnabled()
    expect(card.queryByRole('button', { name: '更新并重启' })).not.toBeInTheDocument()
    expect(card.getByText(/重新下载目标/)).toHaveTextContent(`重新下载目标 ${failed.releaseTag}（原任务版本）`)
    const retry = await card.findByRole('button', { name: '重新下载' })
    await user.click(retry)
    await waitFor(() => expect(g.panel.retryDownload).toHaveBeenCalledWith(failed.id))
    expect(g.panel.update).not.toHaveBeenCalled()
    expect(await screen.findByText(/维护任务已排队，即将重新下载安装包/)).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '重新下载' })).not.toBeInTheDocument()
    expect(screen.getByRole('button', { name: '检查更新' })).toBeDisabled()
    expect(useMessageStore.getState().messages).toContainEqual(expect.objectContaining({ tone: 'info', message: '已重新开始下载安装包' }))
  })
  it.each(['github', 'gitee'] as const)('%s 下载旧版失败后可检查新版，更新提交绑定新目标', async source => {
    const g = gateway()
    const failed: PanelTask = {
      ...task, kind: 'update', state: 'failed', phase: 'finished', failedPhase: 'downloading-release',
      error: '安装包下载失败', targetCommit: releaseUpdate.targetCommit,
      updateSource: source, releaseTag: 'v0.0.89',
    }
    const latest: PanelUpdate = { ...releaseUpdate, source, releaseTag: 'v0.0.90', targetCommit: 'e'.repeat(40) }
    const queued: PanelTask = {
      ...failed, id: 'c'.repeat(32), state: 'queued', phase: 'checking', failedPhase: undefined,
      error: '', releaseTag: latest.releaseTag, targetCommit: latest.targetCommit,
    }
    let currentTask = failed
    g.panel.info = async () => ({ ...info, lastTask: failed })
    g.panel.task = vi.fn(async () => ({ task: currentTask, logs: '', nextOffset: 0 }))
    g.panel.checkUpdate = vi.fn(async (_channel, selectedSource) => ({ ...latest, source: selectedSource }))
    g.panel.retryDownload = vi.fn()
    g.panel.update = vi.fn(async () => { currentTask = queued; return queued })
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    const card = within(await screen.findByRole('region', { name: '面板更新' }))
    expect(await card.findByRole('button', { name: '重新下载' })).toBeEnabled()
    expect(card.getByText(/重新下载目标/)).toHaveTextContent('v0.0.89（原任务版本）')
    await user.click(card.getByRole('button', { name: '检查更新' }))
    expect(await card.findByText('可更新至 v0.0.90')).toBeInTheDocument()
    expect(card.queryByRole('button', { name: '重新下载' })).not.toBeInTheDocument()
    expect(card.queryByText(/重新下载目标/)).not.toBeInTheDocument()
    expect(card.getByRole('button', { name: '检查更新' })).toBeEnabled()
    expect(g.panel.update).not.toHaveBeenCalled()
    expect(g.panel.retryDownload).not.toHaveBeenCalled()
    await user.click(card.getByRole('button', { name: '更新并重启' }))
    await waitFor(() => expect(g.panel.update).toHaveBeenCalledWith({
      channel: 'release', source, releaseTag: latest.releaseTag, targetCommit: latest.targetCommit,
    }, expect.any(String)))
    expect(usePanelStore.getState().task).toMatchObject({ id: queued.id, releaseTag: 'v0.0.90', targetCommit: latest.targetCommit })
    expect(g.panel.retryDownload).not.toHaveBeenCalled()
  })
  it('已发现更新后可再次检查，检查期间禁止提交旧目标并以新目标更新', async () => {
    const g = gateway()
    const latest = { ...releaseUpdate, releaseTag: 'v1.3.0', targetCommit: 'e'.repeat(40) }
    let finishCheck!: (value: PanelUpdate) => void
    let githubChecks = 0
    g.panel.checkUpdate = vi.fn(async (_channel, source) => {
      if (source === 'github' && ++githubChecks === 2) return new Promise<PanelUpdate>(resolve => { finishCheck = resolve })
      return { ...releaseUpdate, source }
    })
    g.panel.update = vi.fn(async () => ({ ...task, kind: 'update' as const, targetCommit: latest.targetCommit }))
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    await user.click(await screen.findByRole('button', { name: '检查更新' }))
    expect(await screen.findByText('可更新至 v1.2.0')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '检查更新' }))
    expect(screen.getByRole('button', { name: '正在检查…' })).toBeDisabled()
    expect(screen.queryByRole('button', { name: '更新并重启' })).not.toBeInTheDocument()
    expect(screen.queryByText('可更新至 v1.2.0')).not.toBeInTheDocument()
    expect(g.panel.update).not.toHaveBeenCalled()
    await act(async () => finishCheck(latest))
    expect(await screen.findByText('可更新至 v1.3.0')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '更新并重启' }))
    await waitFor(() => expect(g.panel.update).toHaveBeenCalledWith({
      channel: 'release', source: 'github', releaseTag: latest.releaseTag, targetCommit: latest.targetCommit,
    }, expect.any(String)))
  })
  it('检查失败仍明确原任务下载目标，再次检查相同版本后仍重试原任务', async () => {
    const g = gateway()
    const failed: PanelTask = {
      ...task, kind: 'update', state: 'failed', phase: 'finished', failedPhase: 'downloading-release',
      error: '安装包下载失败', targetCommit: releaseUpdate.targetCommit,
      updateSource: 'github', releaseTag: releaseUpdate.releaseTag,
    }
    let failCheck = true
    g.panel.info = async () => ({ ...info, lastTask: failed })
    g.panel.task = vi.fn(async () => ({ task: failed, logs: '', nextOffset: 0 }))
    g.panel.checkUpdate = vi.fn(async (_channel, source) => {
      if (failCheck) throw new Error('更新检查暂时不可用')
      return { ...releaseUpdate, source }
    })
    g.panel.retryDownload = vi.fn(async () => ({ ...failed, state: 'queued' as const, error: '' }))
    g.panel.update = vi.fn()
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    const card = within(await screen.findByRole('region', { name: '面板更新' }))
    await user.click(card.getByRole('button', { name: '检查更新' }))
    expect(await card.findByRole('alert')).toHaveTextContent('更新检查暂时不可用')
    expect(card.getByText(/重新下载目标/)).toHaveTextContent(`${failed.releaseTag}（原任务版本）`)
    expect(card.getByRole('button', { name: '重新下载' })).toBeEnabled()
    expect(card.getByRole('button', { name: '检查更新' })).toBeEnabled()
    failCheck = false
    await user.click(card.getByRole('button', { name: '检查更新' }))
    expect(await card.findByText(`可更新至 ${releaseUpdate.releaseTag}`)).toBeInTheDocument()
    expect(card.queryByRole('alert')).not.toBeInTheDocument()
    await user.click(card.getByRole('button', { name: '重新下载' }))
    await waitFor(() => expect(g.panel.retryDownload).toHaveBeenCalledWith(failed.id))
    expect(g.panel.update).not.toHaveBeenCalled()
  })
  it('切换已失败下载任务的更新源会重新启动检查', async () => {
    const g = gateway()
    const failed: PanelTask = {
      ...task, kind: 'update', state: 'failed', phase: 'finished', failedPhase: 'downloading-release',
      error: 'GitHub 安装包下载连续 2 分钟未收到数据，未切换版本', targetCommit: releaseUpdate.targetCommit,
      updateSource: 'github', releaseTag: releaseUpdate.releaseTag,
    }
    g.panel.info = async () => ({ ...info, lastTask: failed })
    g.panel.task = vi.fn(async () => ({ task: failed, logs: '', nextOffset: 0 }))
    g.panel.checkUpdate = vi.fn(async (_channel, source) => source === 'gitee'
      ? { ...releaseUpdate, source, releaseTag: 'v1.3.0', targetCommit: 'e'.repeat(40) }
      : { ...releaseUpdate, source })
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    expect(await screen.findByRole('button', { name: '重新下载' })).toBeInTheDocument()
    expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled()
    await user.click(screen.getByRole('button', { name: 'Gitee' }))
    await waitFor(() => expect(g.panel.checkUpdate).toHaveBeenCalledTimes(2))
    expect(await screen.findByText('可更新至 v1.3.0')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '重新下载' })).not.toBeInTheDocument()
    expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled()
    expect(screen.getByRole('button', { name: '更新并重启' })).toBeEnabled()
  })
  it('重新下载被拒绝时保留失败任务并显示原因', async () => {
    const g = gateway()
    const failed: PanelTask = {
      ...task, kind: 'update', state: 'failed', phase: 'finished', failedPhase: 'downloading-release',
      error: 'GitHub 安装包下载连续 2 分钟未收到数据，未切换版本', targetCommit: releaseUpdate.targetCommit,
      updateSource: 'github', releaseTag: releaseUpdate.releaseTag,
    }
    g.panel.info = async () => ({ ...info, lastTask: failed })
    g.panel.task = vi.fn(async () => ({ task: failed, logs: '', nextOffset: 0 }))
    g.panel.retryDownload = vi.fn().mockRejectedValue(new PanelHttpError('该更新任务不支持重新下载', 400))
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    await user.click(await screen.findByRole('button', { name: '重新下载' }))
    const card = within(screen.getByRole('region', { name: '面板更新' }))
    expect(await card.findByRole('alert')).toHaveTextContent('该更新任务不支持重新下载')
    expect(card.getByRole('button', { name: '重新下载' })).toBeEnabled()
  })
  it('一次检查两个来源，切换已确认更新的来源会重新检查，迟到回执不覆盖新结果', async () => {
    const g = gateway()
    const pendingGithub: Array<(value: PanelUpdate) => void> = []
    g.panel.checkUpdate = vi.fn((_channel, source) => source === 'github'
      ? new Promise<PanelUpdate>(resolve => { pendingGithub.push(resolve) })
      : Promise.resolve({ ...releaseUpdate, source, releaseTag: 'v1.3.0', targetCommit: 'e'.repeat(40) }))
    g.panel.releases = vi.fn(async () => [])
    renderApp('/settings?tab=maintenance', { gateway: g })
    const user = userEvent.setup()
    await waitFor(() => expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled())
    await user.click(screen.getByRole('button', { name: '检查更新' }))
    await user.click(screen.getByRole('button', { name: 'Gitee' }))
    expect(await screen.findByText('可更新至 v1.3.0')).toBeInTheDocument()
    await act(async () => pendingGithub[0]?.(releaseUpdate))
    expect(screen.queryByText('可更新至 v1.2.0')).not.toBeInTheDocument()
    expect(screen.getByRole('link', { name: '打开 Gitee 仓库' })).toHaveAttribute('href', 'https://gitee.com/Chentyit/Elysian')
    await user.click(screen.getByRole('button', { name: '更新日志' }))
    await waitFor(() => expect(g.panel.releases).toHaveBeenCalledWith('gitee'))
    await user.click(within(await screen.findByRole('dialog', { name: '更新日志' })).getByRole('button', { name: '关闭更新日志' }))
    // 已确认可用更新后切换来源才重新检查；旧一批检查的迟到回执不能覆盖新结果。
    await user.click(screen.getByRole('button', { name: 'GitHub' }))
    await waitFor(() => expect(pendingGithub).toHaveLength(2))
    await act(async () => pendingGithub[0]?.({ ...releaseUpdate, releaseTag: 'v1.0.0', targetCommit: '9'.repeat(40) }))
    expect(screen.queryByText('可更新至 v1.0.0')).not.toBeInTheDocument()
    await act(async () => pendingGithub[1]?.(releaseUpdate))
    expect(await screen.findByText('可更新至 v1.2.0')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: '更新并重启' })).toBeEnabled()
    expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled()
    expect(g.panel.checkUpdate).toHaveBeenCalledTimes(4)
    expect(g.panel.checkUpdate).toHaveBeenCalledWith('release', 'github')
    expect(g.panel.checkUpdate).toHaveBeenCalledWith('release', 'gitee')
  })
  it('Gitee 更新提交结果未知时固定来源并锁定选择', async () => {
    const g = gateway()
    g.panel.checkUpdate = vi.fn(async () => ({ ...releaseUpdate, source: 'gitee' as const }))
    g.panel.update = vi.fn().mockRejectedValue(new PanelNetworkError('响应丢失'))
    g.panel.taskByRequest = vi.fn(async () => null)
    renderApp('/settings?tab=maintenance', { gateway: g })
    const user = userEvent.setup()
    await waitFor(() => expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled())
    await user.click(screen.getByRole('button', { name: 'Gitee' }))
    await user.click(screen.getByRole('button', { name: '检查更新' }))
    await waitFor(() => expect(screen.getByRole('button', { name: '更新并重启' })).toBeEnabled())
    await user.click(screen.getByRole('button', { name: '更新并重启' }))
    await waitFor(() => expect(g.panel.update).toHaveBeenCalledWith(expect.objectContaining({ source: 'gitee', channel: 'release' }), expect.any(String)))
    expect(JSON.parse(sessionStorage.getItem(PANEL_PENDING_KEY)!)).toMatchObject({ input: { source: 'gitee' } })
    expect(screen.getByRole('button', { name: 'GitHub' })).toBeDisabled()
  })

  it('支持资源预检的服务器必须先确认清单，未知提交保留原资源授权', async () => {
    const g = gateway()
    g.panel.info = async () => ({ ...info, resourcePreflightVersion: 1 })
    g.panel.checkUpdate = vi.fn(async () => releaseUpdate)
    const resourcePlan = { preflightId: 'preflight-123', targets: ['service:caddy.service'], stopPanel: true }
    g.panel.preflightUpdate = vi.fn(async (): Promise<PanelUpdatePreflight> => ({ id: resourcePlan.preflightId, expiresAt: new Date(Date.now() + 300000).toISOString(), memory: { totalBytes: 2 ** 31, availableBytes: 2 ** 30, requiredBytes: 1536 * 1024 ** 2, swapTotalBytes: 0, swapFreeBytes: 0 }, disk: { availableBytes: 2 ** 32 }, load: [0, 0, 0], activeAgentRuns: 1, candidates: [{ id: 'service:caddy.service', kind: 'service', name: 'Caddy', memoryBytes: null, recommended: true }], needsRelease: true, stopPanelRecommended: true }))
    g.panel.update = vi.fn().mockRejectedValue(new PanelNetworkError('响应丢失'))
    g.panel.taskByRequest = vi.fn(async () => null)
    renderApp('/settings?tab=maintenance', { gateway: g })
    const user = userEvent.setup()
    await waitFor(() => expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled())
    await user.click(screen.getByRole('button', { name: '检查更新' }))
    await waitFor(() => expect(screen.getByRole('button', { name: '更新并重启' })).toBeEnabled())
    await user.click(screen.getByRole('button', { name: '更新并重启' }))
    expect(await screen.findByRole('dialog', { name: '确认更新资源与停机清单' })).toBeInTheDocument()
    expect(g.panel.update).not.toHaveBeenCalled()
    await waitFor(() => expect(screen.getByRole('button', { name: '确认并更新' })).toBeEnabled())
    await user.click(screen.getByRole('button', { name: '确认并更新' }))
    await waitFor(() => expect(g.panel.update).toHaveBeenCalledWith({ channel: 'release', source: 'github', targetCommit: releaseUpdate.targetCommit, releaseTag: releaseUpdate.releaseTag, resourcePlan }, expect.any(String)))
    expect(JSON.parse(sessionStorage.getItem(PANEL_PENDING_KEY)!)).toMatchObject({ kind: 'update', input: { resourcePlan } })
  })
  it('点击标题旁问号显示直观说明，Escape 关闭', async () => {
    renderApp('/settings?tab=maintenance'); const user = userEvent.setup()
    const portsHelp = '前端端口用于打开面板，后端端口供面板内部使用。保存后会重启，页面会短暂断开。'
    expect(screen.queryByText(portsHelp)).not.toBeInTheDocument()
    await user.click(await screen.findByRole('button', { name: '面板端口说明' }))
    expect(screen.getByRole('dialog', { name: '面板端口说明' })).toHaveTextContent(portsHelp)
    await user.keyboard('{Escape}')
    expect(screen.queryByText(portsHelp)).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '面板更新说明' }))
    expect(screen.getByRole('dialog', { name: '面板更新说明' })).toHaveTextContent('先下载并编译新版本，成功后重启。更新失败会恢复原版本，保留面板数据。')
  })
  it('演示模式明确不可执行，只展示维护设置', async () => {
    renderApp('/settings?tab=maintenance')
    expect(await screen.findByText('仅支持 systemd 安装版，当前为演示模式')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: '保存并重启' })).toBeDisabled()
    expect(screen.getByRole('button', { name: '检查更新' })).toBeDisabled()
    expect(screen.getByRole('button', { name: '更新日志' })).toBeDisabled()
    expect(screen.queryByLabelText('当前密码')).not.toBeInTheDocument()
  })
  it('提交响应丢失后按编号持续核对，404后找到任务且不自动重发', async () => {
    const g = gateway()
    g.panel.ports = vi.fn().mockRejectedValue(new PanelNetworkError('响应丢失'))
    g.panel.taskByRequest = vi.fn().mockResolvedValueOnce(null).mockResolvedValueOnce(task)
    g.panel.task = vi.fn(async () => ({ task, logs: '', nextOffset: 0 }))
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    await waitFor(() => expect(screen.getByLabelText('前端端口')).toHaveValue('48100'))
    await user.click(screen.getByRole('button', { name: '保存并重启' }))
    expect(await screen.findByText(/提交结果未确认/)).toBeInTheDocument()
    expect(screen.getByRole('button', { name: '重启面板' })).toBeDisabled()
    const saved = JSON.parse(sessionStorage.getItem(PANEL_PENDING_KEY)!)
    expect(saved).toMatchObject({ version: 1, kind: 'ports', input: ports })
    expect(g.panel.taskByRequest).toHaveBeenCalledWith(saved.requestId, expect.any(AbortSignal))
    expect(await screen.findByText(/等待执行/, {}, { timeout: 4000 })).toBeInTheDocument()
    expect(g.panel.ports).toHaveBeenCalledTimes(1)
    expect(sessionStorage.getItem(PANEL_PENDING_KEY)).toBeNull()
    expect(screen.queryByText('响应丢失')).not.toBeInTheDocument()
  })
  it('刷新恢复精确请求，人工重试保留编号和输入', async () => {
    const g = gateway()
    const saved = { version: 1 as const, requestId: 'saved-request', kind: 'ports' as const, input: { frontendPort: 49111, backendPort: 49112 } }
    savePanelPending(saved)
    g.panel.taskByRequest = vi.fn(async () => null)
    g.panel.ports = vi.fn().mockRejectedValue(new PanelHttpError('暂时不可用', 503))
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    expect(await screen.findByText(/提交结果未确认/)).toBeInTheDocument()
    expect(g.panel.ports).not.toHaveBeenCalled()
    await user.click(screen.getByRole('button', { name: '重试原维护请求' }))
    await waitFor(() => expect(g.panel.ports).toHaveBeenCalledWith(saved.input, saved.requestId))
    expect(JSON.parse(sessionStorage.getItem(PANEL_PENDING_KEY)!)).toEqual(saved)
    expect(screen.getByRole('button', { name: '保存并重启' })).toBeDisabled()
  })
  it('对账已找到任务后丢弃原提交迟到的错误', async () => {
    const g = gateway(); let reject!: (error: Error) => void
    g.panel.ports = vi.fn(() => new Promise<PanelTask>((_, fail) => { reject = fail }))
    g.panel.taskByRequest = vi.fn(async () => task)
    g.panel.task = vi.fn(async () => ({ task, logs: '', nextOffset: 0 }))
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    await waitFor(() => expect(screen.getByLabelText('前端端口')).toHaveValue('48100'))
    await user.click(screen.getByRole('button', { name: '保存并重启' }))
    expect(await screen.findByText(/等待执行/)).toBeInTheDocument()
    await act(async () => { reject(new PanelHttpError('旧请求错误', 503)) })
    expect(screen.queryByText('旧请求错误')).not.toBeInTheDocument()
    expect(sessionStorage.getItem(PANEL_PENDING_KEY)).toBeNull()
  })
  it('历史更新成功隐藏维护进度，不触发健康探测或自动刷新', async () => {
    const g = gateway(); const finished: PanelTask = { ...task, kind: 'update', state: 'succeeded', phase: 'finished', targetCommit: releaseUpdate.targetCommit, cliRegistration: { status: 'succeeded', error: '' } }
    g.panel.info = async () => ({ ...info, lastTask: finished })
    g.panel.task = async () => ({ task: finished, logs: '', nextOffset: 0 })
    const fetch = vi.fn(); vi.stubGlobal('fetch', fetch)
    try {
      renderApp('/settings?tab=maintenance', { gateway: g })
      await waitFor(() => expect(usePanelStore.getState().task).toEqual(finished))
      expect(screen.queryByRole('region', { name: '面板维护进度' })).not.toBeInTheDocument()
      expect(reloadPanelPage).not.toHaveBeenCalled()
      expect(fetch.mock.calls.some(([url]) => url === '/api/health')).toBe(false)
      expect(useMessageStore.getState().messages).not.toContainEqual(expect.objectContaining({ tone: 'success', message: '面板维护已完成' }))
    } finally { vi.unstubAllGlobals() }
  })
  it('表单不常驻地址，校验相同端口并保留输入', async () => {
    const g = gateway(); renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    const front = await screen.findByLabelText('前端端口'); await waitFor(() => expect(front).toHaveValue('48100'))
    await user.clear(front); await user.type(front, '48101'); await user.click(screen.getByRole('button', { name: '保存并重启' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('前端与后端端口不能相同'); expect(g.panel.ports).not.toHaveBeenCalled()
    await user.clear(front); await user.type(front, '49000'); expect(screen.queryByText(/保存后地址：/)).not.toBeInTheDocument(); expect(screen.queryByText(/当前地址：/)).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '保存并重启' }))
    await waitFor(() => expect(g.panel.ports).toHaveBeenCalledWith({ frontendPort: 49000, backendPort: 48101 }, expect.any(String)))
    expect(await screen.findByText(/等待执行/)).toBeInTheDocument()
    expect(useMessageStore.getState().messages).toContainEqual(expect.objectContaining({ tone: 'info', message: '面板维护任务已提交' }))
  })
  it('确认回车派发于组合结束之后时不提交端口，随后的人工回车才提交', async () => {
    const g = gateway(); const submit = vi.fn(async () => task); g.panel.ports = submit
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    const front = await screen.findByLabelText('前端端口'); await waitFor(() => expect(front).toHaveValue('48100'))
    await user.click(front)
    fireEvent.compositionStart(front)
    fireEvent.change(front, { target: { value: '49000' } })
    fireEvent.compositionEnd(front)
    // 这枚确认回车的 keydown 在 compositionend 之后：isComposing 已为 false，只判组合态会漏掉它。
    expect(fireEvent.keyDown(front, { key: 'Enter', keyCode: 13 })).toBe(false)
    fireEvent.submit(front.closest('form')!)
    expect(submit).not.toHaveBeenCalled()
    expect(sessionStorage.getItem(PANEL_PENDING_KEY)).toBeNull()
    // 守卫只吞那一枚：随后的人工回车照常提交端口任务。
    await user.keyboard('{Enter}')
    await waitFor(() => expect(submit).toHaveBeenCalledExactlyOnceWith({ frontendPort: 49000, backendPort: 48101 }, expect.any(String)))
    expect(await screen.findByText(/等待执行/)).toBeInTheDocument()
  })
  it('真实失败显示原因，重试沿用同一提交编号', async () => {
    const g = gateway(); const submit = vi.fn().mockRejectedValue(new PanelHttpError('端口已被宿主服务占用', 400)); g.panel.ports = submit
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup(); await waitFor(() => expect(screen.getByLabelText('前端端口')).toHaveValue('48100'))
    await user.click(screen.getByRole('button', { name: '保存并重启' })); expect(await screen.findByRole('alert')).toHaveTextContent('端口已被宿主服务占用')
    await user.click(screen.getByRole('button', { name: '保存并重启' })); await waitFor(() => expect(submit).toHaveBeenCalledTimes(2)); expect(submit.mock.calls[0]?.[1]).toBe(submit.mock.calls[1]?.[1])
  })
  it('最新发版按标签检查、展示并提交，更新日志使用相同策略', async () => {
    const g = gateway()
    g.panel.checkUpdate = vi.fn(async (_channel, selectedSource) => ({ ...releaseUpdate, source: selectedSource }))
    g.panel.releases = vi.fn(async () => [])
    g.panel.update = vi.fn(async () => ({ ...task, kind: 'update' as const, newPorts: ports, targetCommit: releaseUpdate.targetCommit, updateChannel: 'release' as const, releaseTag: releaseUpdate.releaseTag }))
    renderApp('/settings?tab=maintenance', { gateway: g })
    const user = userEvent.setup()
    await waitFor(() => expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled())
    expect(screen.getByRole('button', { name: 'Gitee' })).toBeInTheDocument()
    expect(screen.getByRole('group', { name: '更新来源' })).toBeInTheDocument()
    expect(screen.getByRole('link', { name: '打开 GitHub 仓库' })).toHaveAttribute('href', 'https://github.com/Tianyi822/Elysian')
    expect(screen.queryByRole('group', { name: '更新策略' })).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '最新提交' })).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '最新发版' })).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '检查更新' }))
    expect(await screen.findByText('可更新至 v1.2.0')).toBeInTheDocument()
    expect(g.panel.checkUpdate).toHaveBeenCalledWith('release', 'github')
    await user.click(screen.getByRole('button', { name: '更新日志' }))
    const dialog = await screen.findByRole('dialog', { name: '更新日志' })
    expect(g.panel.releases).toHaveBeenCalledWith('github')
    expect(dialog).toHaveTextContent('GitHub · 正式发版记录')
    await user.click(within(dialog).getByRole('button', { name: '关闭更新日志' }))
    await user.click(screen.getByRole('button', { name: '更新并重启' }))
    await waitFor(() => expect(g.panel.update).toHaveBeenCalledWith({ channel: 'release', source: 'github', releaseTag: 'v1.2.0', targetCommit: releaseUpdate.targetCommit }, expect.any(String)))
  })
  it.each([
    { ...releaseUpdate, releaseTag: '', targetCommit: '', available: false, expected: '暂无可用发版' },
    { ...releaseUpdate, targetCommit: info.commit, available: false, expected: '已是最新版本' },
    { ...releaseUpdate, expected: '可更新' },
  ])('发版检查仅显示一次当前版本：$expected', async ({ expected, ...result }) => {
    const g = gateway()
    g.panel.info = async () => ({ ...info, releaseTag: releaseUpdate.releaseTag, buildTime: 'invalid' })
    g.panel.checkUpdate = vi.fn(async () => result)
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    await waitFor(() => expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled())
    await user.click(screen.getByRole('button', { name: '检查更新' }))
    expect(await screen.findByText(expected)).toBeInTheDocument()
    const card = within(screen.getByRole('region', { name: '面板更新' }))
    expect(card.getAllByText(new RegExp(releaseUpdate.releaseTag))).toHaveLength(1)
    expect(card.queryByText('构建时间')).not.toBeInTheDocument()
    if (result.available) expect(card.getByRole('button', { name: '更新并重启' })).toBeEnabled()
    else expect(card.queryByRole('button', { name: '更新并重启' })).not.toBeInTheDocument()
  })
  it('切换来源重新检查失败后不允许提交该来源的旧目标，另一来源的新结果可继续更新', async () => {
    const g = gateway()
    let giteeChecks = 0
    g.panel.checkUpdate = vi.fn(async (_channel, source) => {
      if (source === 'gitee' && ++giteeChecks === 2) throw new Error('Gitee 请求失败')
      return { ...releaseUpdate, source }
    })
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    await waitFor(() => expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled())
    await user.click(screen.getByRole('button', { name: '检查更新' }))
    expect(await screen.findByText('可更新至 v1.2.0')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled()
    await user.click(screen.getByRole('button', { name: 'Gitee' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('Gitee 请求失败')
    expect(screen.queryByRole('button', { name: '更新并重启' })).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: 'GitHub' }))
    expect(screen.getByRole('button', { name: '更新并重启' })).toBeEnabled()
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
    expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled()
    expect(g.panel.checkUpdate).toHaveBeenCalledTimes(4)
  })
  it('刷新后恢复后台任务及回滚错误', async () => {
    const g = gateway(); g.panel.info = async () => ({ ...info, lastTask: { ...task, state: 'rolled-back', error: '健康检查失败，已恢复' } })
    renderApp('/settings?tab=maintenance', { gateway: g }); expect(await screen.findByRole('alert')).toHaveTextContent('健康检查失败，已恢复'); expect(screen.getByRole('link', { name: /打开原地址/ })).toBeInTheDocument()
  })
  it('历史 Gitee 任务仍展示原来源', async () => {
    const g = gateway()
    g.panel.info = async () => ({ ...info, lastTask: { ...task, kind: 'update', state: 'failed', newPorts: ports, updateSource: 'gitee', error: '历史任务失败' } })
    renderApp('/settings?tab=maintenance', { gateway: g })
    expect(await screen.findByText(/更新来源：Gitee/)).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Gitee' })).toBeInTheDocument()
  })
  it('未受理的旧 Gitee 请求被拒绝后释放待确认记录，允许重新检查 GitHub', async () => {
    const g = gateway()
    const saved = { version: 1 as const, requestId: 'retired-gitee-request', kind: 'update' as const, input: { channel: 'commit' as const, source: 'gitee' as const, targetCommit: releaseUpdate.targetCommit, releaseTag: '' } }
    savePanelPending(saved)
    g.panel.taskByRequest = vi.fn(async () => null)
    g.panel.update = vi.fn().mockRejectedValue(new PanelHttpError('面板更新仅支持 GitHub，请重新检查更新', 400))
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    await user.click(await screen.findByRole('button', { name: '重试原维护请求' }))
    await waitFor(() => expect(g.panel.update).toHaveBeenCalledWith(saved.input, saved.requestId))
    await waitFor(() => expect(sessionStorage.getItem(PANEL_PENDING_KEY)).toBeNull())
    expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled()
  })
  it('新入口确认任务提交后跳转，探测使用任务编号', async () => {
    const g = gateway(); g.panel.info = async () => ({ ...info, activeTask: task })
    g.panel.task = async () => ({ task, logs: '检查部署环境\n', nextOffset: 20 })
    g.panel.ready = vi.fn(async () => true)
    renderApp('/settings?tab=maintenance', { gateway: g })
    await waitFor(() => expect(openPanelAddress).toHaveBeenCalledWith(expect.stringContaining(':49000/settings?maintenanceTask=' + task.id)), { timeout: 4000 })
    expect(g.panel.ready).toHaveBeenCalledWith(expect.stringContaining(':49000'), task.id, expect.any(AbortSignal))
  })
  it('刷新后自动读完最后任务的分页日志，不要求点击或跳转历史端口', async () => {
    const g = gateway(); const finished = { ...task, state: 'succeeded' as const }
    g.panel.info = async () => ({ ...info, lastTask: finished })
    const read = vi.fn().mockResolvedValueOnce({ task: finished, logs: '检查部署环境\n', nextOffset: 20, hasMore: true }).mockResolvedValueOnce({ task: finished, logs: '已完成\n', nextOffset: 30, hasMore: false }); g.panel.task = read
    renderApp('/settings?tab=maintenance', { gateway: g })
    await waitFor(() => expect(screen.getByLabelText('维护任务日志')).toHaveTextContent('已完成'))
    expect(read).toHaveBeenLastCalledWith(task.id, 20, expect.any(AbortSignal))
    expect(read).toHaveBeenCalledTimes(2)
    expect(screen.queryByRole('button', { name: '继续读取日志' })).not.toBeInTheDocument()
    expect(openPanelAddress).not.toHaveBeenCalled()
    expect(useMessageStore.getState().messages).toContainEqual(expect.objectContaining({ tone: 'success', message: '面板维护已完成' }))
  })
  it('日志初次展示和更新均贴底，支持等长窗口、任务切换及隐藏后恢复', async () => {
    const height = vi.spyOn(HTMLElement.prototype, 'scrollHeight', 'get').mockReturnValue(1200)
    let resize!: () => void
    const disconnect = vi.fn()
    const originalObserver = globalThis.ResizeObserver
    globalThis.ResizeObserver = class {
      constructor(callback: ResizeObserverCallback) { resize = () => callback([], this) }
      observe() {}
      unobserve() {}
      disconnect() { disconnect() }
    }
    try {
      const g = gateway(); const finished = { ...task, state: 'failed' as const }
      g.panel.info = async () => ({ ...info, lastTask: finished })
      g.panel.task = async () => ({ task: finished, logs: '初始日志\n', nextOffset: 20 })
      const page = renderApp('/settings?tab=maintenance', { gateway: g })
      const viewport = await screen.findByLabelText('维护任务日志')
      expect(viewport.scrollTop).toBe(1200)

      viewport.scrollTop = 0
      height.mockReturnValue(1600)
      act(() => usePanelStore.setState({ logs: '后续日志\n', offset: 40 }))
      expect(viewport.scrollTop).toBe(1600)

      viewport.scrollTop = 0
      act(() => usePanelStore.setState({ offset: 60 }))
      expect(viewport.scrollTop).toBe(1600)

      viewport.scrollTop = 0
      act(() => usePanelStore.setState({ task: { ...finished, id: 'c'.repeat(32) } }))
      expect(viewport.scrollTop).toBe(1600)
      viewport.scrollTop = 0
      height.mockReturnValue(1800)
      act(() => resize())
      expect(viewport.scrollTop).toBe(1800)
      disconnect.mockClear()
      page.unmount()
      expect(disconnect).toHaveBeenCalled()
    } finally { height.mockRestore(); globalThis.ResizeObserver = originalObserver }
  })
  it('更新日志按时间线展示发版，默认展开最新版本，可对照旧版且只标注当前版本', async () => {
    const g = gateway()
    g.panel.info = async () => ({ ...info, releaseTag: 'v1.1.0' })
    g.panel.releases = vi.fn(async () => [
      { tag: 'v1.2.0', notes: '- 防火墙按运行模式保护实际入口\n- 完善设备状态', time: '2026-10-03T12:00:00Z' },
      { tag: 'v1.1.0', notes: '- 部署任务标注项目状态', time: '2026-10-02T12:00:00Z' },
    ])
    renderApp('/settings?tab=maintenance', { gateway: g })
    const user = userEvent.setup()
    await user.click(await screen.findByRole('button', { name: '更新日志' }))
    const dialog = await screen.findByRole('dialog', { name: '更新日志' })
    expect(dialog).toHaveAttribute('data-easyui', 'settle-modal')
    const latest = within(dialog).getByRole('button', { name: /v1\.2\.0/ })
    const older = within(dialog).getByRole('button', { name: /v1\.1\.0/ })
    expect(latest.closest('ol')).toHaveAttribute('data-easyui', 'interactive-timeline')
    expect(latest).toHaveAttribute('aria-expanded', 'true')
    expect(older).toHaveAttribute('aria-expanded', 'false')
    expect(within(dialog).getByText('防火墙按运行模式保护实际入口').tagName).toBe('LI')
    expect(within(dialog).queryByText('部署任务标注项目状态')).not.toBeInTheDocument()
    await user.click(older)
    expect(older).toHaveAttribute('aria-expanded', 'true')
    expect(latest).toHaveAttribute('aria-expanded', 'true')
    expect(document.getElementById(older.getAttribute('aria-controls')!)).toHaveTextContent('部署任务标注项目状态')
    expect(within(dialog).getAllByText('当前版本')).toHaveLength(1)
    expect(older.closest('li')).toHaveAttribute('aria-current', 'true')
    expect(within(older).getByText('当前版本')).toHaveAttribute('data-easyui', 'badge')
    expect(within(dialog).queryByText(info.commit.slice(0, 7))).not.toBeInTheDocument()
    expect(within(dialog).getByText('2026-10-03 20:00 北京时间')).toHaveAttribute('datetime', '2026-10-03T12:00:00Z')
    expect(within(dialog).getByRole('region', { name: '更新日志内容' })).toHaveClass('scroll-area-viewport')
    await user.keyboard('{Enter}')
    expect(older).toHaveAttribute('aria-expanded', 'false')
    expect(g.panel.releases).toHaveBeenCalledTimes(1)
  })
  it('发版说明保留标题、列表、代码与 HTTPS 链接，不加载外部图片或显示无效时间', async () => {
    const g = gateway()
    g.panel.info = async () => ({ ...info, releaseTag: 'v1.2.0-rc' })
    g.panel.releases = async () => [
      { tag: 'v1.2.0', time: 'invalid', notes: [
        'v1.2.0 发版说明', '', '## 新增', '- 支持 `arm64`', '',
        '[安装包](https://github.com/example/file) [站内地址](/api/panel) [不安全链接](javascript:alert)',
        '![示意图](https://example.org/track.png)', '<iframe src="https://example.org"></iframe>',
      ].join('\n') },
      { tag: 'v1.1.0', notes: '   ' },
    ]
    renderApp('/settings?tab=maintenance', { gateway: g })
    const user = userEvent.setup()
    await user.click(await screen.findByRole('button', { name: '更新日志' }))
    const dialog = screen.getByRole('dialog', { name: '更新日志' })
    expect(await within(dialog).findByRole('heading', { name: '新增' })).toBeInTheDocument()
    expect(dialog).not.toHaveTextContent('v1.2.0 发版说明')
    expect(dialog).not.toHaveTextContent('当前版本')
    expect(dialog.querySelector('time, img, iframe')).toBeNull()
    expect(dialog.querySelector('code')).toHaveTextContent('arm64')
    const link = within(dialog).getByRole('link')
    expect(link).toHaveAttribute('href', 'https://github.com/example/file')
    expect(link).toHaveAttribute('rel', 'noopener noreferrer')
    await user.click(within(dialog).getByRole('button', { name: 'v1.1.0' }))
    expect(within(dialog).getByText('暂无发版说明')).toBeInTheDocument()
  })
  it('更新日志关闭再打开时显示加载反馈，忽略上一次迟到的失败', async () => {
    const g = gateway()
    let rejectFirst!: (error: Error) => void
    let resolveSecond!: (value: []) => void
    g.panel.releases = vi.fn()
      .mockImplementationOnce(() => new Promise((_, reject) => { rejectFirst = reject }))
      .mockImplementationOnce(() => new Promise<[]>(resolve => { resolveSecond = resolve }))
    renderApp('/settings?tab=maintenance', { gateway: g })
    const user = userEvent.setup()
    const trigger = await screen.findByRole('button', { name: '更新日志' })
    expect(g.panel.releases).not.toHaveBeenCalled()
    await user.click(trigger)
    await user.keyboard('{Escape}')
    await user.click(trigger)
    const dialog = screen.getByRole('dialog', { name: '更新日志' })
    expect(within(dialog).getByRole('status')).toHaveTextContent('正在读取更新日志')
    await act(async () => { resolveSecond([]) })
    await act(async () => { rejectFirst(new Error('旧窗口的读取失败')) })
    expect(dialog).toHaveTextContent('没有可展示的版本')
    expect(dialog).not.toHaveTextContent('旧窗口的读取失败')
    expect(g.panel.releases).toHaveBeenCalledTimes(2)
  })
  it('更新日志读取失败把原因留在窗口内，重试再次拉取', async () => {
    const g = gateway()
    const releases = vi.fn().mockRejectedValueOnce(new Error('GitHub 不可达，请检查网络或 API 限额')).mockResolvedValueOnce([])
    g.panel.releases = releases
    renderApp('/settings?tab=maintenance', { gateway: g })
    const user = userEvent.setup()
    await user.click(await screen.findByRole('button', { name: '更新日志' }))
    const dialog = await screen.findByRole('dialog', { name: '更新日志' })
    expect(await within(dialog).findByRole('region', { name: '更新日志读取失败' })).toHaveTextContent('GitHub 不可达，请检查网络或 API 限额')
    expect(useMessageStore.getState().messages).toContainEqual(expect.objectContaining({ tone: 'danger', message: '更新日志读取失败：GitHub 不可达，请检查网络或 API 限额' }))
    await user.click(within(dialog).getByRole('button', { name: '重试' }))
    expect(await within(dialog).findByText('没有可展示的版本')).toBeInTheDocument()
    expect(releases).toHaveBeenCalledTimes(2)
  })
  it('更新日志窗口打开时不显示关闭提示，右上角按钮与 Escape 都能关闭', async () => {
    const g = gateway()
    g.panel.releases = vi.fn(async () => [])
    renderApp('/settings?tab=maintenance', { gateway: g })
    const user = userEvent.setup()
    const changelog = await screen.findByRole('button', { name: '更新日志' })
    await user.click(changelog)
    const dialog = screen.getByRole('dialog', { name: '更新日志' })
    const close = within(dialog).getByRole('button', { name: '关闭更新日志' })
    expect(close).toHaveFocus()
    expect(screen.queryByRole('tooltip')).not.toBeInTheDocument()
    await user.click(close)
    expect(screen.queryByRole('dialog', { name: '更新日志' })).not.toBeInTheDocument()
    await waitFor(() => expect(changelog).toHaveFocus())

    await user.keyboard('{Enter}')
    const reopened = screen.getByRole('dialog', { name: '更新日志' })
    expect(within(reopened).getByRole('button', { name: '关闭更新日志' })).toHaveFocus()
    expect(screen.queryByRole('tooltip')).not.toBeInTheDocument()
    await user.keyboard('{Escape}')
    expect(screen.queryByRole('dialog', { name: '更新日志' })).not.toBeInTheDocument()
    await waitFor(() => expect(changelog).toHaveFocus())
  })
  const commitUpdate = { channel: 'commit' as const, source: 'github' as const, releaseTag: '', repository: info.repository, branch: 'main', currentCommit: info.commit, targetCommit: 'c'.repeat(40), available: true, message: '修复说明' }
  it('HTTP IP 缺少 randomUUID 时，检查后仍发送真实更新请求并显示任务进度', async () => {
    const g = gateway()
    const updateTask = { ...task, kind: 'update' as const, newPorts: ports, targetCommit: releaseUpdate.targetCommit }
    const fetch = vi.fn(async (url: RequestInfo | URL, init?: RequestInit) => {
      if (url === '/api/panel') return Response.json(info)
      if (url === '/api/panel/update?channel=release&source=github') return Response.json(releaseUpdate)
      if (url === '/api/panel/update' && init?.method === 'POST') return Response.json(updateTask, { status: 202 })
      if (String(url).startsWith('/api/panel/tasks/by-request/')) return Response.json({ error: '尚无记录' }, { status: 404 })
      if (String(url).startsWith(`/api/panel/tasks/${task.id}?`)) return Response.json({ task: updateTask, logs: '', nextOffset: 0 })
      throw new Error(`未预期的请求：${url}`)
    })
    vi.stubGlobal('crypto', { getRandomValues: crypto.getRandomValues.bind(crypto) })
    vi.stubGlobal('fetch', fetch)
    try {
      g.panel = createHttpPanelAdapter()
      renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
      await waitFor(() => expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled())
      await user.click(screen.getByRole('button', { name: '检查更新' }))
      await user.click(screen.getByRole('button', { name: '更新并重启' }))
      expect(await screen.findByText(/等待执行/)).toBeInTheDocument()
      const submits = fetch.mock.calls.filter(([url, init]) => url === '/api/panel/update' && init?.method === 'POST')
      expect(submits).toHaveLength(1)
      expect(JSON.parse(String(submits[0]![1]!.body))).toEqual({
        channel: 'release', source: 'github', releaseTag: releaseUpdate.releaseTag, targetCommit: releaseUpdate.targetCommit,
        requestId: expect.stringMatching(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/),
      })
      expect(sessionStorage.getItem(PANEL_PENDING_KEY)).toBeNull()
      expect(screen.queryByText('页面操作发生异常，请重试；若仍失败，请刷新页面。')).not.toBeInTheDocument()
    } finally { vi.unstubAllGlobals() }
  })
  it.each([
    ['update', '更新并重启', '面板更新'],
    ['ports', '保存并重启', '面板端口'],
    ['restart', '重启面板', '面板端口'],
  ] as const)('安全随机源不可用时 %s 显示具体原因、解除忙碌且恢复后可重试', async (kind, label, section) => {
    const g = gateway()
    g.panel.checkUpdate = vi.fn(async () => releaseUpdate)
    const accepted = { ...task, kind, newPorts: ports, targetCommit: kind === 'update' ? commitUpdate.targetCommit : '' }
    const submit = vi.fn(async () => accepted)
    g.panel[kind] = submit
    g.panel.taskByRequest = vi.fn(async () => null)
    const browserCrypto = crypto
    vi.stubGlobal('crypto', undefined)
    try {
      renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
      await waitFor(() => expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled())
      if (kind === 'update') await user.click(screen.getByRole('button', { name: '检查更新' }))
      const button = screen.getByRole('button', { name: label })
      await user.click(button)
      expect(await within(screen.getByRole('region', { name: section })).findByRole('alert')).toHaveTextContent('当前浏览器无法生成安全请求标识')
      expect(button).toBeEnabled()
      expect(button).toHaveTextContent(label)
      expect(submit).not.toHaveBeenCalled()
      expect(g.panel.taskByRequest).not.toHaveBeenCalled()
      expect(sessionStorage.getItem(PANEL_PENDING_KEY)).toBeNull()
      expect(screen.queryByText(/提交结果未确认/)).not.toBeInTheDocument()
      vi.stubGlobal('crypto', browserCrypto)
      await user.click(button)
      await waitFor(() => expect(submit).toHaveBeenCalledOnce())
      expect(await screen.findByText(/等待执行/)).toBeInTheDocument()
    } finally { vi.unstubAllGlobals() }
  })
  it.each([undefined, 'gitee'] as const)('恢复的更新请求不依赖随机源，重试精确保留来源 %s 和编号', async (source) => {
    const g = gateway()
    const saved = { version: 1 as const, requestId: 'saved-update-request', kind: 'update' as const, input: { channel: 'commit' as const, ...(source ? { source } : {}), targetCommit: commitUpdate.targetCommit, releaseTag: '' } }
    savePanelPending(saved)
    g.panel.taskByRequest = vi.fn(async () => null)
    g.panel.update = vi.fn().mockRejectedValue(new PanelHttpError('暂时不可用', 503))
    vi.stubGlobal('crypto', undefined)
    try {
      renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
      expect(await screen.findByText(/提交结果未确认/)).toBeInTheDocument()
      expect(g.panel.update).not.toHaveBeenCalled()
      await user.click(screen.getByRole('button', { name: '重试原维护请求' }))
      await waitFor(() => expect(g.panel.update).toHaveBeenCalledWith(saved.input, saved.requestId))
      expect(JSON.parse(sessionStorage.getItem(PANEL_PENDING_KEY)!)).toEqual(saved)
      expect(screen.getByRole('button', { name: '重试原维护请求' })).toBeEnabled()
    } finally { vi.unstubAllGlobals() }
  })
  it('提交更新期间按钮立即进入提交中并阻止重复提交', async () => {
    const g = gateway()
    g.panel.checkUpdate = vi.fn(async () => releaseUpdate)
    let resolveUpdate!: (value: PanelTask) => void
    g.panel.update = vi.fn(() => new Promise<PanelTask>((done) => { resolveUpdate = done }))
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    await waitFor(() => expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled())
    await user.click(screen.getByRole('button', { name: '检查更新' }))
    expect(await screen.findByText('可更新至 v1.2.0')).toBeInTheDocument()
    const submitButton = screen.getByRole('button', { name: '更新并重启' })
    await user.click(submitButton)
    expect(submitButton).toBeDisabled()
    expect(submitButton).toHaveTextContent('正在提交…')
    expect(screen.getByRole('button', { name: '检查更新' })).toBeDisabled()
    expect(g.panel.update).toHaveBeenCalledTimes(1)
    await act(async () => { resolveUpdate({ ...task, kind: 'update' as const, newPorts: ports, targetCommit: commitUpdate.targetCommit }) })
    expect(useMessageStore.getState().messages).toContainEqual(expect.objectContaining({ tone: 'info', message: '面板维护任务已提交' }))
  })
  it('明确拒绝在更新区块留下持久错误行', async () => {
    const g = gateway()
    g.panel.checkUpdate = vi.fn(async () => releaseUpdate)
    g.panel.info = vi.fn(async () => info)
    g.panel.update = vi.fn().mockRejectedValue(new PanelHttpError('请求与当前任务冲突', 409))
    renderApp('/settings?tab=maintenance', { gateway: g }); const user = userEvent.setup()
    await waitFor(() => expect(screen.getByRole('button', { name: '检查更新' })).toBeEnabled())
    await user.click(screen.getByRole('button', { name: '检查更新' }))
    expect(await screen.findByText('可更新至 v1.2.0')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '更新并重启' }))
    expect(await screen.findByRole('alert')).toHaveTextContent('请求与当前任务冲突')
    expect(useMessageStore.getState().messages).not.toContainEqual(expect.objectContaining({ tone: 'danger', message: '面板正忙，请稍后重试' }))
    expect(g.panel.info).toHaveBeenCalledTimes(1)
  })
  it('轮询收到 HTTP 错误立即显示服务端原因，不计断连预算', async () => {
    const g = gateway()
    g.panel.info = async () => ({ ...info, activeTask: { ...task, kind: 'update' as const, newPorts: ports } })
    g.panel.task = vi.fn().mockRejectedValue(new Error('维护任务记录损坏'))
    renderApp('/settings?tab=maintenance', { gateway: g })
    expect(await screen.findByRole('alert')).toHaveTextContent('维护任务记录损坏')
    expect(screen.queryByText(/等待面板恢复连接超时/)).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '重新等待连接' })).not.toBeInTheDocument()
  })
  it('维护进程已退出的活动任务提示疑似中断', async () => {
    const g = gateway()
    const interrupted = { ...task, kind: 'update' as const, newPorts: ports, workerDead: true }
    g.panel.info = async () => ({ ...info, activeTask: interrupted })
    g.panel.task = vi.fn().mockResolvedValue({ task: interrupted, logs: '', nextOffset: 0 })
    renderApp('/settings?tab=maintenance', { gateway: g })
    expect(await screen.findByText(/维护进程已退出/)).toBeInTheDocument()
  })
  it('有效任务回读清除旧轮询错误', async () => {
    const g = gateway(); const activeTask = { ...task, kind: 'restart' as const, newPorts: ports }
    g.panel.info = async () => ({ ...info, activeTask })
    g.panel.task = vi.fn().mockRejectedValue(new PanelHttpError('暂时读取失败', 500))
    renderApp('/settings?tab=maintenance', { gateway: g })
    expect(await screen.findByRole('alert', {}, { timeout: 4000 })).toHaveTextContent('暂时读取失败')
    g.panel.task = vi.fn(async () => ({ task: activeTask, logs: '', nextOffset: 0 }))
    await waitFor(() => expect(screen.queryByText('暂时读取失败')).not.toBeInTheDocument(), { timeout: 4000 })
  })
  it('版本验证的迟到结果不能跨鉴权代次刷新页面', async () => {
    const g = gateway(); const updateTask = { ...task, kind: 'update' as const, newPorts: ports, targetCommit: commitUpdate.targetCommit }
    g.panel.info = async () => ({ ...info, activeTask: updateTask })
    g.panel.task = async () => ({ task: { ...updateTask, state: 'succeeded' as const }, logs: '', nextOffset: 0 })
    let resolve!: (value: Response) => void
    vi.stubGlobal('fetch', vi.fn((url) => url === '/api/health'
      ? new Promise<Response>((done) => { resolve = done })
      : Promise.resolve(new Response('{}'))))
    try {
      renderApp('/settings?tab=maintenance', { gateway: g })
      await waitFor(() => expect(resolve).toBeTypeOf('function'))
      advanceAuthGeneration()
      await act(async () => { resolve(new Response(JSON.stringify({ ok: true, commit: updateTask.targetCommit }))) })
      expect(reloadPanelPage).not.toHaveBeenCalled()
      expect(useMessageStore.getState().messages).not.toContainEqual(expect.objectContaining({ tone: 'success', message: '面板维护已完成' }))
    } finally { vi.unstubAllGlobals() }
  })
  it('更新成功先核对运行版本，不一致不自动刷新并提供手动重载', async () => {
    const g = gateway(); const sha = commitUpdate.targetCommit
    const updateTask = { ...task, kind: 'update' as const, newPorts: ports, targetCommit: sha }
    g.panel.info = async () => ({ ...info, activeTask: updateTask })
    // 页面挂载会读取数次任务，先保持活动；轮询确认执行中之后才放行终态。
    let finished = false
    g.panel.task = vi.fn(async () => finished
      ? { task: { ...updateTask, state: 'succeeded' as const }, logs: '', nextOffset: 0 }
      : { task: updateTask, logs: '', nextOffset: 0 })
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ ok: true, commit: 'f'.repeat(40) }))))
    renderApp('/settings?tab=maintenance', { gateway: g })
    await screen.findByText(/等待执行|正在执行/)
    finished = true
    expect(await screen.findByRole('alert', {}, { timeout: 4000 })).toHaveTextContent('运行版本与更新目标不一致')
    expect(vi.mocked(reloadPanelPage)).not.toHaveBeenCalled()
    expect(screen.getByRole('button', { name: '重新加载面板' })).toBeInTheDocument()
    vi.unstubAllGlobals()
  })
  it('其他页面发起的更新核对运行版本后自动刷新', async () => {
    const g = gateway(); const sha = commitUpdate.targetCommit
    const updateTask = { ...task, kind: 'update' as const, newPorts: ports, targetCommit: sha }
    g.panel.info = async () => ({ ...info, activeTask: updateTask })
    let finished = false
    g.panel.task = vi.fn(async () => finished
      ? { task: { ...updateTask, state: 'succeeded' as const }, logs: '', nextOffset: 0 }
      : { task: updateTask, logs: '', nextOffset: 0 })
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ ok: true, commit: sha }))))
    renderApp('/settings?tab=maintenance', { gateway: g })
    await screen.findByText(/等待执行|正在执行/)
    finished = true
    await waitFor(() => expect(reloadPanelPage).toHaveBeenCalledTimes(1), { timeout: 4000 })
    expect(screen.queryByRole('dialog', { name: '更新完成' })).not.toBeInTheDocument()
    expect(screen.queryByRole('region', { name: '面板维护进度' })).not.toBeInTheDocument()
    vi.unstubAllGlobals()
  })
  it('断连超时后转健康探测自动重连，更新任务不引导新地址', async () => {
    vi.useFakeTimers()
    try {
      const g = gateway(); const sha = commitUpdate.targetCommit
      const updateTask = { ...task, kind: 'update' as const, newPorts: ports, targetCommit: sha }
      g.panel.info = vi.fn(async () => ({ ...info, activeTask: updateTask }))
      g.panel.task = vi.fn().mockRejectedValue(new PanelNetworkError('面板连接失败或响应无效，请稍后重试'))
      renderApp('/settings?tab=maintenance', { gateway: g })
      await act(async () => { await vi.advanceTimersByTimeAsync(1500) })
      await act(async () => { await vi.advanceTimersByTimeAsync(121000) })
      expect(screen.getByText(/等待面板恢复连接超时/)).toBeInTheDocument()
      expect(screen.queryByText(/打开下方新地址/)).not.toBeInTheDocument()
      expect(screen.getByRole('button', { name: '重新加载面板' })).toBeInTheDocument()
      // 面板恢复（健康探测返回目标版本）→ 自动重连轮询 → 亲见 succeeded 且版本一致才刷新。
      vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ ok: true, commit: sha }))))
      g.panel.task = vi.fn().mockResolvedValue({ task: { ...updateTask, state: 'succeeded' as const }, logs: '', nextOffset: 0 })
      await act(async () => { await vi.advanceTimersByTimeAsync(6000) })
      // 恢复触发的重渲染在上一段 act 结束时完成，重连轮询的定时器在这段推进里触发。
      await act(async () => { await vi.advanceTimersByTimeAsync(4000) })
      expect(screen.queryByRole('dialog', { name: '更新完成' })).not.toBeInTheDocument()
      expect(reloadPanelPage).toHaveBeenCalledTimes(1)
      await act(async () => { await vi.advanceTimersByTimeAsync(30_000) })
      expect(reloadPanelPage).toHaveBeenCalledTimes(1)
    } finally {
      vi.unstubAllGlobals()
      vi.useRealTimers()
    }
  })
})

it('升级成功但 CLI 注册失败时显示真实状态并允许重试', async () => {
  const g = gateway()
  const failed: PanelTask = { ...task, kind: 'update', state: 'succeeded', phase: 'finished', cliRegistration: { status: 'failed', error: 'ely 被外部文件占用' } }
  g.panel.info = async () => ({ ...info, lastTask: failed })
  g.panel.task = async () => ({ task: failed, logs: '', nextOffset: 0 })
  let resolve!: (result: PanelTask) => void
  g.panel.retryCLIRegistration = vi.fn(() => new Promise<PanelTask>((done) => { resolve = done }))
  renderApp('/settings?tab=maintenance', { gateway: g })
  expect(await screen.findByText(/面板升级成功、CLI 注册失败/)).toBeInTheDocument()
  expect(reloadPanelPage).not.toHaveBeenCalled()
  await userEvent.click(screen.getByRole('button', { name: '重试 CLI 注册' }))
  expect(screen.getByRole('button', { name: '正在重试…' })).toBeDisabled()
  await act(async () => resolve({ ...failed, cliRegistration: { status: 'failed', error: '仍被占用' } }))
  expect(await screen.findByText(/仍被占用/)).toBeInTheDocument()
  expect(g.panel.retryCLIRegistration).toHaveBeenCalledWith(task.id)
})
