import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { useEffect, useMemo } from 'react'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { useStore } from 'zustand'
import type { AgentApproval, AgentExecutionGrant, AgentExecutionProfile, AgentRuntimeAccess, CronApprovalPlan } from '@elysian/contracts'
import type { AgentChatGovernance } from '../../contracts/agentChat'
import { ChatApprovals as ChatApprovalsPanel } from './ChatApprovals'
import { createChatApprovalsStore } from '../../stores/chatApprovalsStore'
import { useMessageStore } from '../../stores/messageStore'
import { chatTestApi } from '../../test/agentChatFixtures'
import { ChatTimeline } from './ChatTimeline'

const profile: AgentExecutionProfile = { id: 'bash', revision: 3, enabled: true, name: '工作区 MCP', image: `bash@sha256:${'a'.repeat(64)}`, runtime: 'bash', command: ['/bin/bash'], timeoutSeconds: 60, cpuMillis: 1000, memoryBytes: 134217728, pids: 64, createdAt: '2026-10-16T00:00:00Z' }
const grant: AgentExecutionGrant = { id: 'business', revision: 2, enabled: true, name: '网站目录', directories: [{ path: '/srv/projects/shop', access: 'rw' }], network: [], privateCidrs: [], resources: [{ domain: 'website', id: 'shop', access: 'write' }], createdAt: profile.createdAt }
const approval: AgentApproval = { id: 'approval', runId: 'run', operationId: 'operation', status: 'pending', createdAt: profile.createdAt, expiresAt: '2026-10-17T00:00:00Z', operation: {
  id: 'operation', runId: 'run', taskId: 'task', modelRequestId: 'request', callIndex: 0, modelCallId: 'call', argumentsJson: '{"command":"rm -f old.txt; mv new.txt live.txt"}',
  capability: { name: 'mcp_workspace_edit', description: '工作区 MCP', parameters: {}, source: 'mcp-tool', ref: { id: 'bash', revision: 3 }, readOnly: false }, snapshotDigest: 'digest', workspaceRevision: 7,
  execution: { profile, grant }, policy: 'approval-required', status: 'waiting-approval', approvalId: 'approval', callId: 'call', createdAt: profile.createdAt,
} }
const access: AgentRuntimeAccess = { revision: 1, digest: 'scope-digest', scopeKey: 'scope', kind: 'mcp', directories: grant.directories, network: [], privateCidrs: [], resources: grant.resources, sessionAllowed: true, runtime: { name: 'Bash', image: profile.image, platform: 'linux/amd64', requiresDownload: true } }
const governance = (): AgentChatGovernance => ({ decideAccess: vi.fn(async () => ({ ...approval, status: 'approved' as const, access })), approvals: vi.fn(async () => [approval]), decide: vi.fn(async (_id, decision) => ({ ...approval, status: decision, decision })) })

function ChatApprovals({ api, runId, onChanged, onCancel }: { api: AgentChatGovernance; runId: string; onChanged(): void; onCancel(): void }) {
  const store = useMemo(() => createChatApprovalsStore(api, runId), [api, runId])
  const conversation = useMemo(() => chatTestApi().api, [])
  const state = useStore(store)
  useEffect(() => store.getState().observe(), [store])
  return <>
    <ChatApprovalsPanel state={state} onChanged={onChanged} onCancel={onCancel} />
    {!!Object.keys(state.handoffs).length && <ChatTimeline api={conversation} timeline={{ runId, status: 'waiting-approval', done: false, entries: [] }}
      handoffs={Object.values(state.handoffs)} approvalActions={{ recheck: state.recheck, retry: id => void state.retry(id, onChanged) }}
      active stopped={false} onProgress={() => {}} />}
  </>
}

beforeEach(async () => { useMessageStore.getState().clear(); sessionStorage.clear() })

describe('聊天审批和执行范围', () => {
  it('宿主机脚本只允许逐次确认，展示原文、执行身份和输出文件', async () => {
    const api = governance()
    const script = 'print("hello")'
    const hostPlan = { action: 'script', script, user: 'ely-agent', target: '/var/lib/ely-agent/report.txt', impact: '保存标准输出', argv: ['/usr/bin/python3', '-I', '-B', '-'], readOnly: false, digest: 'plan' }
    vi.mocked(api.approvals).mockResolvedValue([{ ...approval, operation: { ...approval.operation!, capability: { ...approval.operation!.capability, source: 'builtin', name: 'host_exec' }, execution: undefined, argumentsJson: JSON.stringify({ script }), hostPlan } }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    const card = await screen.findByLabelText('宿主机执行计划')
    for (const expected of [script, hostPlan.user, hostPlan.target, hostPlan.impact, '有效至', '/usr/bin/python3']) expect(card).toHaveTextContent(expected)
    expect(screen.queryByText('本次会话始终允许')).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: '批准' }))
    await waitFor(() => expect(api.decide).toHaveBeenCalledWith('approval', 'approved'))
    expect(api.decideAccess).not.toHaveBeenCalled()
  })

  it('定时任务创建审批展示计划详情、未来三次触发、脚本全文与有效期，且不重复通用警示', async () => {
    const api = governance()
    const nextRuns = ['2026-12-28T06:00:00Z', '2026-12-28T07:00:00Z', '2026-12-28T08:00:00Z']
    const script = 'find /tmp -type f -mtime +7 -delete\necho done'
    const cronPlan: CronApprovalPlan = {
      action: 'cron_create',
      jobName: '清理临时文件',
      description: '只清理过期文件',
      schedule: '0 * * * *',
      timezone: 'America/New_York',
      nextRuns,
      payloadMode: 'inline',
      runtime: 'bash',
      content: script,
      runAs: 'elysian',
      workingDir: '/srv/app',
      timeoutSeconds: 120,
      overlapPolicy: 'skip',
      enabled: false,
      env: [
        { key: 'DRY_RUN', value: '1' },
        { key: 'LOG_LEVEL', value: 'info\nA=1' },
      ],
      impact: '将创建定时任务「清理临时文件」，以 elysian 身份按规则 0 * * * * 在宿主机执行命令或脚本。',
      digest: 'cron-digest-1',
    }
    vi.mocked(api.approvals).mockResolvedValue([{
      ...approval,
      expiresAt: '2026-12-28T05:45:00Z',
      operation: {
        ...approval.operation!,
        capability: { ...approval.operation!.capability, source: 'builtin', name: 'cron_create', readOnly: false },
        execution: undefined,
        argumentsJson: JSON.stringify({ name: cronPlan.jobName, schedule: cronPlan.schedule }),
        cronPlan,
      },
    }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    const card = await screen.findByLabelText('定时任务变更计划')
    for (const expected of [
      '创建定时任务',
      '清理临时文件',
      '0 * * * *',
      '初始状态 停用',
      'elysian',
      '/srv/app',
      '120',
      '跳过本次',
      'Bash',
      '环境变量',
      '只清理过期文件',
      'DRY_RUN="1"',
      'LOG_LEVEL="info\\nA=1"',
      cronPlan.impact,
      '仅限本次操作，有效至',
      'America/New_York',
      '2026-12-28 00:45:00',
    ]) expect(card).toHaveTextContent(expected)
    for (const hour of ['01', '02', '03']) expect(card).toHaveTextContent(`2026-12-28 ${hour}:00:00`)
    const pre = card.querySelector('pre')
    expect(pre).not.toBeNull()
    expect(pre).toHaveAttribute('dir', 'ltr')
    expect(pre).toHaveClass('whitespace-pre-wrap', 'font-mono')
    expect(pre?.textContent).toBe(script)
    expect(screen.queryByText('可能产生不可回滚的外部修改或删除。')).not.toBeInTheDocument()
    expect(screen.queryByText('本次会话始终允许')).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: '批准' }))
    await waitFor(() => expect(api.decide).toHaveBeenCalledWith('approval', 'approved'))
    expect(api.decideAccess).not.toHaveBeenCalled()
  })

  it.each(['America/New_York', 'Local', undefined])('定时任务审批跨回拨时按各时刻的偏移展示，时区 %s', async timezone => {
    const api = governance()
    const cronPlan: CronApprovalPlan = {
      action: 'cron_create', timezone, schedule: '30 * * * *', impact: '测试', digest: 'plan',
      nextRuns: ['2026-11-01T01:30:00-04:00', '2026-11-01T01:30:00-05:00', '2026-11-01T02:30:00-05:00'],
    }
    vi.mocked(api.approvals).mockResolvedValue([{
      ...approval, expiresAt: '2026-11-01T01:02:00-05:00',
      operation: {
        ...approval.operation!, execution: undefined, cronPlan,
        capability: { ...approval.operation!.capability, name: 'cron_create', source: 'builtin' },
      },
    }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    const card = await screen.findByLabelText('定时任务变更计划')
    for (const time of ['01:30:00 GMT−04:00', '01:30:00 GMT−05:00', '02:30:00 GMT−05:00']) {
      expect(card).toHaveTextContent(`2026-11-01 ${time}`)
    }
    expect(card).toHaveTextContent('有效至 2026-11-01 01:02:00 GMT−05:00')
  })

  it('定时任务修改审批展示文件模式参数、字段与脚本修改前后对比，并支持拒绝', async () => {
    const api = governance()
    const cronPlan: CronApprovalPlan = {
      action: 'cron_update',
      jobId: 'job-cleanup-1',
      jobName: '备份脚本',
      schedule: '30 2 * * *',
      nextRuns: ['2026-12-29T02:30:00Z'],
      payloadMode: 'file',
      filePath: '/opt/scripts/backup.py',
      interpreter: 'python3',
      args: ['--full', '--verify'],
      runAs: 'elysian',
      workingDir: '/opt/scripts',
      timeoutSeconds: 300,
      overlapPolicy: 'allow',
      diffs: [
        { field: 'schedule', label: '定时规则', before: '0 2 * * *', after: '30 2 * * *' },
        { field: 'payload.content', label: '脚本内容', before: 'echo old', after: 'echo new' },
      ],
      impact: '将修改定时任务「备份脚本」（共 2 处变更），执行前会核对任务版本未发生漂移。',
      digest: 'cron-digest-2',
    }
    vi.mocked(api.approvals).mockResolvedValue([{
      ...approval,
      operation: {
        ...approval.operation!,
        capability: { ...approval.operation!.capability, source: 'builtin', name: 'cron_update', readOnly: false },
        execution: undefined,
        argumentsJson: JSON.stringify({ id: cronPlan.jobId }),
        cronPlan,
      },
    }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    const card = await screen.findByLabelText('定时任务变更计划')
    for (const expected of [
      '修改定时任务',
      '备份脚本',
      'job-cleanup-1',
      '宿主机文件',
      '/opt/scripts/backup.py',
      'Python 3',
      '--full',
      '--verify',
      '允许并发',
      '定时规则',
      '0 2 * * *',
      '30 2 * * *',
      '脚本内容',
      '修改前',
      'echo old',
      '修改后',
      'echo new',
      cronPlan.impact,
    ]) expect(card).toHaveTextContent(expected)
    expect(screen.queryByText('可能产生不可回滚的外部修改或删除。')).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: '拒绝' }))
    await waitFor(() => expect(api.decide).toHaveBeenCalledWith('approval', 'denied'))
    expect(api.decideAccess).not.toHaveBeenCalled()
  })

  it.each([false, true])('在操作参数前显示 Docker 目标，按需授权为 %s', async (onDemand) => {
    const api = governance()
    vi.mocked(api.approvals).mockResolvedValueOnce([{
      ...approval,
      target: { kind: 'docker-container', key: 'a'.repeat(64), label: 'frp', notes: ['非面板创建的用户容器', '特权'] },
      ...(onDemand ? { access: { ...access, kind: 'platform' as const } } : {}),
    }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    const target = await screen.findByText('目标：frp · 非面板创建的用户容器 · 特权')
    const parameters = screen.getByRole('region', { name: '操作参数' })
    expect(target.compareDocumentPosition(parameters) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
    expect(parameters).toHaveTextContent('rm -f old.txt; mv new.txt live.txt')
    expect(parameters).not.toHaveTextContent(approval.operation!.argumentsJson)
    expect(screen.queryByRole('button', { name: '原始 JSON' })).not.toBeInTheDocument()
  })

  it.each([false, true])('默认显示数据库审批的关键参数并可逐字复制原文，按需授权为 %s', async onDemand => {
    const api = governance(), user = userEvent.setup()
    const requestId = '69'.repeat(32)
    const raw = ` { "requestId": "${requestId}", "engine": "MySQL", "instanceName": "mysql-8-0-9662e2", "version": "8.0", "resourceTier": "small", "networkScope": "any-host", "hostPort": 3306 }\n`
    const operation = { ...approval.operation!, execution: undefined, argumentsJson: raw, capability: {
      ...approval.operation!.capability, name: 'database_instance_create', source: 'builtin', description: '审批后创建并启动新的受管数据库实例。',
    } }
    vi.mocked(api.approvals).mockResolvedValue([{ ...approval, operation, ...(onDemand ? { access: { ...access, kind: 'platform' } } : {}) }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    expect(await screen.findByRole('heading', { name: '创建数据库实例' })).toBeInTheDocument()
    const parameters = screen.getByRole('region', { name: '操作参数' })
    for (const value of ['实例名称', 'mysql-8-0-9662e2', 'MySQL', '8.0', '小型', '任意主机', '宿主机端口', '3306', '请求 ID', requestId]) expect(parameters).toHaveTextContent(value)
    expect(parameters.querySelector('pre')).toBeNull()
    await user.click(screen.getByRole('button', { name: '复制参数原文' }))
    expect(await navigator.clipboard.readText()).toBe(raw)
    expect(screen.getByRole('button', { name: '已复制' })).toBeInTheDocument()
    expect(useMessageStore.getState().messages).toEqual([])
  })

  it('结构化参数保留原始数字、空值和 argv 顺序，并可展开嵌套字段', async () => {
    const api = governance(), user = userEvent.setup()
    const argumentsJson = '{"options":{"enabled":false,"port":0,"label":null,"objects":["first",{"text":"last"}]},"large":9007199254740993,"fraction":4.2000e-500,"argv":["echo","","a b"]}'
    vi.mocked(api.approvals).mockResolvedValue([{ ...approval, operation: { ...approval.operation!, argumentsJson } }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    const parameters = await screen.findByRole('region', { name: '操作参数' })
    expect(parameters).toHaveTextContent('9007199254740993')
    expect(parameters).toHaveTextContent('4.2000e-500')
    expect(Array.from(parameters.querySelectorAll('ol li'), item => item.textContent)).toEqual(['echo', '空文本', 'a b'])
    await user.click(screen.getByText('4 个字段'))
    for (const value of ['enabled', '否', 'port', '0', 'label', '未提供']) expect(await screen.findByText(value)).toBeInTheDocument()
    await user.click(screen.getByText('2 个条目'))
    expect(await screen.findByText('first')).toBeVisible()
  })

  it('逻辑库审批只展示已提交的选项', async () => {
    const api = governance()
    const argumentsJson = '{"engine":"Redis","version":"7","database":"shop","newInstance":false}'
    const capability = { ...approval.operation!.capability, name: 'database_provision', source: 'builtin' }
    vi.mocked(api.approvals).mockResolvedValue([{ ...approval, operation: { ...approval.operation!, capability, argumentsJson } }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    expect(await screen.findByRole('heading', { name: '部署数据库' })).toBeInTheDocument()
    const parameters = screen.getByRole('region', { name: '操作参数' })
    expect(parameters).toHaveTextContent('逻辑库名shop')
    expect(parameters).toHaveTextContent('强制新建实例否')
    expect(parameters).not.toHaveTextContent(/实例名称|资源档位|访问范围|宿主机端口|专属用户名/)
  })

  it('审批参数无效时提示原因，仍可按需复制原文', async () => {
    const api = governance(), user = userEvent.setup()
    const argumentsJson = '{"broken":'
    vi.mocked(api.approvals).mockResolvedValue([{ ...approval, operation: { ...approval.operation!, argumentsJson } }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    const parameters = await screen.findByRole('region', { name: '操作参数' })
    expect(parameters).toHaveTextContent('参数格式无效或内容不完整')
    expect(parameters).not.toHaveTextContent(argumentsJson)
    await user.click(screen.getByRole('button', { name: '复制参数原文' }))
    expect(await navigator.clipboard.readText()).toBe(argumentsJson)
  })

  it('读取失败显示重试，重试过程中不误显示空列表', async () => {
    const api = governance()
    let resolve!: (rows: readonly AgentApproval[]) => void
    vi.mocked(api.approvals)
      .mockRejectedValueOnce(new Error('审批清单暂不可用'))
      .mockReturnValueOnce(new Promise(done => { resolve = done }))
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)

    expect(screen.getByText('正在读取审批…')).toBeInTheDocument()
    const retry = await screen.findByRole('button', { name: '重新读取审批' })
    expect(screen.queryByText('暂无待审批操作。')).not.toBeInTheDocument()
    expect(screen.queryByText('正在读取审批…')).not.toBeInTheDocument()
    fireEvent.click(retry)
    expect(screen.getByText('正在读取审批…')).toBeInTheDocument()
    expect(screen.queryByText('暂无待审批操作。')).not.toBeInTheDocument()
    await act(async () => resolve([]))
    expect(screen.getByText('暂无待审批操作。')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '重新读取审批' })).not.toBeInTheDocument()
  })

  it('审批恢复完整命令、工作区版本与真实挂载，批准只作用于精确审批', async () => {
    const user = userEvent.setup()
    const api = governance()
    const changed = vi.fn()
    const cancel = vi.fn()
    render(<ChatApprovals api={api} runId="run" onChanged={changed} onCancel={cancel} />)
    expect(await screen.findByText('rm -f old.txt; mv new.txt live.txt')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '操作详情' }))
    expect(screen.getByText('任务工作区 v7')).toBeInTheDocument()
    expect(screen.getByText('/srv/projects/shop → /grants/0 · rw')).toBeInTheDocument()
    expect(screen.getByText('可能产生不可回滚的外部修改或删除。')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '批准' }))
    expect(api.decide).toHaveBeenCalledWith('approval', 'approved')
    expect(changed).toHaveBeenCalledOnce()
    expect(useMessageStore.getState().messages).toEqual([])
    expect(api.approvals).toHaveBeenCalledWith('run', expect.any(AbortSignal))
  })

  it('切换会话卸载审批，迟到读取不能重新显示旧目标', async () => {
    const api = governance()
    let resolve!: (value: readonly AgentApproval[]) => void
    vi.mocked(api.approvals).mockReturnValue(new Promise(done => { resolve = done }))
    const view = render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    await waitFor(() => expect(api.approvals).toHaveBeenCalled())
    const signal = vi.mocked(api.approvals).mock.calls[0]![1]!
    view.unmount()
    expect(signal.aborted).toBe(true)
    await act(async () => resolve([approval]))
    expect(screen.queryByText('mcp_workspace_edit')).not.toBeInTheDocument()
  })

  it('文件审批呈现固定版本的修改前后和删除，不将空文件当作不存在', async () => {
    const api = governance()
    vi.mocked(api.approvals).mockResolvedValue([{ ...approval, operation: { ...approval.operation!, fileChanges: [
      { path: 'config.txt', before: { bytes: 3, digest: 'old-digest', text: 'old' }, after: { bytes: 0, digest: 'empty-digest', text: '' } },
      { path: 'removed.txt', before: { bytes: 4, digest: 'binary-digest' } },
    ] } }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    expect(await screen.findByLabelText('文件变更 config.txt')).toHaveTextContent('old')
    expect(screen.getByLabelText('文件变更 config.txt')).toHaveTextContent('空文件')
    expect(screen.getByLabelText('文件变更 removed.txt')).toHaveTextContent('binary-digest')
    expect(screen.getByLabelText('文件变更 removed.txt')).toHaveTextContent('不存在')
  })

  it('运行时权限默认仅本次，确认一次即提交范围与批准', async () => {
    const api = governance(), user = userEvent.setup(), changed = vi.fn()
    vi.mocked(api.approvals).mockResolvedValue([{ ...approval, access }])
    render(<ChatApprovals api={api} runId="run" onChanged={changed} onCancel={vi.fn()} />)
    await screen.findByRole('button', { name: '确认并继续' })
    expect(screen.queryByRole('radio', { name: '本会话允许' })).not.toBeInTheDocument()
    expect(screen.getByText(/确认后下载镜像/)).toBeInTheDocument()
    expect(api.decideAccess).not.toHaveBeenCalled()
    await user.click(screen.getByRole('button', { name: '确认并继续' }))
    expect(api.decideAccess).toHaveBeenCalledWith('approval', { requestId: expect.any(String), expectedRevision: 1, expectedDigest: 'scope-digest', decision: 'once' })
    expect(api.decide).not.toHaveBeenCalled()
    expect(changed).toHaveBeenCalledOnce()
  })

  it('结果未知先回读，人工重试复用原请求和选择', async () => {
    const api = governance(), user = userEvent.setup()
    const row = { ...approval, access }
    let finishRead!: (rows: readonly AgentApproval[]) => void
    vi.mocked(api.approvals).mockResolvedValue([row])
      .mockResolvedValueOnce([row]).mockImplementationOnce(() => new Promise(done => { finishRead = done }))
    vi.mocked(api.decideAccess).mockRejectedValueOnce(new Error('连接中断'))
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    await user.click(await screen.findByRole('button', { name: '确认并继续' }))
    const input = vi.mocked(api.decideAccess).mock.calls[0]![1]
    expect(screen.queryByRole('button', { name: '按原选择重试' })).not.toBeInTheDocument()
    await act(async () => finishRead([row]))
    const timeline = within(screen.getByLabelText('回复过程'))
    expect(timeline.queryByRole('button', { name: '按原选择重试' })).not.toBeInTheDocument()
    expect(api.decideAccess).toHaveBeenCalledOnce()
    await user.click(timeline.getByRole('button', { name: '重新核实' }))
    expect(api.decideAccess).toHaveBeenCalledOnce()
    await user.click(await timeline.findByRole('button', { name: '按原选择重试' }))
    expect(api.decideAccess).toHaveBeenNthCalledWith(2, 'approval', input)
  })

  it('确认前发出的旧轮询不能清除结果未知时需要重试的原请求', async () => {
    const api = governance()
    const row = { ...approval, access }
    let finishRead!: (rows: readonly AgentApproval[]) => void
    let failDecision!: (error: Error) => void
    vi.mocked(api.approvals).mockResolvedValue([row]).mockResolvedValueOnce([row])
      .mockImplementationOnce(() => new Promise(done => { finishRead = done }))
    vi.mocked(api.decideAccess).mockImplementationOnce(() => new Promise((_, reject) => { failDecision = reject }))
    vi.useFakeTimers()
    try {
      render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
      await act(async () => {})
      await act(async () => { await vi.advanceTimersByTimeAsync(2000) })
      expect(api.approvals).toHaveBeenCalledTimes(2)
      fireEvent.click(screen.getByRole('button', { name: '确认并继续' }))
      const input = vi.mocked(api.decideAccess).mock.calls[0]![1]

      await act(async () => { finishRead([]) })
      await act(async () => { failDecision(new Error('确认结果未知')) })
      await act(async () => {})
      expect(screen.queryByRole('button', { name: '按原选择重试' })).not.toBeInTheDocument()
      await act(async () => fireEvent.click(screen.getByRole('button', { name: '重新核实' })))
      fireEvent.click(screen.getByRole('button', { name: '按原选择重试' }))
      expect(api.decideAccess).toHaveBeenNthCalledWith(2, 'approval', input)
    } finally {
      vi.useRealTimers()
    }
  })

  it('拒绝权限和停止任务是独立操作', async () => {
    const api = governance(), user = userEvent.setup(), cancel = vi.fn()
    vi.mocked(api.approvals).mockResolvedValue([{ ...approval, access }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={cancel} />)
    await user.click(await screen.findByRole('button', { name: '拒绝' }))
    expect(api.decideAccess).toHaveBeenCalledWith('approval', expect.objectContaining({ decision: 'denied' }))
    expect(cancel).not.toHaveBeenCalled()
  })

  it('恢复已审批的镜像准备进度时，将进度放在工具行', async () => {
    const api = governance()
    vi.mocked(api.approvals).mockResolvedValue([{ ...approval, status: 'approved', access, operation: { ...approval.operation!, preparation: { state: 'pulling', current: 30, total: 100 } } }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    const timeline = within(await screen.findByLabelText('回复过程'))
    expect(timeline.queryByRole('progressbar', { name: '镜像下载进度' })).not.toBeInTheDocument()
    fireEvent.click(timeline.getByRole('button', { name: '展开工具 mcp_workspace_edit 详情' }))
    expect(timeline.getByRole('progressbar', { name: '镜像下载进度' })).toHaveAttribute('aria-valuenow', '30')
    expect(screen.queryByRole('button', { name: '确认并继续' })).not.toBeInTheDocument()
    expect(api.decideAccess).not.toHaveBeenCalled()
  })

  it('人工核实读到新修订时，需要审阅新申请，旧请求不能重试', async () => {
    const api = governance(), user = userEvent.setup()
    const row = { ...approval, access }
    vi.mocked(api.approvals).mockResolvedValue([row])
    vi.mocked(api.decideAccess).mockRejectedValueOnce(new Error('连接中断'))
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    await user.click(await screen.findByRole('button', { name: '确认并继续' }))
    const recheck = await screen.findByRole('button', { name: '重新核实' })
    vi.mocked(api.approvals).mockResolvedValue([{ ...row, access: { ...access, revision: 2, digest: 'new' } }])
    await user.click(recheck)
    expect(await screen.findByRole('button', { name: '确认并继续' })).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '按原选择重试' })).not.toBeInTheDocument()
    expect(api.decideAccess).toHaveBeenCalledOnce()
  })

  it.each(['denied', 'cancelled'] as const)('收到 %s 执行终态后，迟到的待审批回读不能恢复确认重试', async status => {
    const api = governance()
    const row = { ...approval, access }
    let finishRead!: (rows: readonly AgentApproval[]) => void
    vi.mocked(api.approvals).mockResolvedValue([row])
    vi.mocked(api.decideAccess).mockRejectedValueOnce(new Error('连接中断'))
    const store = createChatApprovalsStore(api, row.runId)
    const stop = store.getState().observe()
    try {
      await waitFor(() => expect(store.getState().approvals).toEqual([row]))
      await store.getState().decideAccess(row, 'once', vi.fn())
      vi.mocked(api.approvals).mockImplementationOnce(() => new Promise(done => { finishRead = done }))
      store.getState().recheck(row.id)
      expect(store.getState().handoffs[row.id]?.stage).toBe('verifying')
      store.getState().syncTimeline({
        runId: row.runId, status: status === 'cancelled' ? 'cancelled' : 'failed', done: true,
        entries: [{ kind: 'tool', id: 'request:tool:call', modelRequestId: row.operation!.modelRequestId, modelCallId: row.operation!.modelCallId,
          requestIndex: 0, callIndex: 0, startedAt: '', tool: row.operation!.capability.name, argumentsJson: row.operation!.argumentsJson,
          status, truncated: false }],
      })
      finishRead([row])
      await waitFor(() => expect(store.getState().status).toBe('ready'))
      expect(store.getState().handoffs[row.id]).toMatchObject({ stage: 'closed', outcome: status })
      await store.getState().retry(row.id, vi.fn())
      expect(api.decideAccess).toHaveBeenCalledOnce()
    } finally {
      stop()
    }
  })

  it('准备结果未知的新申请保留原因，键盘确认只核实并继续', async () => {
    const api = governance(), user = userEvent.setup()
    vi.mocked(api.approvals).mockResolvedValue([{ ...approval, id: 'retry', access: { ...access, revision: 2, digest: 'retry' }, operation: { ...approval.operation!, preparation: { state: 'unknown', error: '仅核实本机镜像，尚未确认不会再次下载。' } } }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    const button = await screen.findByRole('button', { name: '重新核实并继续' })
    expect(screen.getByText('仅核实本机镜像，尚未确认不会再次下载。')).toBeInTheDocument()
    button.focus(); await user.keyboard('{Enter}')
    expect(api.decideAccess).toHaveBeenCalledWith('retry', expect.objectContaining({ expectedRevision: 2, expectedDigest: 'retry', decision: 'once' }))
  })

  it('MCP 申请显示原始工具名和完整启动参数，散列别名只放详情', async () => {
    const api = governance(), user = userEvent.setup()
    vi.mocked(api.approvals).mockResolvedValue([{ ...approval, access: { ...access, kind: 'mcp' }, operation: { ...approval.operation!, capability: { ...approval.operation!.capability, source: 'mcp', name: 'mcp_53e2b4_read', originalName: 'read_config' }, execution: { ...approval.operation!.execution!, profile: { ...profile, command: ['node', '/app/mcp.js', '--project', '/grants/0'] } } } }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    expect(await screen.findByRole('heading', { name: 'read_config' })).toBeInTheDocument()
    expect(screen.queryByRole('heading', { name: 'mcp_53e2b4_read' })).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '操作详情' }))
    const command = screen.getByRole('list', { name: '运行环境启动命令' })
    expect(Array.from(command.querySelectorAll('li'), item => item.textContent)).toEqual(['node', '/app/mcp.js', '--project', '/grants/0'])
    expect(screen.getByText('工具别名：mcp_53e2b4_read')).toBeInTheDocument()
  })

  it('内置文件操作解释实际动作，宿主目录不冒充容器挂载', async () => {
    const api = governance(), user = userEvent.setup()
    vi.mocked(api.approvals).mockResolvedValue([{ ...approval, access: { ...access, kind: 'file', runtime: undefined }, operation: { ...approval.operation!, execution: undefined, capability: { ...approval.operation!.capability, source: 'builtin', name: 'files_remove', description: '删除指定业务目录中的文件。' } } }])
    render(<ChatApprovals api={api} runId="run" onChanged={vi.fn()} onCancel={vi.fn()} />)
    await user.click(await screen.findByRole('button', { name: '操作详情' }))
    expect(screen.getByText('删除指定业务目录中的文件。')).toBeInTheDocument()
    expect(screen.getByText('/srv/projects/shop（宿主业务目录） · rw')).toBeInTheDocument()
    expect(screen.queryByText(/→ \/grants/)).not.toBeInTheDocument()
  })



  it('审批提交后切换会话，迟到回执不发布通知', async () => {
    const api = governance()
    let resolve!: (value: AgentApproval) => void
    vi.mocked(api.decide).mockReturnValue(new Promise(done => { resolve = done }))
    const changed = vi.fn()
    const view = render(<ChatApprovals api={api} runId="run" onChanged={changed} onCancel={vi.fn()} />)
    await userEvent.setup().click(await screen.findByRole('button', { name: '批准' }))
    view.unmount()
    await act(async () => resolve({ ...approval, status: 'approved' }))
    expect(changed).not.toHaveBeenCalled()
    expect(useMessageStore.getState().messages).toEqual([])
  })
})
