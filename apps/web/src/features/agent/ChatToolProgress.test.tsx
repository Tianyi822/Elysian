import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { describe, expect, it, vi } from 'vitest'
import type { AgentChatTimelineEntry, AgentChatTimelineSnapshot } from '@elysian/contracts'
import { chatTestApi } from '../../test/agentChatFixtures'
import { ChatTimeline } from './ChatTimeline'

type Tool = Extract<AgentChatTimelineEntry, { kind: 'tool' }>
const tool: Tool = { id: 'm:tool:t', kind: 'tool', tool: 'docker_image_pull', modelRequestId: 'm', modelCallId: 't', requestIndex: 0,
  callIndex: 0, callId: 'c', startedAt: '', status: 'waiting-task', argumentsJson: '{"id":"mysql:8.4"}', truncated: false }
const snapshot = (entry: Tool): AgentChatTimelineSnapshot => ({ runId: 'r', status: 'waiting-task', done: false, entries: [entry] })

describe('异步工具进度', () => {
  it('工具组折叠时隐藏所有调用和实时进度，重新展开显示最新进度', () => {
    const { api } = chatTestApi()
    const completed: Tool = { ...tool, id: 'completed', modelCallId: 'done', callId: undefined, status: 'succeeded' }
    const draw = (currentBytes: number) => <ChatTimeline timeline={{
      ...snapshot(tool), entries: [completed, { ...tool, callId: undefined, progress: {
        state: 'running', message: '正在下载镜像层', layerId: 'abcdef123456', currentBytes, totalBytes: 1024,
      } }],
    }} api={api} active stopped={false} onProgress={vi.fn()} />
    const view = render(draw(256))
    const group = screen.getByRole('button', { name: /工具调用（2）/ })
    expect(group).toHaveAttribute('aria-expanded', 'false')
    expect(group).toHaveTextContent('成功 1')
    expect(group).toHaveTextContent('执行中 1')
    expect(screen.queryByRole('button', { name: /docker_image_pull/ })).not.toBeInTheDocument()
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument()
    fireEvent.click(group)
    expect(screen.getAllByRole('button', { name: /docker_image_pull/ })).toHaveLength(2)
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument()
    fireEvent.click(screen.getAllByRole('button', { name: '展开工具 docker_image_pull 详情' })[1]!)
    expect(screen.getByRole('progressbar')).toHaveAttribute('aria-valuenow', '25')
    fireEvent.click(group)
    view.rerender(draw(768))
    expect(group).toHaveAttribute('aria-expanded', 'false')
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument()
    expect(screen.queryByRole('status')).not.toBeInTheDocument()
    fireEvent.click(group)
    expect(screen.getAllByRole('button', { name: /docker_image_pull/ })).toHaveLength(2)
    expect(screen.getByRole('progressbar')).toHaveAttribute('aria-valuenow', '75')
    expect(api.calls).not.toHaveBeenCalled()
  })

  it('资源等待直接显示阻塞来源，未派发或中断时不显示执行动画', () => {
    const { api } = chatTestApi()
    const entry: Tool = { ...tool, callId: undefined, tool: 'docker_container_inspect', status: 'waiting-resource', resourceWait: {
      resource: 'docker-container:local:container', runId: 'old-run', operationId: 'old-operation', since: '2026-11-10T08:44:26Z', elapsedSeconds: 46, message: '等待其他操作释放资源', unknown: false,
    } }
    const view = render(<ChatTimeline timeline={snapshot(entry)} api={api} active stopped={false} onProgress={vi.fn()} />)
    expect(screen.getByText('等待资源')).toBeInTheDocument()
    expect(screen.getByText(/已等待 46 秒/)).toBeInTheDocument()
    expect(screen.getByText(/运行 old-run · 操作 old-operation/)).toBeInTheDocument()
    expect(view.container.querySelector('[data-loading-orb="connecting"]')).toHaveAttribute('data-paused', 'true')
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument()
    view.rerender(<ChatTimeline timeline={{ ...snapshot({ ...entry, status: 'not-executed', resourceWait: { ...entry.resourceWait!, unknown: true, message: '此前操作结果待核实' } }), status: 'interrupted', done: true }} api={api} active={false} stopped={false} onProgress={vi.fn()} />)
    expect(screen.getByText('未执行')).toBeInTheDocument()
    expect(screen.getByText(/此前操作结果待核实/)).toBeInTheDocument()
    expect(view.container.querySelector('[data-loading-orb]')).not.toBeInTheDocument()
    expect(api.calls).not.toHaveBeenCalled()
  })
  it('折叠时隐藏当前镜像层的真实进度，展开后显示且切层不继承旧比例', async () => {
    const { api } = chatTestApi()
    api.calls.mockResolvedValue([{ id: 'c', runId: 'r', tool: tool.tool, modelRequestId: 'm', modelCallId: 't', status: 'running', stepIndex: 0, args: {}, truncated: false }])
    const draw = (entry: Tool) => <ChatTimeline timeline={snapshot(entry)} api={api} active stopped={false} onProgress={vi.fn()} />
    const first: Tool = { ...tool, progress: { state: 'running', message: '正在下载镜像层', layerId: 'abcdef123456', currentBytes: 512, totalBytes: 1024 } }
    const view = render(draw(first))
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument()
    expect(api.calls).not.toHaveBeenCalled()
    fireEvent.click(screen.getByRole('button', { name: `展开工具 ${tool.tool} 详情` }))
    await waitFor(() => expect(api.calls).toHaveBeenCalledOnce())
    expect(screen.getByRole('progressbar')).toHaveAttribute('aria-valuenow', '50')
    expect(screen.getByText(/512 B \/ 1.0 KiB · 50%/)).toBeInTheDocument()
    expect(screen.getByText(/当前层 abcdef123456/)).toBeInTheDocument()
    view.rerender(draw({ ...tool, progress: { state: 'running', message: '正在解压镜像层', layerId: 'other-layer' } }))
    expect(screen.getByRole('progressbar')).not.toHaveAttribute('aria-valuenow')
    expect(screen.queryByText(/50%/)).not.toBeInTheDocument()
    view.rerender(draw({ ...first, progress: { ...first.progress!, currentBytes: 0 } }))
    expect(screen.getByRole('progressbar')).toHaveAttribute('aria-valuenow', '0')
    api.calls.mockResolvedValue([{ id: 'c', runId: 'r', tool: tool.tool, modelRequestId: 'm', modelCallId: 't', status: 'succeeded', stepIndex: 0, args: {}, truncated: false, result: { state: 'succeeded' } }])
    view.rerender(draw({ ...first, status: 'succeeded' }))
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument()
    expect(within(await screen.findByRole('region', { name: '结果' })).getByText('succeeded')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: `收起工具 ${tool.tool} 详情` })).toHaveAttribute('aria-expanded', 'true')
  })

  it.each([
    ['website_deployment_submit', '安装依赖、测试与构建'],
    ['container_app_build_submit', '打包构建上下文'],
    ['database_create', '正在执行数据库任务'],
    ['docker_image_pull', '正在准备镜像拉取'],
  ])('刷新后 %s 从快照恢复阶段，展开后不编造百分比', (name, message) => {
    const { api } = chatTestApi()
    render(<ChatTimeline timeline={snapshot({ ...tool, callId: undefined, tool: name, progress: { state: 'running', message } })} api={api} active stopped={false} onProgress={vi.fn()} />)
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: `展开工具 ${name} 详情` }))
    expect(screen.getByText(message)).toBeInTheDocument()
    expect(screen.getByRole('progressbar')).not.toHaveAttribute('aria-valuenow')
    expect(api.calls).not.toHaveBeenCalled()
  })

  it('结果未确认时停止进度动画并常驻显示原因，旧任务没有进度字段仍能展示', () => {
    const { api } = chatTestApi()
    const progressTool: Tool = { ...tool, callId: undefined }
    const draw = (entry: Tool) => <ChatTimeline timeline={snapshot(entry)} api={api} active stopped={false} onProgress={vi.fn()} />
    const view = render(draw(progressTool))
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: `展开工具 ${tool.tool} 详情` }))
    expect(screen.getByRole('progressbar')).not.toHaveAttribute('aria-valuenow')
    expect(view.container.querySelector('[data-loading-orb="connecting"]')).not.toHaveAttribute('data-paused')
    const message = 'Docker 连续 5 分钟未返回拉取数据，结果未确认，禁止重新拉取或换源重投'
    view.rerender(draw({ ...progressTool, progress: { state: 'unknown', message } }))
    expect(screen.queryByRole('progressbar')).not.toBeInTheDocument()
    expect(screen.getByText('结果未确认')).toBeInTheDocument()
    expect(screen.getByText(message).closest('[role="status"]')).toHaveTextContent(message)
    expect(view.container.querySelector('[data-loading-orb]')).not.toBeInTheDocument()
  })
})
