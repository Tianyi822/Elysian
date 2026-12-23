import { messageHistoryText } from '../../test/messageHistory'
import { readFileSync } from 'node:fs'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { PANEL_PORT } from '@elysian/contracts'
import type { FirewallRule } from '@elysian/contracts'
import type { ElysianGateway } from '../../contracts/adapters'
import { createMockGateway } from '../../adapters/mock/gateway'
import { SEED_FORWARDS, SEED_IP_RULES, SEED_RULES, resetFirewallData } from '../../adapters/mock/firewallData'
import { useFirewallStore, FIREWALL_PAGE_SIZE } from '../../stores/firewallStore'
import { useMessageStore } from '../../stores/messageStore'
import { renderApp } from '../../test/renderApp'
import { scrollTablesToEnd } from '../../test/tableRows'

/**
 * 防火墙面板的端到端行为：分页、搜索、开关、三类规则视图与增删改。
 * 数据走默认 mock 数据集（种子规则），计数断言直接取种子长度，避免抄数字走样。
 */

const SEED_RULE_COUNT = SEED_RULES.length

function sessionGateway(overrides: Partial<ElysianGateway['firewall']> = {}): ElysianGateway {
  const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
  const firewall = base.firewall
  return {
    ...base,
    // 适配器方法在原型上，展开会丢；显式委托再叠加覆盖项。
    firewall: {
      async overview(this: ElysianGateway['firewall']) {
        const [toggles, rules] = await Promise.all([this.toggles(), this.list()])
        return { toggles, rules }
      },
      dockerPorts: async () => ({ inventory: 'ready', ports: [], guard: { state: 'unsupported', kernelVerified: false } }),
      list: () => firewall.list(),
      toggles: () => firewall.toggles(),
      setToggles: (next) => firewall.setToggles(next),
      create: (input) => firewall.create(input),
      update: (ruleId, input) => firewall.update(ruleId, input),
      remove: (ruleId) => firewall.remove(ruleId),
      listIpRules: () => firewall.listIpRules(),
      createIpRule: (input) => firewall.createIpRule(input),
      updateIpRule: (ruleId, input) => firewall.updateIpRule(ruleId, input),
      removeIpRule: (ruleId) => firewall.removeIpRule(ruleId),
      listForwards: () => firewall.listForwards(),
      createForward: (input) => firewall.createForward(input),
      updateForward: (ruleId, input) => firewall.updateForward(ruleId, input),
      removeForward: (ruleId) => firewall.removeForward(ruleId),
      scanProtection: () => firewall.scanProtection(),
      setRuleScanProtection: (id, enabled) => firewall.setRuleScanProtection(id, enabled),
      setScanProtection: (enabled) => firewall.setScanProtection(enabled),
      setScanConfig: (config) => firewall.setScanConfig(config),
      unblockIp: (ip) => firewall.unblockIp(ip),
      syncFromSystem: () => firewall.syncFromSystem(),
      ...overrides,
    },
  }
}

/** 等规则表就绪（加载态消失、出现分页条）。 */
async function openFirewallPage(gateway: ElysianGateway = sessionGateway()) {
  renderApp('/security', { gateway })
  await screen.findByRole('region', { name: '端口规则表' })
}

beforeEach(() => {
  resetFirewallData()
  useFirewallStore.setState({
    status: 'idle',
    errorMessage: undefined,
    rules: [],
    ipRules: [],
    forwards: [],
    tab: 'port',
    toggles: { firewallEnabled: true, pingBlocked: true, defaultIncoming: 'deny', defaultOutgoing: 'allow' },
    search: '',
    page: 1,
    dialogRule: undefined,
    dialogIpRule: undefined,
    dialogForward: undefined,
    removeTarget: undefined,
    scanSaving: false,
    scanStatus: 'idle',
    scanProtection: {
      enabled: false,
      config: { ports: [], windowSeconds: 60, hitCount: 8, banSeconds: 3600 },
      stats: { totalBlockedIps: 0, totalFailedConnections: 0, currentBlockedIps: 0, currentFailedConnections: 0 },
      blocked: [],
    },
    syncing: false,
    saving: false,
    toggling: false,
    removingRuleIds: [],
    unblockingIps: [],
  })
})

afterEach(() => vi.unstubAllEnvs())

describe('防火墙面板', () => {
  it('Docker 双栈发布分地址族登记并从行内预填', async () => {
    const user = userEvent.setup()
    const binding = { containerId: 'ctr', containerName: 'derper', hostIp: '::', hostPort: 12080, containerPort: 80, protocol: 'tcp' }
    const dockerPorts = vi.fn<ElysianGateway['firewall']['dockerPorts']>()
      .mockResolvedValueOnce({
        inventory: 'ready',
        ports: [binding, { ...binding, hostIp: '0.0.0.0' }],
        guard: { state: 'verified', kernelVerified: true },
      })
      .mockResolvedValue({ inventory: 'unavailable', ports: [], guard: { state: 'degraded', kernelVerified: true } })
    const remove = vi.fn()
    await openFirewallPage(sessionGateway({ list: async () => [], dockerPorts, remove }))
    const table = screen.getByRole('table', { name: '端口规则表' })
    const [add] = await within(table).findAllByRole('button', { name: '为 12080/tcp 配置规则' })
    expect(add).toBeDefined()
    const row = within(add!.closest<HTMLElement>('[role="row"]')!)
    expect(within(table).getAllByRole('row')).toHaveLength(3)
    expect(row.getByRole('cell', { name: 'derper · ::' })).toBeInTheDocument()
    expect(row.getByRole('cell', { name: '沿用防火墙' })).toBeInTheDocument()
    expect(within(table).queryByRole('cell', { name: /^(80|0\.0\.0\.0|::)$/ })).not.toBeInTheDocument()
    expect(screen.queryByRole('region', { name: 'Docker 发布端口' })).not.toBeInTheDocument()
    expect(screen.queryByText('Docker 转发已核验')).not.toBeInTheDocument()
    await user.click(row.getByRole('button', { name: '删除' }))
    expect(messageHistoryText('status')).toContain('tcp 12080 没有独立规则可删除')
    const checkbox = row.getByRole('checkbox', { name: '选择 tcp 12080' })
    await user.click(checkbox)
    const actions = screen.getByRole('group', { name: '多选操作' })
    await user.click(within(actions).getByRole('button', { name: '删除' }))
    const skipped = await screen.findByRole('dialog', { name: '删除结果' })
    expect(skipped).toHaveTextContent('跳过 · 没有独立规则可删除')
    expect(within(skipped).queryByRole('button', { name: '确认删除' })).not.toBeInTheDocument()
    expect(remove).not.toHaveBeenCalled()
    await user.click(within(skipped).getByRole('button', { name: '关闭' }))
    await user.click(checkbox)
    await user.click(add!)
    const dialog = await screen.findByRole('dialog', { name: '添加端口规则' })
    expect(within(dialog).getByDisplayValue('12080')).toBeInTheDocument()
    expect(within(dialog).getByText(/来源留空时覆盖所有来源/)).toBeInTheDocument()
    await user.keyboard('{Escape}')
    await waitFor(() => expect(add).toHaveFocus())
    await user.click(screen.getByRole('button', { name: '同步规则' }))
    expect(await screen.findByText(/容器信息更新于/)).toBeInTheDocument()
    expect(screen.getByText('Docker 转发规则已核验，自动同步服务异常。')).toBeInTheDocument()
    expect(add).toBeDisabled()
    expect(row.getByRole('cell', { name: '发布待核验' })).toBeInTheDocument()
  })

  it('Docker 当前绑定显示规则端口正常使用，保留真实策略与可编辑的原备注', async () => {
    const user = userEvent.setup()
    const rule = { ...SEED_RULES[0]!, id: 'derper-rule', port: 12080, portTo: null, family: 'ipv4', protocol: 'tcp',
      status: 'unused', direction: 'inbound', policy: 'deny', source: '192.0.2.0/24', note: '原备注' } as const
    const binding = { containerId: 'ctr', containerName: 'derper', hostIp: '0.0.0.0', hostPort: 12080, containerPort: 80, protocol: 'tcp' }
    await openFirewallPage(sessionGateway({
      list: async () => [rule],
      dockerPorts: async () => ({ inventory: 'ready', guard: { state: 'verified', kernelVerified: true }, ports: [
        binding, { ...binding, hostIp: '::', containerName: 'derper-v6' },
        { ...binding, containerId: 'frp', containerName: 'frp', hostPort: 3478, containerPort: 3478, protocol: 'udp' },
      ] }),
    }))
    const table = screen.getByRole('table', { name: '端口规则表' })
    const note = await within(table).findByText('原备注 · derper')
    const savedRow = within(note.closest<HTMLElement>('[role="row"]')!)
    expect(savedRow.getByRole('cell', { name: '正常' })).toBeInTheDocument()
    expect(savedRow.getByText('拒绝')).toBeInTheDocument()
    expect(savedRow.getByText('192.0.2.0/24')).toBeInTheDocument()
    expect(within(table).getByText('derper-v6 · ::')).toBeInTheDocument()
    const configure = within(table).getByRole('button', { name: '为 3478/udp 配置规则' })
    const publishedOnly = within(configure.closest<HTMLElement>('[role="row"]')!)
    expect(publishedOnly.getByRole('cell', { name: '正常' })).toBeInTheDocument()
    expect(publishedOnly.getByRole('cell', { name: '沿用防火墙' })).toBeInTheDocument()
    await user.type(screen.getByLabelText('搜索端口、来源或备注'), 'derper')
    await waitFor(() => expect(within(table).queryByText(/^frp/)).not.toBeInTheDocument())
    await user.click(within(table).getByRole('checkbox', { name: '全选已加载的匹配行' }))
    expect(await screen.findByText('已选 2 项')).toBeInTheDocument()
    await user.click(savedRow.getByRole('button', { name: '修改' }))
    const dialog = await screen.findByRole('dialog', { name: '修改端口规则' })
    expect(within(dialog).getByRole('textbox', { name: '备注' })).toHaveValue('原备注')
  })

  it('从 IPv6 发布行保存 UDP 宿主端口规则', async () => {
    const user = userEvent.setup()
    let rules: FirewallRule[] = []
    const create = vi.fn<ElysianGateway['firewall']['create']>(async input => {
      const saved = { ...SEED_RULES[0]!, ...input, id: 'saved-udp', portTo: input.portTo ?? null }
      rules = [saved]
      return saved
    })
    await openFirewallPage(sessionGateway({ list: async () => rules, create, dockerPorts: async () => ({ inventory: 'ready',
      guard: { state: 'verified', kernelVerified: true },
      ports: [{ containerId: 'ctr', containerName: 'derper', hostIp: '::', hostPort: 13478, containerPort: 3478, protocol: 'udp' }],
    }) }))
    const table = screen.getByRole('table', { name: '端口规则表' })
    await user.click(await within(table).findByRole('button', { name: '为 13478/udp 配置规则' }))
    const dialog = await screen.findByRole('dialog', { name: '添加端口规则' })
    await user.click(within(dialog).getByRole('button', { name: '添加规则' }))
    expect(create).toHaveBeenCalledWith(expect.objectContaining({ port: 13478, protocol: 'udp', family: 'ipv6' }))
    const saved = await within(table).findByRole('checkbox', { name: '选择 udp 13478 (ipv6)' })
    expect(within(saved.closest<HTMLElement>('[role="row"]')!).getByText('derper')).toBeInTheDocument()
    await waitFor(() => expect(within(table).queryByRole('checkbox', { name: /^选择 udp 13478$/ })).not.toBeInTheDocument())
  })

  it('混合范围选择只删除一次双栈授权，保留端口映射及未选中的来源规则', async () => {
    vi.stubEnv('ELYSIAN_DOCKER', '1')
    const user = userEvent.setup()
    const rule = { ...SEED_RULES[0]!, id: 'allowed-v4', port: 12080 }
    const rule6 = { ...rule, id: 'allowed-v6', family: 'ipv6' as const }
    const range = { ...rule, id: 'range', port: 12000, portTo: 12100, source: '192.0.2.0/24', policy: 'deny' as const }
    let rules = [rule, rule6, range]
    const binding = { containerId: 'ctr', containerName: 'derper', hostIp: '0.0.0.0', hostPort: 12080, containerPort: 80, protocol: 'tcp' }
    const dockerPorts = vi.fn<ElysianGateway['firewall']['dockerPorts']>().mockResolvedValue({ inventory: 'ready',
      guard: { state: 'verified', kernelVerified: true }, ports: [binding, { ...binding, hostIp: '::' }, { ...binding, hostPort: 12081 }] })
    const remove = vi.fn(async () => { rules = [range] })
    await openFirewallPage(sessionGateway({ list: async () => rules, remove, dockerPorts }))
    const table = screen.getByRole('region', { name: '端口规则表' })
    await user.type(within(table).getByRole('searchbox'), '1208')
    await user.click(within(table).getByRole('checkbox', { name: /^选择 tcp 12080$/ }))
    await user.keyboard('{Shift>}')
    await user.click(await within(table).findByRole('checkbox', { name: '选择 tcp 12081' }))
    await user.keyboard('{/Shift}')
    expect(await within(table).findByText('已选 3 项')).toBeInTheDocument()
    await user.click(within(within(table).getByRole('group', { name: '多选操作' })).getByRole('button', { name: '删除' }))
    const confirm = await screen.findByRole('dialog', { name: '确认删除？' })
    expect(confirm).toHaveTextContent('容器和端口映射会继续运行')
    expect(confirm).toHaveTextContent('tcp 12081：跳过 · 没有独立规则可删除')
    await user.click(within(confirm).getByRole('button', { name: '确认删除' }))
    const result = await screen.findByRole('dialog', { name: '删除结果' })
    await user.click(within(result).getByRole('button', { name: '关闭' }))
    expect(remove.mock.calls).toEqual([['allowed-v4']])
    expect(dockerPorts).toHaveBeenCalledTimes(2)
    const remaining = within((await within(table).findByText('derper · ::')).closest<HTMLElement>('[role="row"]')!)
    expect(remaining.getByText('沿用防火墙')).toBeInTheDocument()
  })

  it('转发同步未确认时回读已经删除的规则并留下核对入口', async () => {
    const user = userEvent.setup()
    let rules = [{ ...SEED_RULES[0]!, id: 'saved', port: 7500 }]
    const ports = [{ containerId: 'ctr', containerName: 'frp', hostIp: '0.0.0.0', hostPort: 7500, containerPort: 7500, protocol: 'tcp' }]
    const dockerPorts = vi.fn<ElysianGateway['firewall']['dockerPorts']>()
      .mockResolvedValueOnce({ inventory: 'ready', ports, guard: { state: 'verified', kernelVerified: true } })
      .mockResolvedValue({ inventory: 'ready', ports, guard: { state: 'degraded', kernelVerified: false } })
    const remove = vi.fn(async () => { rules = []; throw new Error('Docker 防火墙同步未确认') })
    await openFirewallPage(sessionGateway({ list: async () => rules, remove, dockerPorts }))
    const table = screen.getByRole('table', { name: '端口规则表' })
    await user.click(within(table).getByRole('button', { name: '删除' }))
    const confirm = await screen.findByRole('dialog', { name: /确认删除端口规则/ })
    expect(confirm).toHaveAccessibleDescription(/容器和端口映射会继续运行/)
    await user.click(within(confirm).getByRole('button', { name: '确认删除' }))
    const alert = await screen.findByRole('alert')
    expect(alert).toHaveTextContent('删除结果未确认')
    expect(within(alert).getByRole('button', { name: '重新读取状态' })).toBeEnabled()
    expect(await within(table).findByText('策略待核验')).toBeInTheDocument()
    expect(within(table).getByText('frp · 0.0.0.0')).toBeInTheDocument()
    expect(screen.getByText('无法核验当前生效的 Docker 转发规则。')).toBeInTheDocument()
    expect(remove.mock.calls).toEqual([['saved']])
  })

  it('校验提示只留在表单，真实保存失败同时保留行内原因和消息', async () => {
    const user = userEvent.setup()
    const create = vi.fn().mockRejectedValue(new Error('防火墙暂不可写'))
    await openFirewallPage(sessionGateway({ create }))
    await user.click(screen.getByRole('button', { name: '添加端口规则' }))
    const dialog = await screen.findByRole('dialog', { name: '添加端口规则' })
    const previousCount = useMessageStore.getState().messages.length
    await user.click(within(dialog).getByRole('button', { name: '添加规则' }))
    expect(create).not.toHaveBeenCalled()
    expect(useMessageStore.getState().messages).toHaveLength(previousCount)
    await user.type(within(dialog).getByRole('textbox', { name: /^端口/ }), '3388')
    await user.click(within(dialog).getByRole('button', { name: '添加规则' }))
    expect(await within(dialog).findByRole('alert')).toHaveTextContent('保存失败：防火墙暂不可写')
    expect(within(dialog).getByRole('textbox', { name: /^端口/ })).toHaveValue('3388')
    expect(useMessageStore.getState().messages).toEqual(expect.arrayContaining([
      expect.objectContaining({ tone: 'danger', message: '保存失败：防火墙暂不可写' }),
    ]))
  })

  it('先展示 20 条，滚到底补足剩余行并保留前面数据', async () => {
    await openFirewallPage()
    const table = screen.getByRole('region', { name: '端口规则表' })
    expect(within(table).getAllByRole('row')).toHaveLength(FIREWALL_PAGE_SIZE + 1)
    expect(screen.queryByRole('navigation', { name: '分页' })).not.toBeInTheDocument()
    expect(within(table).queryByRole('button', { name: /显示更多/ })).not.toBeInTheDocument()
    await scrollTablesToEnd()
    expect(within(table).getAllByRole('row')).toHaveLength(SEED_RULE_COUNT + 1)
  })

  it('搜索按端口与备注过滤，无结果给空行提示', async () => {
    const user = userEvent.setup()
    await openFirewallPage()

    await user.type(screen.getByLabelText('搜索端口、来源或备注'), '2234')
    const table = screen.getByRole('region', { name: '端口规则表' })
    await waitFor(() => expect(within(table).getAllByRole('row')).toHaveLength(3)) // 表头 + v4/v6 两行

    await user.clear(screen.getByLabelText('搜索端口、来源或备注'))
    expect(screen.getByLabelText('搜索端口、来源或备注')).toHaveValue('')
    expect(screen.getByLabelText('搜索端口、来源或备注')).toHaveFocus()
    await waitFor(() => expect(within(table).getAllByRole('row')).toHaveLength(FIREWALL_PAGE_SIZE + 1))
    await user.type(screen.getByLabelText('搜索端口、来源或备注'), '不存在的规则')
    expect(await screen.findByText('没有结果')).toBeInTheDocument()
  })

  it('防火墙设置位于规则表之前，切换视图后保持挂载', async () => {
    const user = userEvent.setup()
    await openFirewallPage(sessionGateway({
      dockerPorts: async () => ({ inventory: 'ready', ports: [], guard: { state: 'verified', kernelVerified: true } }),
    }))
    const table = screen.getByRole('region', { name: '端口规则表' })
    const tabs = within(table).getByRole('tablist', { name: '规则类型' })
    const settings = screen.getByRole('region', { name: '防火墙设置' })
    expect(within(settings).queryByText('防火墙设置')).not.toBeInTheDocument()
    expect(settings.compareDocumentPosition(table) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
    expect(within(table).queryByRole('switch')).not.toBeInTheDocument()
    expect(within(settings).getAllByRole('switch')).toHaveLength(1)
    expect(within(settings).getByRole('switch', { name: '系统防火墙' })).toHaveAttribute('data-easyui', 'liquid-toggle')
    expect(within(settings).getByText('演示数据')).toBeInTheDocument()
    expect(within(settings).getByRole('group', { name: '入站 Ping' })).toHaveAttribute('data-easyui', 'pill-navigation')
    expect(screen.queryByRole('group', { name: '规则计数' })).not.toBeInTheDocument()
    expect(screen.queryByText('Docker 转发已核验')).not.toBeInTheDocument()
    expect(screen.queryByText('宿主转发状态不可核验')).not.toBeInTheDocument()
    await user.click(within(tabs).getByRole('tab', { name: 'IP 规则' }))
    expect(screen.getByRole('region', { name: '防火墙设置' })).toBe(settings)
  })

  it('入站 Ping 显示允许与拦截，关闭期间只保存策略，重新开启后生效', async () => {
    const user = userEvent.setup()
    const setToggles = vi.fn<ElysianGateway['firewall']['setToggles']>(async next => next)
    await openFirewallPage(sessionGateway({ setToggles }))
    const settings = within(screen.getByRole('region', { name: '防火墙设置' }))
    const firewall = settings.getByRole('switch', { name: '系统防火墙' })
    const allow = settings.getByRole('button', { name: '允许' })
    const block = settings.getByRole('button', { name: '拦截' })
    expect(settings.getByText('已开启')).toBeInTheDocument()
    expect(settings.queryByText('按已配置的规则过滤网络流量')).not.toBeInTheDocument()
    expect(block).toHaveAttribute('aria-pressed', 'true')
    expect(settings.queryByText(/来自外部的 Ping 请求/)).not.toBeInTheDocument()
    await user.click(block)
    expect(setToggles).not.toHaveBeenCalled()
    await user.keyboard('{ArrowLeft}')
    expect(allow).toHaveAttribute('aria-pressed', 'true')
    expect(settings.queryByText(/来自外部的 Ping 请求/)).not.toBeInTheDocument()
    expect(messageHistoryText('status')).toContain('已允许入站 Ping（mock，待接入真实执行）')
    await user.click(firewall)
    expect(firewall).toHaveAttribute('aria-checked', 'false')
    expect(settings.getByText('已关闭')).toBeInTheDocument()
    expect(allow).toHaveAttribute('aria-pressed', 'true')
    expect(settings.getByText('待生效')).toBeInTheDocument()
    await user.click(block)
    expect(setToggles).toHaveBeenLastCalledWith(expect.objectContaining({ firewallEnabled: false, pingBlocked: true }))
    expect(block).toHaveAttribute('aria-pressed', 'true')
    expect(settings.getByText('待生效')).toBeInTheDocument()
    expect(messageHistoryText('status')).toContain('已保存入站 Ping 策略「拦截」，开启防火墙后生效')
    await user.click(firewall)
    expect(settings.queryByText('待生效')).not.toBeInTheDocument()
    expect(block).toHaveAttribute('aria-pressed', 'true')
    expect(setToggles).toHaveBeenCalledTimes(4)
  })

  it('保存失败恢复原策略，并提供重新读取入口', async () => {
    const user = userEvent.setup()
    const setToggles = vi.fn().mockRejectedValue(new Error('拒绝保存'))
    await openFirewallPage(sessionGateway({ setToggles }))
    const settings = within(screen.getByRole('region', { name: '防火墙设置' }))
    await user.click(settings.getByRole('button', { name: '允许' }))
    expect(await screen.findByText('切换失败：拒绝保存')).toBeInTheDocument()
    expect(settings.getByRole('button', { name: '拦截' })).toHaveAttribute('aria-pressed', 'true')
    expect(settings.getByRole('button', { name: '允许' })).toHaveAttribute('aria-pressed', 'false')
    expect(screen.getByRole('button', { name: '重新读取状态' })).toBeEnabled()
    expect(setToggles).toHaveBeenCalledTimes(1)
  })

  it('保存时锁定开关和两个策略选项，确认前不宣告策略已生效', async () => {
    const user = userEvent.setup()
    let release: (() => void) | undefined
    const inflight = new Promise<void>((resolve) => { release = resolve })
    await openFirewallPage(sessionGateway({
      setToggles: async next => { await inflight; return next },
    }))
    const settings = within(screen.getByRole('region', { name: '防火墙设置' }))
    const firewall = settings.getByRole('switch', { name: '系统防火墙' })
    const ping = settings.getByRole('button', { name: '允许' })
    await user.click(ping)
    expect(settings.getByText('保存中…')).toBeInTheDocument()
    expect(settings.queryByText('已开启')).not.toBeInTheDocument()
    expect(firewall).toBeDisabled()
    expect(firewall).toHaveAttribute('aria-busy', 'true')
    expect(ping).toBeDisabled()
    expect(settings.getByRole('button', { name: '拦截' })).toBeDisabled()
    release?.()
    await waitFor(() => expect(ping).toBeEnabled())
    expect(firewall).toBeEnabled()
    expect(ping).toHaveAttribute('aria-pressed', 'true')
    expect(settings.getByText('已开启')).toBeInTheDocument()
  })

  it('添加端口规则：弹窗带演示标注，校验端口，创建后搜索可见并计入总数', async () => {
    const user = userEvent.setup()
    await openFirewallPage()

    await user.click(screen.getByRole('button', { name: '添加端口规则' }))
    const dialog = await screen.findByRole('dialog', { name: '添加端口规则' })
    expect(dialog.textContent).toContain('演示 · 待接入真实执行')

    // 空端口提交给行内错误，不发请求。label 文本带必填星号，用正则匹配。
    await user.click(within(dialog).getByRole('button', { name: '添加规则' }))
    expect(within(dialog).getByText(/端口需为 1-65535 的整数/)).toBeInTheDocument()

    await user.type(within(dialog).getByRole('textbox', { name: /^端口/ }), '8443')
    await user.type(within(dialog).getByLabelText('备注'), '演示入口')
    await user.click(within(dialog).getByRole('button', { name: '添加规则' }))

    expect(screen.queryByRole('dialog', { name: '添加端口规则' })).not.toBeInTheDocument()
    await user.type(screen.getByLabelText('搜索端口、来源或备注'), '8443')
    await waitFor(() => expect(within(screen.getByRole('table', { name: '端口规则表' })).getAllByRole('row')).toHaveLength(2))
    expect(messageHistoryText('status')).toContain(
      '端口规则 tcp 8443 已添加（mock，待接入真实执行）',
    )
  })

  it('修改规则：改策略为拒绝后行内呈现变化', async () => {
    const user = userEvent.setup()
    await openFirewallPage()

    // v4/v6 两行的可访问名都含 2234，取第一行（v4）。
    const row = screen.getAllByRole('row', { name: /2234/ })[0]!
    await user.click(within(row).getByRole('button', { name: '修改' }))
    const dialog = await screen.findByRole('dialog', { name: /修改端口规则/ })
    await user.click(within(dialog).getByRole('button', { name: '拒绝' }))
    await user.click(within(dialog).getByRole('button', { name: '保存修改' }))

    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    expect(screen.getAllByRole('row', { name: /2234/ })[0]).toHaveTextContent('拒绝')
  })

  it('删除规则需要确认：取消不删，确认后行消失并留 mock 通知', async () => {
    const user = userEvent.setup()
    await openFirewallPage()

    const row = screen.getAllByRole('row', { name: /2234/ })[0]!
    await user.click(within(row).getByRole('button', { name: '删除' }))
    const confirm = await screen.findByRole('dialog', { name: '确认删除端口规则「tcp 2234」？' })

    await user.click(within(confirm).getByRole('button', { name: '取消' }))
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    // 每个用例从原始种子独立开始；行数取表格的完整匹配数，不受分批挂载影响。
    expect(screen.getByRole('table', { name: '端口规则表' })).toHaveAttribute('aria-rowcount', String(SEED_RULE_COUNT + 1))

    await user.click(within(row).getByRole('button', { name: '删除' }))
    await user.click(
      within(await screen.findByRole('dialog', { name: '确认删除端口规则「tcp 2234」？' })).getByRole(
        'button',
        { name: '确认删除' },
      ),
    )
    await waitFor(() => expect(screen.getByRole('table', { name: '端口规则表' })).toHaveAttribute('aria-rowcount', String(SEED_RULE_COUNT)))
    expect(messageHistoryText('status')).toContain(
      '端口规则 tcp 2234 已删除（mock，待接入真实执行）',
    )
  })

  it('多选一次确认后逐项删除演示双栈行，面板保底规则在派发前跳过', async () => {
    const user = userEvent.setup()
    let rules = [
      { ...SEED_RULES[0]!, id: 'batch-v4' },
      { ...SEED_RULES[1]!, id: 'batch-v6' },
      { ...SEED_RULES[0]!, id: 'protected-panel', port: PANEL_PORT },
    ]
    const remove = vi.fn(async (id: string) => { rules = rules.filter(rule => rule.id !== id) })
    await openFirewallPage(sessionGateway({ list: async () => rules, remove }))
    const region = screen.getByRole('region', { name: '端口规则表' })
    await user.click(within(region).getByRole('checkbox', { name: '全选已加载的匹配行' }))
    const selectionActions = within(region).getByRole('group', { name: '多选操作' })
    expect(within(region).getByText('已选 3 项')).toBeInTheDocument()
    expect(within(selectionActions).queryByText('已选 3 项')).not.toBeInTheDocument()
    const removeButton = within(selectionActions).getByRole('button', { name: '删除' })
    expect(removeButton.querySelector('svg')).not.toBeNull()
    expect(within(selectionActions).getByRole('button', { name: '清除' }).querySelector('svg')).not.toBeNull()
    await user.click(removeButton)
    const confirm = await screen.findByRole('dialog', { name: '确认删除？' })
    expect(confirm).toHaveTextContent('将处理 2 项，跳过 1 项')
    expect(confirm).toHaveTextContent('面板入口保底规则不允许删除')
    expect(remove).not.toHaveBeenCalled()
    await user.click(within(confirm).getByRole('button', { name: '确认删除' }))
    const result = await screen.findByRole('dialog', { name: '删除结果' })
    await waitFor(() => expect(within(result).getByRole('button', { name: '关闭' })).toBeEnabled())
    expect(remove.mock.calls.map(call => call[0])).toEqual(['batch-v4', 'batch-v6'])
    expect(rules.map(rule => rule.id)).toEqual(['protected-panel'])
    expect(result).toHaveTextContent('跳过')
  })

  it('规则工具共用消息按钮高度并保留滑块和连续方向键切换', async () => {
    const user = userEvent.setup()
    await openFirewallPage()

    const table = screen.getByRole('region', { name: '端口规则表' })
    const controls = within(table).getByRole('group', { name: '规则操作' })
    const tabs = within(table).getByRole('tablist', { name: '规则类型' })
    const add = within(controls).getByRole('button', { name: '添加端口规则' })
    const refresh = within(controls).getByRole('button', { name: '同步规则' })
    const portTab = within(tabs).getByRole('tab', { name: '端口规则' })
    // jsdom 不计算容器查询或实际尺寸，验证共享令牌与对应控件的样式接缝。
    const css = readFileSync('src/components/easyui/data-table.css', 'utf8')
    expect(css).toContain('.easyui-data-table.firewall-data-table { --dt-control-height: var(--message-button-size, 2rem); }')
    expect(table).toHaveClass('firewall-data-table')
    expect(within(table).getByRole('searchbox').closest('.dt-toolbar-search')).not.toBeNull()
    expect(tabs.closest('.firewall-toolbar')).not.toBeNull()
    expect(portTab.querySelector('[data-easyui-indicator]')).not.toBeNull()
    // EasyUI 工具按钮沿用原来的不收缩、不拆标签约束。
    expect(add).toHaveClass('dt-create-button', 'shrink-0', 'whitespace-nowrap')
    expect(add.querySelector('.dt-create-icon')).not.toBeNull()
    expect(add).toHaveTextContent(/^添加规则$/)
    expect(tabs).toHaveAttribute('data-easyui', 'animated-tabs')
    // 下划线随页签横向移动，按钮按压缩放会带着它上下偏移。
    for (const tab of within(tabs).getAllByRole('tab')) {
      expect(tab).not.toHaveAttribute('data-press-button')
    }
    const panel = within(table).getByRole('tabpanel', { name: '端口规则' })
    expect(portTab).toHaveAttribute('aria-controls', panel.id)
    expect(panel).toContainElement(within(table).getByRole('table'))
    expect(within(controls).queryByRole('button', { name: '端口防扫描' })).not.toBeInTheDocument()
    expect(refresh).toHaveClass('dt-toolbar-control-icon')
    expect(refresh).toBeEnabled()
    expect(within(table).queryByText(/^\d+ 行$/)).not.toBeInTheDocument()

    await user.click(portTab)
    await user.keyboard('{ArrowRight}')
    const ipTab = within(tabs).getByRole('tab', { name: 'IP 规则' })
    expect(ipTab).toHaveFocus()
    expect(panel).toHaveAccessibleName('IP 规则')
    expect(ipTab.querySelector('[data-easyui-indicator]')).not.toBeNull()
    expect(portTab.querySelector('[data-easyui-indicator]')).toBeNull()
    expect(screen.getByRole('group', { name: '规则操作' })).toBe(controls)
    expect(screen.getByRole('tablist', { name: '规则类型' })).toBe(tabs)
    expect(screen.getByRole('button', { name: '添加 IP 规则' })).toHaveTextContent(/^添加规则$/)
    await user.keyboard('{ArrowRight}')
    expect(screen.getByRole('tab', { name: '端口转发' })).toHaveFocus()
    expect(screen.getByRole('tablist', { name: '规则类型' })).toBe(tabs)
    expect(screen.getByRole('button', { name: '添加端口转发' })).toHaveTextContent(/^添加规则$/)
    await user.keyboard('{Home}')
    expect(portTab).toHaveFocus()
    await user.keyboard('{End}')
    expect(panel).toHaveAccessibleName('端口转发')
  })

  it('多选只替换搜索和规则动作，常驻页签可以直接切换类型并清除旧选择', async () => {
    const user = userEvent.setup()
    await openFirewallPage()
    const table = screen.getByRole('region', { name: '端口规则表' })
    const tabs = within(table).getByRole('tablist', { name: '规则类型' })
    const ipTab = within(tabs).getByRole('tab', { name: 'IP 规则' })
    await user.click(within(table).getByRole('checkbox', { name: '全选已加载的匹配行' }))
    expect(await within(table).findByText(`已选 ${SEED_RULE_COUNT} 项`)).toBeInTheDocument()
    await waitFor(() => expect(within(table).queryByRole('searchbox')).not.toBeInTheDocument())
    expect(screen.getByRole('tablist', { name: '规则类型' })).toBe(tabs)
    expect(screen.getByRole('tab', { name: 'IP 规则' })).toBe(ipTab)
    expect(within(table).queryByRole('button', { name: '添加端口规则' })).not.toBeInTheDocument()

    await user.click(ipTab)
    const ipTable = await screen.findByRole('region', { name: 'IP 规则表' })
    expect(screen.getByRole('tablist', { name: '规则类型' })).toBe(tabs)
    expect(ipTab).toHaveAttribute('aria-selected', 'true')
    expect(await within(ipTable).findByRole('searchbox', { name: '搜索来源或备注' })).toHaveValue('')
    expect(within(ipTable).queryByText(/^已选 \d+ 项$/)).not.toBeInTheDocument()
    expect(within(ipTable).getByRole('button', { name: '添加 IP 规则' })).toBeEnabled()
    expect(within(ipTable).getByRole('checkbox', { name: '全选已加载的匹配行' })).toHaveAttribute('aria-checked', 'false')
  })

  it('清除多选恢复搜索焦点，页签元素保持不变', async () => {
    const user = userEvent.setup()
    await openFirewallPage()
    const table = screen.getByRole('region', { name: '端口规则表' })
    const tabs = within(table).getByRole('tablist', { name: '规则类型' })
    await user.click(within(table).getByRole('checkbox', { name: '全选已加载的匹配行' }))
    await user.click(await within(table).findByRole('button', { name: '清除' }))
    await waitFor(() => expect(within(table).getByRole('searchbox')).toHaveFocus())
    expect(screen.getByRole('tablist', { name: '规则类型' })).toBe(tabs)
    expect(within(table).getByRole('button', { name: '添加端口规则' })).toBeEnabled()
  })

  it('操作列只保留修改与删除，表单开启防扫描后双栈端口均显示盾牌与提示', async () => {
    const user = userEvent.setup()
    await openFirewallPage()
    const table = screen.getByRole('region', { name: '端口规则表' })
    expect(within(table).queryByRole('switch')).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '端口防扫描' })).not.toBeInTheDocument()
    const rows = within(table).getAllByRole('row', { name: /选择 tcp 2234/ })
    expect(within(rows[0]!).getAllByRole('button').map(button => button.getAttribute('aria-label'))).toEqual(['修改', '删除'])
    await user.click(within(rows[0]!).getByRole('button', { name: '修改' }))
    let dialog = await screen.findByRole('dialog', { name: '修改端口规则' })
    await user.click(within(dialog).getByRole('switch', { name: '防扫描' }))
    await user.click(within(dialog).getByRole('button', { name: '保存修改' }))
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument())
    expect(useFirewallStore.getState().scanProtection.config.ports).toContain(2234)
    expect(useFirewallStore.getState().scanProtection.config.ports).not.toContain(2233)
    const protectedRows = within(table).getAllByRole('row', { name: /选择 tcp 2234/ })
    for (const row of protectedRows) expect(within(row).getByRole('img', { name: '已开启防扫描' })).toBeInTheDocument()
    for (const row of within(table).getAllByRole('row', { name: /选择 tcp 2233/ })) {
      expect(within(row).queryByRole('img', { name: '已开启防扫描' })).not.toBeInTheDocument()
    }
    const shield = within(protectedRows[0]!).getByRole('img', { name: '已开启防扫描' })
    await user.hover(shield)
    expect(await screen.findByRole('tooltip')).toHaveTextContent('已开启防扫描')
    await user.unhover(shield)
    await user.click(within(within(table).getAllByRole('row', { name: /选择 tcp 2234/ })[1]!).getByRole('button', { name: '修改' }))
    dialog = await screen.findByRole('dialog', { name: '修改端口规则' })
    expect(within(dialog).getByRole('switch', { name: '防扫描' })).toHaveAttribute('aria-checked', 'true')
  })

  it('扫描读取失败仍保留规则，编辑表单里的防扫描开关禁用', async () => {
    await openFirewallPage(sessionGateway({ scanProtection: async () => { throw new Error('扫描读取失败') } }))
    const table = screen.getByRole('region', { name: '端口规则表' })
    expect(within(table).queryByRole('switch')).not.toBeInTheDocument()
    expect(within(table).queryByRole('img', { name: '已开启防扫描' })).not.toBeInTheDocument()
    expect(screen.getByText(/扫描读取失败/)).toBeInTheDocument()
    const user = userEvent.setup()
    await user.click(within(within(table).getAllByRole('row', { name: /选择 tcp 2234/ })[0]!).getByRole('button', { name: '修改' }))
    const dialog = await screen.findByRole('dialog', { name: '修改端口规则' })
    expect(within(dialog).getByRole('switch', { name: '防扫描' })).toBeDisabled()
  })

  it('同步规则：忙碌一拍后报从操作系统同步的 mock 通知', async () => {
    await openFirewallPage()
    const button = screen.getByRole('button', { name: '同步规则' })

    // 先渲染加载完再开假定时器：waitFor 依赖真实定时器，提前开会卡住页面等待。
    vi.useFakeTimers()
    try {
      fireEvent.click(button)
      expect(screen.getByRole('button', { name: '同步中…' })).toBeDisabled()

      await vi.advanceTimersByTimeAsync(800)
      const expected = SEED_RULES.length + SEED_IP_RULES.length + SEED_FORWARDS.length
      expect(messageHistoryText('status')).toContain(
        `已从操作系统同步防火墙规则，当前共 ${expected} 条（mock，待接入真实执行）`,
      )
      expect(screen.getByRole('button', { name: '同步规则' })).toBeEnabled()
    } finally {
      vi.useRealTimers()
    }
  })

  it('提供官方列排序与选择控件，原有备注完整值仍可读取', async () => {
    const user = userEvent.setup()
    await openFirewallPage()
    const region = screen.getByRole('region', { name: '端口规则表' })
    const headers = within(region).getAllByRole('columnheader')
    expect(headers.map(header => header.textContent)).toEqual(['', '端口', '协议', '使用状态', '策略', '方向', '来源', '备注', '时间', '操作'])
    expect(within(region).getAllByRole('checkbox')).toHaveLength(FIREWALL_PAGE_SIZE + 1)
    const notes = region.querySelectorAll('[title]')
    expect(Array.from(notes).some(note => note.getAttribute('title') === note.textContent)).toBe(true)
    const portHeader = headers[1]!
    await user.click(within(portHeader).getByRole('button'))
    expect(portHeader).toHaveAttribute('aria-sort', 'ascending')
    await user.click(within(portHeader).getByRole('button'))
    expect(portHeader).toHaveAttribute('aria-sort', 'descending')
  })

  it('加载失败给错误态与重试，数据集为空给空态', async () => {
    const user = userEvent.setup()
    let fail = true
    renderApp('/security', {
      gateway: sessionGateway({
        list: async () => {
          if (fail) throw new Error('演示连接失败')
          return []
        },
      }),
    })
    expect(await screen.findByText('防火墙数据加载失败')).toBeInTheDocument()
    expect(screen.queryByRole('region', { name: '防火墙设置' })).not.toBeInTheDocument()

    fail = false
    await user.click(screen.getByRole('button', { name: '重试' }))
    expect(await screen.findByText('没有结果')).toBeInTheDocument()
  })

  it('IP 规则视图：表格呈现种子数据，可新增一条', async () => {
    const user = userEvent.setup()
    await openFirewallPage()

    await user.click(screen.getByRole('tab', { name: 'IP 规则' }))
    const region = await screen.findByRole('region', { name: 'IP 规则表' })
    expect(within(region).getByText('185.220.101.7')).toBeInTheDocument()

    await user.click(screen.getByRole('button', { name: '添加 IP 规则' }))
    const dialog = await screen.findByRole('dialog', { name: '添加 IP 规则' })
    // 来源必填：直接提交给行内错误
    await user.click(within(dialog).getByRole('button', { name: '添加规则' }))
    expect(within(dialog).getByText(/来源必填/)).toBeInTheDocument()

    await user.type(within(dialog).getByLabelText(/来源/), '198.51.100.0/24')
    await user.type(within(dialog).getByLabelText('备注'), '压力测试段')
    await user.click(within(dialog).getByRole('button', { name: '添加规则' }))

    await waitFor(() => expect(within(region).getByText('198.51.100.0/24')).toBeInTheDocument())
    expect(messageHistoryText('status')).toContain(
      'IP 规则 198.51.100.0/24 已添加（mock，待接入真实执行）',
    )
  })

  it('端口转发视图：表格呈现种子转发，可新增一条并校验目标地址', async () => {
    const user = userEvent.setup()
    await openFirewallPage()

    await user.click(screen.getByRole('tab', { name: '端口转发' }))
    const region = await screen.findByRole('region', { name: '端口转发表' })
    expect(within(region).getByText(`${SEED_FORWARDS[0]!.targetHost}:${SEED_FORWARDS[0]!.targetPort}`)).toBeInTheDocument()

    await user.click(screen.getByRole('button', { name: '添加端口转发' }))
    const dialog = await screen.findByRole('dialog', { name: '添加端口转发' })

    await user.type(within(dialog).getByLabelText(/外部端口/), '9090')
    await user.type(within(dialog).getByLabelText(/目标地址/), 'not-an-ip')
    await user.type(within(dialog).getByLabelText(/目标端口/), '80')
    await user.click(within(dialog).getByRole('button', { name: '添加转发' }))
    expect(within(dialog).getByText('目标地址需为 IPv4（如 10.0.0.5）')).toBeInTheDocument()

    await user.clear(within(dialog).getByLabelText(/目标地址/))
    await user.type(within(dialog).getByLabelText(/目标地址/), '10.0.0.20')
    await user.click(within(dialog).getByRole('button', { name: '添加转发' }))

    await waitFor(() => expect(within(region).getByText('10.0.0.20:80')).toBeInTheDocument())
    expect(messageHistoryText('status')).toContain(
      '端口转发 tcp 9090 → 10.0.0.20:80 已添加（mock，待接入真实执行）',
    )
  })
})
