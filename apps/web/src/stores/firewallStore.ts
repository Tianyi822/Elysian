import { registerSessionCleanup } from './sessionCleanup'
import { securityActionFailure, securitySessionChanged, type SecurityActionResult } from './securityActionResult'
import { captureAuthGeneration } from '../utils/authGeneration'
import type {
  DockerFirewallInventory,
  DockerPublishedPort,
  FirewallAddressFamily,
  FirewallForwardInput,
  FirewallForwardRule,
  FirewallIpRule,
  FirewallIpRuleInput,
  FirewallRule,
  FirewallRuleInput,
  FirewallProtocol,
  FirewallScanConfig,
  FirewallScanProtection,
  FirewallToggles,
} from '@elysian/contracts'
import { create } from 'zustand'
import { hasUncertainOutcome } from '../adapters/http/requestDeadline'
import type { ElysianGateway } from '../contracts/adapters'
import { isDockerRuntime } from '../utils/isDockerRuntime'
import { demoNoticeSuffix, MOCK_ACTION_NOTE } from '../utils/demoNotice'
import { useMessageStore } from './messageStore'
import { messageOf } from '../utils/errorMessage'
import { createTabMemorySlice, type TabMemoryState } from './tabMemoryStore'

/** 每页行数与参照产品的默认值一致；演示数据约 27 条，正好跨两页。 */
export const FIREWALL_PAGE_SIZE = 20

/** Docker 真实模式下动作已真实执行 ufw，完成提示不再带演示标注；宿主机本地开发（内存演示）保留标注。 */
const REAL_ACTION_LABEL = demoNoticeSuffix(isDockerRuntime(), MOCK_ACTION_NOTE)

/** 防火墙面板的三类规则视图。 */
export type FirewallView = 'port' | 'ip' | 'forward'

type FirewallStatus = 'idle' | 'loading' | 'ready' | 'error'
type DockerRuleDraft = { port: number; protocol: FirewallProtocol; family: FirewallAddressFamily }
type DockerPortsState = {
  ports: readonly DockerPublishedPort[]
  guard?: DockerFirewallInventory['guard']
  checkedAt?: number
  loading: boolean
  error?: string
}

type FirewallState = TabMemoryState<FirewallView> & {
  status: FirewallStatus
  errorMessage: string | undefined
  operationError: string | undefined
  rules: readonly FirewallRule[]
  ipRules: readonly FirewallIpRule[]
  forwards: readonly FirewallForwardRule[]
  dockerPorts: DockerPortsState
  toggles: FirewallToggles
  /** 搜索按当前视图的端口/IP/目标与备注匹配；变化时回到第一页。 */
  search: string
  page: number
  /** 端口规则弹窗状态：editing 为 null 表示新建，非 null 表示在改这条规则。 */
  dialogRule: FirewallRule | 'new' | undefined
  dockerRuleDraft?: DockerRuleDraft
  /** IP 规则弹窗状态。 */
  dialogIpRule: FirewallIpRule | 'new' | undefined
  /** 端口转发弹窗状态。 */
  dialogForward: FirewallForwardRule | 'new' | undefined
  /** 待确认删除的规则（三类共用一个确认弹窗，按 kind 区分）。 */
  removeTarget: { kind: 'port' | 'ip' | 'forward'; id: string; label: string } | undefined
  /** 端口操作区与表单共用的防扫描事实。 */
  scanSaving: boolean
  scanStatus: 'idle' | 'loading' | 'ready' | 'error'
  scanError?: string
  scanProtection: FirewallScanProtection
  /** 同步规则的忙碌态。 */
  syncing: boolean
  saving: boolean
  /** 开关切换的忙碌态：进行中忽略后续切换，防止两笔 in-flight 交错把界面拉离系统真实状态。 */
  toggling: boolean
  unblockingIps: readonly string[]
  removingRuleIds: readonly string[]
  clearDisplay: () => void
  load: (gateway: ElysianGateway) => Promise<void>
  refreshDockerPorts: (gateway: ElysianGateway, options?: { afterWrite: boolean }) => Promise<void>
  /** 变更成功后的静默重拉：不动 status，面板不闪加载态。 */
  refreshLists: (gateway: ElysianGateway) => Promise<void>
  setSearch: (search: string) => void
  setPage: (page: number) => void
  toggle: (gateway: ElysianGateway, next: FirewallToggles) => Promise<void>
  openCreate: (draft?: DockerRuleDraft) => void
  openCreateIp: () => void
  openCreateForward: () => void
  openEdit: (rule: FirewallRule) => void
  openEditIp: (rule: FirewallIpRule) => void
  openEditForward: (rule: FirewallForwardRule) => void
  closeDialog: () => void
  openRemove: (target: { kind: 'port' | 'ip' | 'forward'; id: string; label: string }) => void
  closeRemove: () => void
  saveRule: (gateway: ElysianGateway, input: FirewallRuleInput, scanEnabled?: boolean, scanConfig?: Omit<FirewallScanConfig, 'ports'>) => Promise<boolean>
  saveIpRule: (gateway: ElysianGateway, input: FirewallIpRuleInput) => Promise<boolean>
  saveForward: (gateway: ElysianGateway, input: FirewallForwardInput) => Promise<boolean>
  removeRule: (gateway: ElysianGateway, kind: 'port' | 'ip' | 'forward', ruleId: string) => Promise<SecurityActionResult>
  refreshScan: (gateway: ElysianGateway) => Promise<void>
  unblockIp: (gateway: ElysianGateway, ip: string) => Promise<SecurityActionResult>
  setRuleScan: (gateway: ElysianGateway, ruleId: string, enabled: boolean, config?: Omit<FirewallScanConfig, 'ports'>) => Promise<boolean>
  syncFromSystem: (gateway: ElysianGateway) => Promise<void>
}

function notify(message: string, tone: 'success' | 'danger' = 'success'): void {
  useMessageStore.getState().notify({ message, tone })
}

async function readFirewall(gateway: ElysianGateway) {
  const [{ toggles, rules }, ipRules, forwards] = await Promise.all([
    gateway.firewall.overview(), gateway.firewall.listIpRules(), gateway.firewall.listForwards(),
  ])
  return { toggles, rules, ipRules, forwards }
}

function sameReadSnapshot(snapshot: Pick<FirewallState, 'rules' | 'ipRules' | 'forwards' | 'toggles'>, state: FirewallState): boolean {
  return snapshot.rules === state.rules && snapshot.ipRules === state.ipRules && snapshot.forwards === state.forwards && snapshot.toggles === state.toggles
}

export const useFirewallStore = create<FirewallState>((set, get, store) => {
  let pendingLoad: { gateway: ElysianGateway; auth: number; snapshot: Pick<FirewallState, 'rules' | 'ipRules' | 'forwards' | 'toggles'>; promise: Promise<void> } | undefined
  let actionAuth = captureAuthGeneration()
  let scanRevision = 0
  let pendingScan: { auth: number; gateway: ElysianGateway; promise: Promise<void> } | undefined
  let pendingDockerPorts: { auth: number; gateway: ElysianGateway; promise: Promise<void> } | undefined
  let dockerPortsOwner: ElysianGateway | undefined
  const syncActionGeneration = () => {
    const auth = captureAuthGeneration()
    if (auth !== actionAuth) {
      actionAuth = auth
      set({ removingRuleIds: [], unblockingIps: [], scanSaving: false, saving: false })
    }
    return auth
  }
  return ({
  status: 'idle',
  errorMessage: undefined,
  operationError: undefined,
  rules: [],
  ipRules: [],
  forwards: [],
  dockerPorts: { ports: [], loading: false },
  // 三类规则不共用搜索词和页码，与页签在同一次更新中复位。
  ...createTabMemorySlice<FirewallView>('port', (selection) => set({ ...selection, search: '', page: 1 })),
  toggles: { firewallEnabled: true, pingBlocked: true, defaultIncoming: 'deny', defaultOutgoing: 'allow' },
  search: '',
  page: 1,
  dialogRule: undefined,
  dockerRuleDraft: undefined,
  dialogIpRule: undefined,
  dialogForward: undefined,
  removeTarget: undefined,
  scanSaving: false,
  scanStatus: 'idle',
  scanError: undefined,
  scanProtection: {
    enabled: false,
    config: { ports: [], windowSeconds: 60, hitCount: 8, banSeconds: 3600 },
    stats: { totalBlockedIps: 0, totalFailedConnections: 0, currentBlockedIps: 0, currentFailedConnections: 0 },
    blocked: [],
  },
  syncing: false,
  saving: false,
  toggling: false,
  unblockingIps: [],
  removingRuleIds: [],

  clearDisplay() {
    actionAuth = captureAuthGeneration()
    pendingLoad = undefined
    pendingScan = undefined
    pendingDockerPorts = undefined
    dockerPortsOwner = undefined
    scanRevision += 1
    set({ ...store.getInitialState(), tab: get().tab })
  },

  load(gateway) {
    const auth = syncActionGeneration()
    if (pendingLoad?.gateway === gateway && pendingLoad.auth === auth && sameReadSnapshot(pendingLoad.snapshot, get())) return pendingLoad.promise
    const hadData = get().status === 'ready'
    const operation = { gateway, auth, snapshot: { rules: get().rules, ipRules: get().ipRules, forwards: get().forwards, toggles: get().toggles }, promise: Promise.resolve() }
    pendingLoad = operation
    const current = () => pendingLoad === operation && auth === captureAuthGeneration()
    set({ status: hadData ? 'ready' : 'loading', errorMessage: undefined })
    operation.promise = (async () => {
      try {
        const [data] = await Promise.all([readFirewall(gateway), get().refreshScan(gateway)])
        if (current() && sameReadSnapshot(operation.snapshot, get())) set({ status: 'ready', ...data, operationError: undefined, errorMessage: undefined })
      } catch (error) {
        if (current()) set({ status: hadData ? 'ready' : 'error', errorMessage: messageOf(error, '防火墙数据加载失败') })
      } finally { if (pendingLoad === operation) pendingLoad = undefined }
    })()
    return operation.promise
  },

  refreshDockerPorts(gateway, options) {
    const auth = captureAuthGeneration()
    if (!options?.afterWrite && pendingDockerPorts?.auth === auth && pendingDockerPorts.gateway === gateway) return pendingDockerPorts.promise
    const operation = { auth, gateway, promise: Promise.resolve() }
    pendingDockerPorts = operation
    if (dockerPortsOwner !== gateway) {
      dockerPortsOwner = gateway
      set({ dockerPorts: { ports: [], loading: true } })
    } else {
      set(state => ({ dockerPorts: { ...state.dockerPorts, loading: true } }))
    }
    const current = () => pendingDockerPorts === operation && auth === captureAuthGeneration()
    operation.promise = (async () => {
      try {
        const result = await gateway.firewall.dockerPorts()
        if (!current()) return
        if (result.inventory === 'ready') {
          set({ dockerPorts: { ports: result.ports, guard: result.guard, checkedAt: Date.now(), loading: false } })
        } else {
          set(state => ({ dockerPorts: { ...state.dockerPorts, guard: result.guard, loading: false, error: 'Docker Engine 当前不可用' } }))
        }
      } catch (error) {
        if (current()) set(state => ({
          dockerPorts: { ...state.dockerPorts, guard: undefined, loading: false, error: messageOf(error, '读取 Docker 发布端口失败') },
        }))
      } finally {
        if (pendingDockerPorts === operation) pendingDockerPorts = undefined
      }
    })()
    return operation.promise
  },

  // ufw 一条端口规则在系统里是 v4/v6 两行，而 create/update 的响应只带回首行；
  // 局部追加/替换会让列表落后于系统（看不见的行又让判重报错显得无中生有）。
  // 变更成功后以系统为唯一事实重拉；失败只报通知，列表保持原样。
  async refreshLists(gateway) {
    const auth = captureAuthGeneration()
    try {
      const [data] = await Promise.all([readFirewall(gateway), get().refreshScan(gateway)])
      if (auth !== captureAuthGeneration()) return
      set({ ...data, operationError: undefined })
    } catch (error) {
      if (auth !== captureAuthGeneration()) return
      const message = error instanceof Error ? `列表同步失败：${error.message}` : '列表同步失败'
      set({ operationError: message })
      notify(message, 'danger')
    }
  },

  setSearch(search) {
    set({ search, page: 1 })
  },

  setPage(page) {
    set({ page })
  },

  // 乐观更新：开关先翻再等 adapter 确认，失败回滚并报危险通知；忙碌中忽略后续切换。
  async toggle(gateway, next) {
    const auth = syncActionGeneration()
    const previous = get().toggles
    if (get().toggling) return
    set({ toggling: true, toggles: next, operationError: undefined })
    try {
      const confirmed = await gateway.firewall.setToggles(next)
      if (auth !== captureAuthGeneration()) return
      set({ toggles: confirmed, toggling: false })
      const pingPolicy = confirmed.pingBlocked ? '拦截' : '允许'
      const message = next.firewallEnabled !== previous.firewallEnabled
        ? `防火墙已${confirmed.firewallEnabled ? '开启' : '关闭'}`
        : confirmed.firewallEnabled ? `已${pingPolicy}入站 Ping`
          : `已保存入站 Ping 策略「${pingPolicy}」，开启防火墙后生效`
      notify(message + REAL_ACTION_LABEL)
      // 总开关会改写 UFW 状态并触发 Docker 转发同步，立刻回读发布端口与接管状态，避免沿用切换前的旧核验结果。
      if (confirmed.firewallEnabled !== previous.firewallEnabled) {
        await get().refreshDockerPorts(gateway, { afterWrite: true })
      }
    } catch (error) {
      if (auth !== captureAuthGeneration()) return
      const message = error instanceof Error ? `切换失败：${error.message}` : '切换失败'
      set({ toggles: previous, operationError: message })
      notify(message, 'danger')
      if (hasUncertainOutcome(error)) {
        try {
          const data = await readFirewall(gateway)
          if (auth === captureAuthGeneration()) set(data)
        } catch { /* 保留未确认提示，由用户重试读取。 */ }
      }
    } finally {
      if (auth === captureAuthGeneration()) set({ toggling: false })
    }
  },

  openCreate(dockerRuleDraft) {
    set({ dialogRule: 'new', dockerRuleDraft, operationError: undefined })
  },

  openCreateIp() {
    set({ dialogIpRule: 'new', operationError: undefined })
  },

  openCreateForward() {
    set({ dialogForward: 'new', operationError: undefined })
  },

  openEdit(rule) {
    set({ dialogRule: rule, dockerRuleDraft: undefined, operationError: undefined })
  },

  openEditIp(rule) {
    set({ dialogIpRule: rule, operationError: undefined })
  },

  openEditForward(rule) {
    set({ dialogForward: rule, operationError: undefined })
  },

  closeDialog() {
    set({ dialogRule: undefined, dockerRuleDraft: undefined, dialogIpRule: undefined, dialogForward: undefined })
  },

  openRemove(target) {
    set({ removeTarget: target })
  },

  closeRemove() {
    set({ removeTarget: undefined })
  },

  async saveRule(gateway, input, scanEnabled, scanConfig) {
    const editing = get().dialogRule
    const auth = syncActionGeneration()
    if (editing === undefined || get().saving || get().scanSaving) return false
    set({ saving: true, operationError: undefined })
    let saved: FirewallRule | undefined
    try {
      // 扫描设置失败后已保存的规则成为编辑目标；原样重试只重试扫描，不重复创建/改写规则。
      const unchanged = editing !== 'new' && editing.protocol === input.protocol && editing.port === input.port
        && editing.portTo === (input.portTo ?? null) && (isDockerRuntime() || editing.family === input.family) && editing.policy === input.policy
        && editing.direction === (input.direction ?? 'inbound') && editing.source === input.source && editing.note === input.note
      saved = unchanged ? editing : editing === 'new'
        ? await gateway.firewall.create(input) : await gateway.firewall.update(editing.id, input)
      if (auth !== captureAuthGeneration()) return false
      if (scanEnabled !== undefined) {
        set({ dialogRule: saved })
        const applied = await get().setRuleScan(gateway, saved.id, scanEnabled, scanConfig)
        if (auth !== captureAuthGeneration()) return false
        if (!applied) {
          const detail = get().scanError || '请刷新状态后重试'
          await get().refreshLists(gateway)
          if (auth !== captureAuthGeneration()) return false
          set({ operationError: `规则已保存，防扫描设置未完成：${detail}。可在此重试。` })
          return false
        }
      }
      set({ dialogRule: undefined, dockerRuleDraft: undefined })
      notify(`端口规则 ${saved.protocol} ${saved.port}${saved.portTo ? `:${saved.portTo}` : ''} 已${editing === 'new' ? '添加' : '修改'}${REAL_ACTION_LABEL}`)
      await get().refreshLists(gateway)
      return auth === captureAuthGeneration()
    } catch (error) {
      if (auth !== captureAuthGeneration()) return false
      const message = error instanceof Error ? `保存失败：${error.message}` : '保存失败'
      if (hasUncertainOutcome(error)) await get().refreshLists(gateway)
      if (auth !== captureAuthGeneration()) return false
      set({ operationError: message })
      notify(message, 'danger')
      return false
    } finally {
      if (auth === captureAuthGeneration()) set({ saving: false })
    }
  },

  async saveIpRule(gateway, input) {
    const auth = syncActionGeneration()
    const editing = get().dialogIpRule
    if (editing === undefined || get().saving) return false
    set({ saving: true, operationError: undefined })
    try {
      const saved = editing === 'new' ? await gateway.firewall.createIpRule(input) : await gateway.firewall.updateIpRule(editing.id, input)
      if (auth !== captureAuthGeneration()) return false
      set({ dialogIpRule: undefined, saving: false })
      notify(`IP 规则 ${saved.source} 已${editing === 'new' ? '添加' : '修改'}${REAL_ACTION_LABEL}`)
      await get().refreshLists(gateway)
      return auth === captureAuthGeneration()
    } catch (error) {
      if (auth !== captureAuthGeneration()) return false
      const message = error instanceof Error ? `保存失败：${error.message}` : '保存失败'
      set({ saving: false, operationError: message })
      notify(message, 'danger')
      return false
    }
  },

  async saveForward(gateway, input) {
    const auth = syncActionGeneration()
    const editing = get().dialogForward
    if (editing === undefined || get().saving) return false
    set({ saving: true, operationError: undefined })
    try {
      const saved = editing === 'new' ? await gateway.firewall.createForward(input) : await gateway.firewall.updateForward(editing.id, input)
      if (auth !== captureAuthGeneration()) return false
      set({ dialogForward: undefined, saving: false })
      notify(`端口转发 ${saved.protocol} ${saved.port} → ${saved.targetHost}:${saved.targetPort} 已${editing === 'new' ? '添加' : '修改'}${REAL_ACTION_LABEL}`)
      await get().refreshLists(gateway)
      return auth === captureAuthGeneration()
    } catch (error) {
      if (auth !== captureAuthGeneration()) return false
      const message = error instanceof Error ? `保存失败：${error.message}` : '保存失败'
      set({ saving: false, operationError: message })
      notify(message, 'danger')
      return false
    }
  },

  async removeRule(gateway, kind, ruleId) {
    const auth = syncActionGeneration()
    if (get().removingRuleIds.includes(ruleId)) return { status: 'failed', error: '该规则正在删除，请等待完成' }
    const state = get()
    // 通知里带上规则摘要，删除哪条一目了然。
    const label =
      kind === 'port'
        ? (() => {
            const rule = state.rules.find((item) => item.id === ruleId)
            return rule ? `端口规则 ${rule.protocol} ${rule.port}${rule.portTo ? `:${rule.portTo}` : ''}` : '端口规则'
          })()
        : kind === 'ip'
          ? (() => {
              const rule = state.ipRules.find((item) => item.id === ruleId)
              return rule ? `IP 规则 ${rule.source}` : 'IP 规则'
            })()
          : (() => {
              const rule = state.forwards.find((item) => item.id === ruleId)
              return rule ? `端口转发 ${rule.protocol} ${rule.port} → ${rule.targetHost}:${rule.targetPort}` : '端口转发'
            })()
    set((current) => ({ removingRuleIds: [...current.removingRuleIds, ruleId] }))
    const readBack = () => Promise.all([
      get().refreshLists(gateway),
      kind === 'port' ? get().refreshDockerPorts(gateway, { afterWrite: true }) : undefined,
    ])
    try {
      if (kind === 'port') {
        await gateway.firewall.remove(ruleId)
      } else if (kind === 'ip') {
        await gateway.firewall.removeIpRule(ruleId)
      } else {
        await gateway.firewall.removeForward(ruleId)
      }
      if (auth !== captureAuthGeneration()) return securitySessionChanged()
      // 删除同样按规范成对移除 v4/v6 双生行，重拉才能反映完整后果。
      await readBack()
      if (auth !== captureAuthGeneration()) return securitySessionChanged()
      notify(`${label} 已删除${REAL_ACTION_LABEL}`)
      return { status: 'succeeded' }
    } catch (error) {
      if (auth !== captureAuthGeneration()) return securitySessionChanged()
      const result = securityActionFailure(error, '删除失败')
      if (kind === 'port' && result.status === 'unknown') {
        await readBack()
        if (auth !== captureAuthGeneration()) return securitySessionChanged()
        const readError = get().operationError
        const message = `删除结果未确认：${result.error}。请核对当前规则和转发状态。`
        set({ operationError: readError ? `${message} ${readError}` : message })
        notify(message, 'danger')
      } else {
        notify(error instanceof Error ? `删除失败：${error.message}` : '删除失败', 'danger')
        if (hasUncertainOutcome(error)) await get().refreshLists(gateway)
      }
      return result
    } finally {
      if (auth === captureAuthGeneration()) set(current => ({ removingRuleIds: current.removingRuleIds.filter(id => id !== ruleId) }))
    }
  },

  async refreshScan(gateway) {
    const auth = syncActionGeneration()
    if (get().scanSaving) return
    if (pendingScan?.auth === auth && pendingScan.gateway === gateway) return pendingScan.promise
    const revision = ++scanRevision
    const operation = { auth, gateway, promise: Promise.resolve() }
    pendingScan = operation
    set({ scanStatus: get().scanStatus === 'ready' ? 'ready' : 'loading' })
    operation.promise = (async () => {
      try {
        const scanProtection = await gateway.firewall.scanProtection()
        if (auth === captureAuthGeneration() && revision === scanRevision) set({ scanProtection, scanStatus: 'ready', scanError: undefined })
      } catch (error) {
        if (auth !== captureAuthGeneration() || revision !== scanRevision) return
        set({ scanStatus: 'error', scanError: messageOf(error, '读取防扫描状态失败') })
      } finally { if (pendingScan === operation) pendingScan = undefined }
    })()
    return operation.promise
  },

  async setRuleScan(gateway, ruleId, enabled, config) {
    const auth = syncActionGeneration()
    if (get().scanSaving) return false
    ++scanRevision
    pendingScan = undefined
    set({ scanSaving: true, scanError: undefined })
    let savingConfig = false
    try {
      let scanProtection = await gateway.firewall.setRuleScanProtection(ruleId, enabled)
      if (auth !== captureAuthGeneration()) return false
      set({ scanProtection, scanStatus: 'ready', scanError: undefined })
      if (enabled && config && (config.windowSeconds !== scanProtection.config.windowSeconds
        || config.hitCount !== scanProtection.config.hitCount || config.banSeconds !== scanProtection.config.banSeconds)) {
        savingConfig = true
        // 使用端口启停回执里的最新列表，保留其他已保护端口；阈值沿用现有共享配置接口。
        scanProtection = await gateway.firewall.setScanConfig({ ...config, ports: scanProtection.config.ports })
        if (auth !== captureAuthGeneration()) return false
        set({ scanProtection, scanStatus: 'ready', scanError: undefined })
      }
      return true
    } catch (error) {
      if (auth !== captureAuthGeneration()) return false
      const detail = messageOf(error, '防扫描设置失败')
      const message = savingConfig ? `防扫描配置保存失败：${detail}` : detail
      // 所有失败均回读事实，尤其写超时不能把旧快照当成已回滚，也不自动重投。
      set({ scanSaving: false, scanStatus: 'loading' })
      await get().refreshScan(gateway)
      if (auth !== captureAuthGeneration()) return false
      set({ scanError: message })
      notify(`防扫描设置失败：${message}`, 'danger')
      return false
    } finally {
      if (auth === captureAuthGeneration()) set({ scanSaving: false })
    }
  },

  async unblockIp(gateway, ip) {
    const auth = syncActionGeneration()
    if (get().unblockingIps.includes(ip)) return { status: 'failed', error: '该 IP 正在解封，请等待完成' }
    set(state => ({ unblockingIps: [...state.unblockingIps, ip] }))
    try {
      const next = await gateway.firewall.unblockIp(ip)
      if (auth !== captureAuthGeneration()) return securitySessionChanged()
      set(state => ({ scanProtection: next, unblockingIps: state.unblockingIps.filter(item => item !== ip) }))
      notify(`已解封 IP ${ip}${REAL_ACTION_LABEL}`)
      return { status: 'succeeded' }
    } catch (error) {
      if (auth !== captureAuthGeneration()) return securitySessionChanged()
      set(state => ({ unblockingIps: state.unblockingIps.filter(item => item !== ip) }))
      notify(error instanceof Error ? `解封失败：${error.message}` : '解封失败', 'danger')
      if (hasUncertainOutcome(error)) await get().refreshScan(gateway)
      return securityActionFailure(error, '解封失败')
    }
  },

  async syncFromSystem(gateway) {
    if (get().syncing) return
    const auth = syncActionGeneration()
    set({ syncing: true })
    try {
      await gateway.firewall.syncFromSystem()
      if (auth !== captureAuthGeneration()) return
      // 同步后重拉三类列表，让系统侧（含命令行手敲）的规则进面板。
      const [data] = await Promise.all([readFirewall(gateway), get().refreshScan(gateway)])
      if (auth !== captureAuthGeneration()) return
      set({ ...data, status: 'ready', errorMessage: undefined, operationError: undefined })
      notify(`已从操作系统同步防火墙规则，当前共 ${get().rules.length + get().ipRules.length + get().forwards.length} 条${REAL_ACTION_LABEL}`)
    } catch (error) {
      if (auth !== captureAuthGeneration()) return
      const message = error instanceof Error ? `同步失败：${error.message}` : '同步失败'
      set({ operationError: message })
      notify(message, 'danger')
    } finally {
      if (auth === captureAuthGeneration()) set({ syncing: false })
    }
  },
})
})

registerSessionCleanup({ id: 'firewallStore', clear: () => useFirewallStore.getState().clearDisplay() })
