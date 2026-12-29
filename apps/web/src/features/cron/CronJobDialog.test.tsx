import * as Tooltip from '@radix-ui/react-tooltip'
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import type { HostUser, ScheduledJob, ScheduledJobInput } from '@elysian/contracts'
import { GatewayProvider } from '../../adapters/GatewayProvider'
import { createMockGateway } from '../../adapters/mock/gateway'
import type { ElysianGateway } from '../../contracts/adapters'
import { useMessageStore } from '../../stores/messageStore'
import { clearPrivateDisplays } from '../../stores/sessionCleanup'
import { CronJobDialog } from './CronJobDialog'

function makeSecretJob(): ScheduledJob {
  return {
    id: 'job-secret-1',
    name: '含密钥任务',
    description: '测试密文变量默认保留',
    enabled: true,
    schedule: '0 4 * * *',
    payload: { mode: 'inline', runtime: 'bash', content: 'echo "$API_TOKEN"' },
    runAs: 'root',
    workingDir: '/opt/app',
    timeoutSeconds: 600,
    overlapPolicy: 'skip',
    env: [
      { key: 'PUBLIC_ENV', value: 'prod', secret: false, hasValue: true },
      { key: 'API_TOKEN', value: null, secret: true, hasValue: true },
      { key: 'WEBHOOK_SECRET', value: null, secret: true, hasValue: true },
    ],
    nextRunAt: '2026-12-29T04:00:00+08:00',
    lastRun: null,
    createdAt: '2026-12-27T00:00:00.000Z',
    updatedAt: '2026-12-28T01:00:00.000Z',
  }
}

function renderDialog(
  job: ScheduledJob | null,
  overrides: Partial<ElysianGateway['cron']> = {},
  options: { usersFail?: boolean; users?: readonly HostUser[] } = {},
) {
  const base = createMockGateway({ eventStream: 'memory', eventIntervalMs: 60_000 })
  Object.assign(base.cron, overrides)
  const gateway: ElysianGateway = {
    ...base,
    users: options.usersFail
      ? {
          ...base.users,
          list: vi.fn(async () => { throw new Error('无权读取宿主账号') }),
        }
      : options.users
        ? {
            ...base.users,
            list: vi.fn(async () => options.users!),
          }
        : base.users,
  }
  const onClose = vi.fn()
  const onSaved = vi.fn()
  const view = render(
    <Tooltip.Provider delayDuration={0}>
      <GatewayProvider gateway={gateway}>
        <CronJobDialog job={job} onClose={onClose} onSaved={onSaved} />
      </GatewayProvider>
    </Tooltip.Provider>,
  )
  return { ...view, gateway, onClose, onSaved }
}

beforeEach(() => {
  clearPrivateDisplays()
  useMessageStore.setState(useMessageStore.getInitialState())
})

describe('定时任务新建/编辑弹窗', () => {
  it('弹窗内按钮、分段、开关和新增变量操作均关闭按压回弹', async () => {
    const user = userEvent.setup()
    renderDialog(null)
    const dialog = screen.getByRole('dialog', { name: '新建定时任务' })
    const form = within(dialog)
    expect(dialog.querySelector('[data-press-button]')).toBeNull()
    await user.click(form.getByRole('switch', { name: '创建后立即启用' }))
    expect(form.getByRole('switch', { name: '创建后立即启用' })).not.toBeChecked()
    await user.click(form.getByRole('button', { name: '每周' }))
    expect(form.getByRole('button', { name: /执行星期/ })).toBeInTheDocument()
    await user.click(form.getByRole('button', { name: /高级选项/ }))
    await user.click(form.getByRole('button', { name: '添加变量' }))
    expect(form.getByRole('switch', { name: /敏感变量/ })).toBeInTheDocument()
    expect(dialog.querySelector('[data-press-button]')).toBeNull()
  })

  it('每天、每周、每月共用执行时间，切换周期保留时分并更新表达式', async () => {
    const user = userEvent.setup()
    renderDialog(null)
    const form = within(screen.getByRole('dialog'))
    const hour = form.getByLabelText('执行小时')
    await user.clear(hour)
    await user.type(hour, '8')
    await user.click(form.getByRole('button', { name: '每周' }))
    expect(form.getByText('0 8 * * 1')).toBeInTheDocument()
    await user.click(form.getByRole('button', { name: '每月' }))
    await user.type(form.getByLabelText('执行日期'), '5')
    expect(form.getByText('0 8 15 * *')).toBeInTheDocument()
    await user.click(form.getByRole('button', { name: '每天' }))
    expect(form.getByText('0 8 * * *')).toBeInTheDocument()
  })

  it('切换常用周期自动生成 5 段 Cron 并调用 previewSchedule 渲染未来 3 次触发时间', async () => {
    const user = userEvent.setup()
    const previewSchedule = vi.fn<ElysianGateway['cron']['previewSchedule']>(async (expression) => ({
      expression,
      timezone: 'UTC',
      nextRuns: [
        '2026-12-29T03:00:00Z',
        '2026-12-30T03:00:00Z',
        '2026-12-31T03:00:00Z',
      ],
    }))
    renderDialog(null, { previewSchedule })

    const dialog = screen.getByRole('dialog', { name: '新建定时任务' })
    expect(dialog.querySelector('select, datalist')).toBeNull()

    await user.click(within(dialog).getByRole('button', { name: '每隔分钟' }))
    await waitFor(() => expect(previewSchedule).toHaveBeenCalledWith('*/15 * * * *', expect.any(AbortSignal)))

    await user.click(within(dialog).getByRole('button', { name: '每天' }))
    await waitFor(() => expect(previewSchedule).toHaveBeenCalledWith('0 3 * * *', expect.any(AbortSignal)))

    expect(await within(dialog).findByText(/2026-12-29 03:00/)).toBeInTheDocument()
    expect(within(dialog).getByText(/2026-12-30 03:00/)).toBeInTheDocument()
    expect(within(dialog).getByText(/2026-12-31 03:00/)).toBeInTheDocument()
  })

  it('切换内联命令与宿主机文件时执行互斥校验且仅提交当前模式字段', async () => {
    const user = userEvent.setup()
    const createJob = vi.fn<ElysianGateway['cron']['createJob']>(async (input) => ({
      ...makeSecretJob(),
      id: 'created-1',
      name: input.name,
      schedule: input.schedule,
      payload: input.payload,
      env: [],
    }))
    renderDialog(null, { createJob })
    const dialog = screen.getByRole('dialog', { name: '新建定时任务' })

    await user.type(within(dialog).getByLabelText('任务名称'), '备份任务')
    await user.type(within(dialog).getByLabelText('脚本内容'), 'echo from inline')

    // 切换到文件模式，不填路径提交应阻断
    await user.click(within(dialog).getByRole('button', { name: '宿主机文件' }))
    await user.click(within(dialog).getByRole('button', { name: '创建任务' }))
    expect(await within(dialog).findByRole('alert')).toHaveTextContent('绝对路径')
    expect(createJob).not.toHaveBeenCalled()

    // 填写合法绝对路径提交：payload 不应混入 inline 字段
    await user.type(within(dialog).getByLabelText('脚本文件路径'), '/opt/scripts/run.sh')
    await user.type(within(dialog).getByLabelText(/启动参数/), '--dry-run\n--verbose')
    await user.click(within(dialog).getByRole('button', { name: '创建任务' }))

    await waitFor(() => expect(createJob).toHaveBeenCalledTimes(1))
    const submitted = createJob.mock.calls[0]![0]
    expect(submitted.payload).toEqual({
      mode: 'file',
      filePath: '/opt/scripts/run.sh',
      args: ['--dry-run', '--verbose'],
    })
    expect('runtime' in submitted.payload).toBe(false)
    expect('content' in submitted.payload).toBe(false)
  })

  it.each([[['  a  ', '', 'b', '']], [['a\r\nb']], [['']], [[]]])('编辑文件任务保留参数 %j', async (args) => {
    const job: ScheduledJob = { ...makeSecretJob(), payload: { mode: 'file', filePath: '/bin/sh', args } }
    const updateJob = vi.fn<ElysianGateway['cron']['updateJob']>(async () => job)
    renderDialog(job, { updateJob })
    await userEvent.click(screen.getByRole('button', { name: '保存修改' }))
    await waitFor(() => expect(updateJob).toHaveBeenCalledOnce())
    expect(updateJob.mock.calls[0]![1].payload.args).toEqual(args)
  })

  it('编辑含 secret 变量任务时不显示原值，默认保持原值，支持替换和移除', async () => {
    const user = userEvent.setup()
    const updateJob = vi.fn<ElysianGateway['cron']['updateJob']>(async (_id, input: ScheduledJobInput) => ({
      ...makeSecretJob(),
      name: input.name,
      updatedAt: '2026-12-28T02:00:00.000Z',
    }))
    renderDialog(makeSecretJob(), { updateJob })
    const dialog = screen.getByRole('dialog', { name: '编辑定时任务' })

    await user.click(within(dialog).getByRole('button', { name: /高级选项/ }))
    expect(within(dialog).getAllByText(/已保存（密文已隐藏）/)).toHaveLength(2)
    expect(within(dialog).queryByDisplayValue('prod')).toBeInTheDocument()

    // API_TOKEN 保持默认 keep；WEBHOOK_SECRET 切换为 replace
    const secretActionTrigger = within(dialog).getByRole('button', { name: /WEBHOOK_SECRET 操作：保持原值/ })
    await user.click(secretActionTrigger)
    await user.click(await screen.findByRole('menuitemradio', { name: '替换' }))
    await user.type(within(dialog).getByLabelText('WEBHOOK_SECRET 新值'), 'new-secret-value')

    // 若点击新增再移除测试 remove：直接把 API_TOKEN 切换为 remove
    const apiActionTrigger = within(dialog).getByRole('button', { name: /API_TOKEN 操作：保持原值/ })
    await user.click(apiActionTrigger)
    await user.click(await screen.findByRole('menuitemradio', { name: '移除' }))

    await user.click(within(dialog).getByRole('button', { name: '保存修改' }))
    await waitFor(() => expect(updateJob).toHaveBeenCalledTimes(1))
    expect(updateJob).toHaveBeenCalledWith(
      'job-secret-1',
      expect.objectContaining({
        expectedUpdatedAt: '2026-12-28T01:00:00.000Z',
        env: [
          { key: 'PUBLIC_ENV', value: 'prod', secret: false },
          { key: 'API_TOKEN', secret: true, action: 'remove' },
          { key: 'WEBHOOK_SECRET', value: 'new-secret-value', secret: true, action: 'replace' },
        ],
      }),
    )
  })

  it('编辑含 secret 变量任务未改动密文操作时默认提交 keep', async () => {
    const user = userEvent.setup()
    const updateJob = vi.fn<ElysianGateway['cron']['updateJob']>(async () => makeSecretJob())
    renderDialog(makeSecretJob(), { updateJob })
    const dialog = screen.getByRole('dialog', { name: '编辑定时任务' })

    await user.click(within(dialog).getByRole('button', { name: '保存修改' }))
    await waitFor(() => expect(updateJob).toHaveBeenCalledTimes(1))
    expect(updateJob.mock.calls[0]![1].env).toEqual([
      { key: 'PUBLIC_ENV', value: 'prod', secret: false },
      { key: 'API_TOKEN', secret: true, action: 'keep' },
      { key: 'WEBHOOK_SECRET', secret: true, action: 'keep' },
    ])
  })

  it('输入法组合回车期间不误提交，保存失败保留全部草稿并展示行内错误', async () => {
    const user = userEvent.setup()
    const createJob = vi.fn<ElysianGateway['cron']['createJob']>()
      .mockRejectedValueOnce(new Error('任务名称已被占用'))
    const { onClose } = renderDialog(null, { createJob })
    const dialog = screen.getByRole('dialog', { name: '新建定时任务' })

    const nameInput = within(dialog).getByLabelText('任务名称')
    const descInput = within(dialog).getByLabelText('任务备注')
    const contentInput = within(dialog).getByLabelText('脚本内容')

    await user.type(nameInput, '定时同步')
    await user.type(descInput, '保留我的备注')
    await user.type(contentInput, 'echo keep-me')

    // 模拟输入法组合确认回车（包括 compositionend 后紧随的 Enter）
    fireEvent.compositionStart(nameInput)
    fireEvent.keyDown(nameInput, { key: 'Enter', isComposing: true })
    fireEvent.compositionEnd(nameInput)
    const afterCompositionEnter = fireEvent.keyDown(nameInput, { key: 'Enter' })
    expect(afterCompositionEnter).toBe(false)
    expect(createJob).not.toHaveBeenCalled()

    await user.click(within(dialog).getByRole('button', { name: '创建任务' }))
    expect(await within(dialog).findByRole('alert')).toHaveTextContent('任务名称已被占用')
    expect(onClose).not.toHaveBeenCalled()
    expect(nameInput).toHaveValue('定时同步')
    expect(descInput).toHaveValue('保留我的备注')
    expect(contentInput).toHaveValue('echo keep-me')
  })

  it('宿主账号读取失败时安全退回 root，不阻断表单', async () => {
    const user = userEvent.setup()
    renderDialog(null, {}, { usersFail: true })
    const dialog = screen.getByRole('dialog', { name: '新建定时任务' })

    await user.click(within(dialog).getByRole('button', { name: /高级选项/ }))
    const accountTrigger = within(dialog).getByRole('button', { name: /执行账号：root/ })
    expect(accountTrigger).toBeInTheDocument()
    expect(within(dialog).queryByRole('alert')).not.toBeInTheDocument()
  })

  it('预设数字输入为空或越界时显示行内错误并拒绝提交旧 Cron 表达式', async () => {
    const user = userEvent.setup()
    const createJob = vi.fn<ElysianGateway['cron']['createJob']>()
    renderDialog(null, { createJob })
    const dialog = screen.getByRole('dialog', { name: '新建定时任务' })

    await user.type(within(dialog).getByLabelText('任务名称'), '预设校验任务')
    await user.type(within(dialog).getByLabelText('脚本内容'), 'echo check')

    // 每日预设清空小时：禁止 Number('') -> 0，必须阻断提交
    const hourInput = within(dialog).getByLabelText('执行小时')
    await user.clear(hourInput)
    expect(within(dialog).getByText('请填写执行小时（0–23）')).toBeInTheDocument()
    await user.click(within(dialog).getByRole('button', { name: '创建任务' }))
    expect(await within(dialog).findByRole('alert')).toHaveTextContent('请填写执行小时（0–23）')
    expect(createJob).not.toHaveBeenCalled()

    // 切换到每隔分钟并填入越界值 60：必须阻断提交且不沿用旧表达式
    await user.click(within(dialog).getByRole('button', { name: '每隔分钟' }))
    const intervalInput = within(dialog).getByLabelText('间隔分钟')
    await user.clear(intervalInput)
    await user.type(intervalInput, '60')
    expect(within(dialog).getByText('间隔分钟必须是 1–59 之间的整数')).toBeInTheDocument()
    await user.click(within(dialog).getByRole('button', { name: '创建任务' }))
    expect(await within(dialog).findByRole('alert')).toHaveTextContent('间隔分钟必须是 1–59 之间的整数')
    expect(createJob).not.toHaveBeenCalled()
  })

  it('环境变量的移除变量按钮使用 IconButton 并提供 Tooltip 提示', async () => {
    const user = userEvent.setup()
    renderDialog(null)
    const dialog = screen.getByRole('dialog', { name: '新建定时任务' })

    await user.click(within(dialog).getByRole('button', { name: /高级选项/ }))
    await user.click(within(dialog).getByRole('button', { name: '添加变量' }))
    const removeBtn = within(dialog).getByRole('button', { name: '移除变量 未命名' })
    expect(removeBtn).toHaveClass('icon-button')

    await user.hover(removeBtn)
    expect(await screen.findByRole('tooltip')).toHaveTextContent('移除变量 未命名')
  })

  it('执行账号下拉过滤专用/保留/冲突账号，编辑态使用「启用任务」并提示敏感变量脱敏阈值', async () => {
    const user = userEvent.setup()
    const baseUser = { isAdmin: false, loginMethod: 'none' as const, status: 'active' as const, note: null, createdAt: null }
    const users: readonly HostUser[] = [
      { ...baseUser, id: 'u-ops', name: 'ops', uid: 1001, accountType: 'regular', readOnly: false, readOnlyReason: '' },
      { ...baseUser, id: 'u-deploy', name: 'deploy', uid: 1002, accountType: 'regular', readOnly: false, readOnlyReason: '' },
      { ...baseUser, id: 'u-agent', name: 'ely-agent', uid: 998, accountType: 'ely-agent', readOnly: true, readOnlyReason: '专用' },
      { ...baseUser, id: 'u-sqlite', name: 'elysian-sqlite', uid: 2001, accountType: 'sqlite', readOnly: true, readOnlyReason: '专用' },
      { ...baseUser, id: 'u-build', name: 'elysian-build', uid: 1003, accountType: 'regular', readOnly: true, readOnlyReason: '只读' },
      { ...baseUser, id: 'u-panel', name: 'elysian', uid: 999, accountType: 'panel', readOnly: true, readOnlyReason: '面板' },
      { ...baseUser, id: 'u-conflict', name: 'conflict-user', uid: 1005, accountType: 'conflict', readOnly: true, readOnlyReason: '冲突' },
      { ...baseUser, id: 'u-sys', name: 'sys-low', uid: 500, accountType: 'regular', readOnly: false, readOnlyReason: '' },
    ]
    renderDialog(makeSecretJob(), {}, { users })
    const dialog = screen.getByRole('dialog', { name: '编辑定时任务' })

    expect(within(dialog).getByRole('switch', { name: '启用任务' })).toBeInTheDocument()
    expect(within(dialog).queryByRole('switch', { name: '创建后立即启用' })).not.toBeInTheDocument()

    await user.click(within(dialog).getByRole('button', { name: /高级选项/ }))
    expect(within(dialog).getByText('敏感变量值建议至少 4 个字符；不足 4 字节的值不会在日志中脱敏。')).toBeInTheDocument()

    const accountTrigger = within(dialog).getByRole('button', { name: /执行账号：root/ })
    await user.click(accountTrigger)
    await waitFor(() => expect(screen.getAllByRole('menuitemradio').map((el) => el.textContent)).toEqual([
      'root',
      'ops',
      'deploy',
    ]))
  })
})
