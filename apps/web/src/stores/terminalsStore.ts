import { create } from 'zustand'
import { isDockerRuntime } from '../utils/isDockerRuntime'
import { hostTerminalCloseMessage } from '../terminal/terminalCloseMessage'
import { isTransientTerminalClose, TERMINAL_RECONNECT_DELAYS } from '../terminal/terminalReconnect'
import { deactivateRawTerminal, disposeRawTerminal, rawTerminalRuntime } from '../terminal/rawTerminalRuntime'
import { captureAuthGeneration } from '../utils/authGeneration'
import { useMessageStore } from './messageStore'
import type { ElysianGateway, HostTerminalCloseInfo, HostTerminalFrame, HostTerminalHandlers, HostTerminalSessionInfo, TerminalAttachInfo, TerminalSessionSummary } from '../contracts/adapters'
import { messageOf } from '../utils/errorMessage'

export function hostTerminalBanner(): string { return isDockerRuntime() ? '本机终端' : '演示终端 · 待接入真实执行' }
export function hostTerminalEmptyDescription(): string { return isDockerRuntime() ? '新建一条本机终端会话，命令在真实 Shell 中执行。' : '新建一条本机演示终端。命令在浏览器内求值。' }

/**
 * 每条会话标签的状态（9.2）：connecting 新建中、attaching 接管中、connected、
 * reconnecting 自动重新接管中、disconnected 已断开等待手动重试、ended 已结束（画面冻结、只可关闭）。
 */
export type HostTerminalStatus = 'connecting' | 'attaching' | 'connected' | 'reconnecting' | 'disconnected' | 'ended'

export type HostTerminalSession = HostTerminalSessionInfo & {
  status: HostTerminalStatus
  /** 关闭、接管失败或进程退出的原因；面板内 alert 展示。 */
  errorMessage?: string
  /** 结束请求失败的原因；显示「结束终端会话失败：{原因}」与重试，标签保留。 */
  endError?: string
  /** 会话是否由本次登录创建（3.1）；为假的会话默认只读，只能经确认后接管输入。 */
  own: boolean
  /** 本连接是否持有输入权。 */
  hasInput: boolean
  /** 已发送 claim、尚未收到 control 回执。 */
  claiming: boolean
  /** 当前接管连接数（peers 帧），大于 1 时显示多连接提示。 */
  attached: number
  /** 服务端会话进程是否尚未就绪（列表行的 starting）。 */
  starting: boolean
  /** 截断的全量重放结束在备用屏幕上：画面可能有洞，由用户决定是否重绘。 */
  needsRedraw: boolean
}

export type HostTerminalStatusText = '启动中' | '连接中' | '接管中' | '重连中' | '已断开' | '已结束'

export function tabLabel(session: Pick<HostTerminalSession, 'id' | 'user' | 'hostLabel'>, sessions: readonly Pick<HostTerminalSession, 'id' | 'user' | 'hostLabel'>[]): string {
  const base = `${session.user}@${session.hostLabel}`
  const same = sessions.filter(candidate => candidate.user === session.user && candidate.hostLabel === session.hostLabel)
  return same.length <= 1 ? base : `${base} ${same.findIndex(candidate => candidate.id === session.id) + 1}`
}

/** 标签文字：容器会话加「容器 」前缀，非本次登录创建的会话加「（非本次登录）」后缀（9.2、9.4）。 */
export function sessionTabLabel(session: HostTerminalSession, sessions: readonly HostTerminalSession[]): string {
  return `${session.kind === 'container' ? '容器 ' : ''}${tabLabel(session, sessions)}${session.own ? '' : '（非本次登录）'}`
}

/** 页首提示与批量结束统计的是仍在运行（未结束）的非本次登录会话。 */
export function foreignSessionCount(sessions: readonly HostTerminalSession[]): number {
  return sessions.filter(session => !session.own && session.status !== 'ended').length
}

/** 结束与接管的超额失败映射为可操作文案（9.4）；其余原因原样透传。 */
export function composeSessionFailure(message: string, foreignCount: number): string {
  if (message.includes('并发终端会话已达上限')) {
    const base = '并发终端会话已达上限（5），请先结束不再使用的会话'
    return foreignCount > 0 ? `${base}，其中 ${foreignCount} 条不是本次登录创建的` : base
  }
  if (message.includes('同时接管的连接数已达上限')) return '同时接管的连接数已达上限（8），请先在其他设备上离开这条会话'
  return message
}

const runtimeKey = (id: string) => `host:${id}`
const PENDING_ID_PREFIX = 'pending-'
let nextId = 1
let activeGateway: ElysianGateway | undefined
let revision = 0
const reconnectTimers = new Map<string, ReturnType<typeof setTimeout>>()
function cancelReconnect(id: string) {
  const timer = reconnectTimers.get(id)
  if (timer) { clearTimeout(timer); reconnectTimers.delete(id) }
}
function cancelAllReconnects() { for (const timer of reconnectTimers.values()) clearTimeout(timer); reconnectTimers.clear() }

/** 登录成功后的一次性提示（9.2）：取一次会话列表，存在非本次登录创建的会话就写一条；失败静默跳过。 */
export async function notifyLeftoverSessions(gateway: ElysianGateway): Promise<void> {
  const generation = captureAuthGeneration()
  try {
    const sessions = await gateway.terminals.listSessions()
    if (generation !== captureAuthGeneration()) return
    const count = sessions.filter(session => !session.own).length
    if (count > 0) {
      useMessageStore.getState().notify({
        tone: 'warning',
        message: `上一次登录留下了 ${count} 条终端会话，它们仍在运行。请到终端页核对；修改密码或在面板所在机器执行 ely resetpwd 会结束全部终端会话。`,
      })
    }
  } catch { /* 读取失败或终端片不可用时静默跳过，不影响登录。 */ }
}

function sessionInfoOf(info: HostTerminalSessionInfo | TerminalAttachInfo): HostTerminalSessionInfo {
  return { id: info.id, kind: info.kind, user: info.user, hostLabel: info.hostLabel, ...(info.containerId ? { containerId: info.containerId } : {}), ...(info.prompt ? { prompt: info.prompt } : {}) }
}

type State = {
  sessions: readonly HostTerminalSession[]
  activeId?: string
  /** 新建（open）在途。 */
  opening: boolean
  /** 会话列表读取在途。 */
  listing: boolean
  /** 「读取终端会话列表失败」：进页与静默刷新失败都落这里，已有标签保留。 */
  listError?: string
  hasUserDismissed: boolean
  seedGeneration: number
  /** 进页、窗口回到焦点、标签页重新可见、新建或结束会话之后、接管连接意外关闭之后调用。 */
  loadSessions(gateway: ElysianGateway): Promise<void>
  openSession(gateway: ElysianGateway): Promise<void>
  /** 程序性选中（进页默认选中、恢复选中）：不申请输入权。 */
  selectSession(id: string): void
  /** 用户点击标签切换：视为要操作该会话，非本次登录创建的会话不响应。 */
  selectAndClaim(gateway: ElysianGateway, id: string): void
  /** 用户手势（点击、用户聚焦、窗口回到前台）与本次登录会话的「接管输入」按钮。 */
  requestClaim(gateway: ElysianGateway, id: string): void
  /** 非本次登录创建的会话经确认后的「接管输入」。 */
  claimForeign(gateway: ElysianGateway, id: string): void
  /** 已断开后的手动重试：重新接管同一会话；从未打开成功的标签改为新建。 */
  retry(gateway: ElysianGateway, id: string): Promise<void>
  /** 关闭标签（确认后的动作）：endSession 成功才移除；ended 标签直接移除。 */
  closeSession(gateway: ElysianGateway, id: string): Promise<void>
  /** 「结束这些会话」：逐条结束仍在运行的非本次登录会话。 */
  endForeignSessions(gateway: ElysianGateway): Promise<void>
  markRedrawNeeded(id: string): void
  clearRedraw(id: string): void
  applyFrame(id: string, frame: HostTerminalFrame): void
  handleClose(id: string, info: HostTerminalCloseInfo): void
  resetLocal(): void
}

export const useTerminalsStore = create<State>((set, get) => {
  const stale = (operation: number, generation: number) => operation !== revision || generation !== captureAuthGeneration()

  function patch(id: string, changes: Partial<HostTerminalSession>) {
    set(state => ({ sessions: state.sessions.map(session => session.id === id ? { ...session, ...changes } : session) }))
  }

  function removeTab(id: string) {
    cancelReconnect(id)
    disposeRawTerminal(runtimeKey(id))
    set(state => {
      const sessions = state.sessions.filter(candidate => candidate.id !== id)
      return {
        sessions,
        activeId: state.activeId === id ? sessions.at(-1)?.id : state.activeId,
        hasUserDismissed: sessions.length === 0 ? true : state.hasUserDismissed,
        opening: state.opening && sessions.some(candidate => candidate.status === 'connecting'),
      }
    })
  }

  /** 结算前的帧先缓冲（不按 ID 过滤：open 的帧携带结算后才知晓的会话 ID），绑定后按同一顺序应用。 */
  function earlyHandlers(accepted: () => boolean, earlyFrames: Array<{ id: string; frame: HostTerminalFrame }>, earlyClose: { value?: { id: string; info: HostTerminalCloseInfo } }): HostTerminalHandlers {
    return {
      onFrame(frameId, frame) { if (accepted()) get().applyFrame(frameId, frame); else earlyFrames.push({ id: frameId, frame }) },
      onClose(closeId, info) { if (accepted()) get().handleClose(closeId, info); else earlyClose.value = { id: closeId, info } },
    }
  }

  function configureRuntime(gateway: ElysianGateway, id: string, hasInput: boolean, replay?: TerminalAttachInfo, offset = 0) {
    if (gateway.terminals.mode !== 'pty') return
    const instance = rawTerminalRuntime(runtimeKey(id))
    if (replay) instance.applyRemoteSize(replay.cols, replay.rows)
    instance.configure({
      send: data => gateway.terminals.sendInput(id, data),
      resize: (cols, rows) => gateway.terminals.resize(id, cols, rows),
      acknowledge: bytes => gateway.terminals.acknowledge(id, bytes),
      onError: errorMessage => {
        void gateway.terminals.disconnect(id).catch(() => {})
        get().handleClose(id, { code: 1006, reason: errorMessage })
      },
      requestInput: () => get().requestClaim(gateway, id),
      onRedrawNeeded: () => get().markRedrawNeeded(id),
    })
    if (replay) instance.beginReplay(replay.from, replay.end, replay.prefixBytes, replay.from !== offset, replay.truncated)
    instance.setInput(hasInput)
  }

  /** 接管现有会话：loadSessions 的补接、手动重试与自动重新接管共用。 */
  async function attachSession(gateway: ElysianGateway, id: string, options: { keepReconnecting?: boolean } = {}): Promise<void> {
    const generation = captureAuthGeneration()
    const operation = revision
    const earlyFrames: Array<{ id: string; frame: HostTerminalFrame }> = []
    const earlyClose: { value?: { id: string; info: HostTerminalCloseInfo } } = {}
    let accepted = false
    const isPty = gateway.terminals.mode === 'pty'
    const offset = isPty ? rawTerminalRuntime(runtimeKey(id)).resumeOffset() : 0
    try {
      const info = await gateway.terminals.attach(id, offset, earlyHandlers(() => accepted, earlyFrames, earlyClose))
      if (stale(operation, generation)) { void gateway.terminals.disconnect(info.id).catch(() => {}); return }
      const session = get().sessions.find(item => item.id === id)
      if (!session || session.status === 'ended') { void gateway.terminals.disconnect(info.id).catch(() => {}); return }
      configureRuntime(gateway, id, info.input, info, offset)
      patch(id, {
        ...sessionInfoOf(info), status: 'connected', own: info.own, hasInput: info.input, claiming: false,
        attached: info.attached, needsRedraw: false, errorMessage: undefined, endError: undefined,
      })
      accepted = true
      for (const { frame } of earlyFrames.splice(0)) get().applyFrame(id, frame)
      if (earlyClose.value) get().handleClose(earlyClose.value.id, earlyClose.value.info)
    } catch (error) {
      if (stale(operation, generation)) return
      const current = get().sessions.find(item => item.id === id)
      if (!current || current.status === 'ended') return
      cancelReconnect(id)
      // 服务端的关闭码随拒绝带回（terminalWsAdapter 结算前的 close）：以重新 attach 的结果为准。
      const closeCode = (error as { code?: number }).code
      const raw = messageOf(error, '接管终端失败')
      const composed = composeSessionFailure(raw, foreignSessionCount(get().sessions))
      const message = composed === raw ? `接管终端失败：${raw}` : composed
      if (closeCode === 4004) {
        // 会话已结束：无论手动重试还是自动重新接管，都立即转已结束（9.2）。
        patch(id, { status: 'ended', errorMessage: raw, endError: undefined })
        void get().loadSessions(activeGateway ?? gateway)
        return
      }
      if (closeCode === 1008) {
        // 登录撤销时页面闸门接管；协议违规与上限一律不自动重试，显示原因与「重试」。
        patch(id, { status: 'disconnected', errorMessage: composed })
        void get().loadSessions(activeGateway ?? gateway)
        return
      }
      if (options.keepReconnecting) {
        // 自动重新接管的中间失败：保持重连状态，只有最后一次失败才转已断开。
        patch(id, { errorMessage: message })
        return
      }
      patch(id, { status: 'disconnected', errorMessage: message })
      void get().loadSessions(activeGateway ?? gateway)
    }
  }

  /** 自动重新接管的单次尝试；失败排下一次，第六次仍失败转已断开。 */
  function scheduleReconnect(gateway: ElysianGateway, id: string, attempt: number) {
    const generation = captureAuthGeneration()
    const operation = revision
    const delay = TERMINAL_RECONNECT_DELAYS[attempt - 1]!
    const timer = setTimeout(() => {
      reconnectTimers.delete(id)
      void (async () => {
        const session = get().sessions.find(item => item.id === id)
        if (!session || session.status !== 'reconnecting' || stale(operation, generation)) return
        await attachSession(gateway, id, { keepReconnecting: true })
        const current = get().sessions.find(item => item.id === id)
        if (!current || current.status !== 'reconnecting') return
        if (attempt >= TERMINAL_RECONNECT_DELAYS.length) {
          patch(id, { status: 'disconnected', errorMessage: current.errorMessage ?? '接管终端失败：连接已中断' })
          cancelReconnect(id)
          if (activeGateway) void get().loadSessions(activeGateway)
          return
        }
        scheduleReconnect(gateway, id, attempt + 1)
      })()
    }, delay)
    reconnectTimers.set(id, timer)
  }

  /** 会话列表与本地标签的对账：元数据同步、补接缺失的会话、空列表自动新建。 */
  function reconcileList(gateway: ElysianGateway, listed: readonly TerminalSessionSummary[]) {
    const state = get()
    // 最近活动倒序；当前活动标签优先补接。
    const order = [...listed].sort((a, b) => b.lastActivityAt - a.lastActivityAt)
    if (state.activeId) {
      const index = order.findIndex(row => row.id === state.activeId)
      if (index > 0) order.unshift(...order.splice(index, 1))
    }
    let sessions = state.sessions
    sessions = sessions.map(session => {
      const row = listed.find(item => item.id === session.id)
      // 会话是否结束只由关闭码、exit 帧与显式结束决定；列表只是元数据来源。
      return row ? { ...session, kind: row.kind, user: row.user, hostLabel: row.hostLabel, containerId: row.containerId, attached: row.attached, starting: row.starting, own: row.own } : session
    })
    const missing = order.filter(row => !sessions.some(session => session.id === row.id))
    for (const row of missing) {
      sessions = [...sessions, {
        id: row.id, kind: row.kind, user: row.user, hostLabel: row.hostLabel, ...(row.containerId ? { containerId: row.containerId } : {}),
        status: 'attaching', own: row.own, hasInput: false, claiming: false, attached: row.attached, starting: row.starting, needsRedraw: false,
      }]
    }
    // 默认选中最近活动的一条；程序性选中不申请输入权。
    const preferred = order.map(row => row.id).find(id => sessions.some(session => session.id === id && session.status !== 'connecting')) ?? sessions[0]?.id
    const activeId = state.activeId && sessions.some(session => session.id === state.activeId) ? state.activeId : preferred
    set({ sessions, listError: undefined, activeId })
    for (const row of missing) void attachSession(gateway, row.id)
    // 空列表、本地没有任何标签且用户没有手动关过全部标签时，才沿用自动新建；
    // 已有标签（含刚打开、列表尚未反映出它会话）时不再新建，避免刷新回路。
    if (listed.length === 0 && sessions.length === 0 && !get().hasUserDismissed && !get().opening) {
      void get().openSession(gateway)
    }
  }

  return {
    sessions: [], opening: false, listing: false, hasUserDismissed: false, seedGeneration: 0,
    resetLocal() {
      revision++
      cancelAllReconnects()
      for (const session of get().sessions) {
        disposeRawTerminal(runtimeKey(session.id))
        if (session.status !== 'connecting' && session.status !== 'attaching') {
          void activeGateway?.terminals.disconnect(session.id).catch(() => {})
        }
      }
      activeGateway?.terminals.cancelConnect?.()
      set(state => ({ sessions: [], activeId: undefined, opening: false, listing: false, listError: undefined, hasUserDismissed: false, seedGeneration: state.seedGeneration + 1 }))
    },
    selectSession(id) { if (get().sessions.some(session => session.id === id)) set({ activeId: id }) },
    selectAndClaim(gateway, id) {
      activeGateway = gateway
      const session = get().sessions.find(candidate => candidate.id === id)
      if (!session) return
      set({ activeId: id })
      get().requestClaim(gateway, id)
    },
    requestClaim(gateway, id) {
      activeGateway = gateway
      const session = get().sessions.find(candidate => candidate.id === id)
      // 非本次登录创建的会话不响应点击、聚焦与切换标签这三类触发（9.2）。
      if (!session || session.status !== 'connected' || !session.own || session.hasInput || session.claiming) return
      patch(id, { claiming: true })
      void gateway.terminals.claimInput(id).catch(() => patch(id, { claiming: false }))
    },
    claimForeign(gateway, id) {
      activeGateway = gateway
      const session = get().sessions.find(candidate => candidate.id === id)
      if (!session || session.status !== 'connected' || session.own || session.hasInput || session.claiming) return
      patch(id, { claiming: true })
      void gateway.terminals.claimInput(id).catch(() => patch(id, { claiming: false }))
    },
    async loadSessions(gateway) {
      if (get().listing) return
      activeGateway = gateway
      const generation = captureAuthGeneration()
      const operation = revision
      set({ listing: true })
      try {
        const listed = await gateway.terminals.listSessions()
        if (stale(operation, generation)) return
        reconcileList(gateway, listed)
      } catch {
        if (stale(operation, generation)) return
        // 读取失败显示「读取终端会话列表失败」与重试，保留已有标签。
        set({ listError: '读取终端会话列表失败' })
      } finally {
        if (operation === revision) set(state => (state.listing ? { listing: false } : {}))
      }
    },
    async openSession(gateway) {
      if (get().opening) return
      activeGateway = gateway
      const pendingId = `pending-${nextId++}`
      const generation = captureAuthGeneration()
      const operation = revision
      set(state => ({
        opening: true, hasUserDismissed: false, activeId: pendingId,
        sessions: [...state.sessions, { id: pendingId, kind: 'host', user: 'ops', hostLabel: 'elysian-demo', status: 'connecting', own: true, hasInput: false, claiming: false, attached: 0, starting: false, needsRedraw: false }],
      }))
      const earlyFrames: Array<{ id: string; frame: HostTerminalFrame }> = []
      const earlyClose: { value?: { id: string; info: HostTerminalCloseInfo } } = {}
      let accepted = false
      try {
        const info = await gateway.terminals.connect(earlyHandlers(() => accepted, earlyFrames, earlyClose))
        if (operation !== revision || generation !== captureAuthGeneration() || !get().sessions.some(session => session.id === pendingId)) {
          void gateway.terminals.disconnect(info.id).catch(() => {}); return
        }
        configureRuntime(gateway, info.id, true)
        set(state => ({
          opening: false,
          activeId: state.activeId === pendingId ? info.id : state.activeId,
          sessions: state.sessions.map(session => session.id === pendingId ? {
            ...sessionInfoOf(info), status: 'connected', own: true, hasInput: true, claiming: false, attached: 1, starting: false, needsRedraw: false,
          } : session),
        }))
        accepted = true
        for (const { frame } of earlyFrames.splice(0)) get().applyFrame(info.id, frame)
        if (earlyClose.value) get().handleClose(earlyClose.value.id, earlyClose.value.info)
        // 本页新建会话之后静默刷新一次列表。
        void get().loadSessions(gateway)
      } catch (error) {
        if (operation !== revision || generation !== captureAuthGeneration() || !get().sessions.some(session => session.id === pendingId)) return
        const message = composeSessionFailure(messageOf(error, '连接本机终端失败'), foreignSessionCount(get().sessions))
        set(state => ({ opening: false, sessions: state.sessions.map(session => session.id === pendingId ? { ...session, status: 'disconnected', errorMessage: message } : session) }))
      }
    },
    async retry(gateway, id) {
      activeGateway = gateway
      const session = get().sessions.find(candidate => candidate.id === id)
      if (!session || session.status !== 'disconnected') return
      // 从未打开成功的标签重新新建一条，而不是接管那个占位 ID。
      if (id.startsWith(PENDING_ID_PREFIX)) {
        removeTab(id)
        await get().openSession(gateway)
        return
      }
      patch(id, { status: 'attaching', errorMessage: undefined, endError: undefined })
      await attachSession(gateway, id)
    },
    async closeSession(gateway, id) {
      activeGateway = gateway
      const session = get().sessions.find(candidate => candidate.id === id)
      if (!session) return
      // ended 标签点「关闭」直接移除，不再弹确认、不再调用 endSession。
      if (session.status === 'ended' || id.startsWith(PENDING_ID_PREFIX)) {
        if (session.status === 'connecting') gateway.terminals.cancelConnect?.()
        removeTab(id)
        return
      }
      cancelReconnect(id)
      void gateway.terminals.disconnect(id).catch(() => {})
      deactivateRawTerminal(runtimeKey(id))
      try {
        await gateway.terminals.endSession(id)
        if (!get().sessions.some(candidate => candidate.id === id)) return
        removeTab(id)
        // 结束会话之后静默刷新，让页首提示与标签保持与面板一致。
        void get().loadSessions(activeGateway ?? gateway)
      } catch (error) {
        // 结束请求失败时标签保留，显示「结束终端会话失败：{原因}」与重试。
        if (!get().sessions.some(candidate => candidate.id === id)) return
        patch(id, { endError: `结束终端会话失败：${messageOf(error, '结束终端会话失败')}`, status: 'disconnected' })
      }
    },
    async endForeignSessions(gateway) {
      activeGateway = gateway
      const targets = get().sessions.filter(session => !session.own && session.status !== 'ended')
      for (const session of targets) await get().closeSession(gateway, session.id)
      void get().loadSessions(activeGateway ?? gateway)
    },
    markRedrawNeeded(id) { patch(id, { needsRedraw: true }) },
    clearRedraw(id) { patch(id, { needsRedraw: false }) },
    applyFrame(id, frame) {
      const session = get().sessions.find(candidate => candidate.id === id)
      if (!session || session.status === 'ended') return
      if (frame.type === 'output') {
        if (activeGateway?.terminals.mode === 'pty') rawTerminalRuntime(runtimeKey(id)).write(frame.data)
        return
      }
      if (frame.type === 'exit') {
        cancelReconnect(id)
        patch(id, { status: 'ended', errorMessage: `会话已退出（退出码 ${frame.exitCode}）` })
        return
      }
      if (frame.type === 'resized') {
        if (activeGateway?.terminals.mode === 'pty') rawTerminalRuntime(runtimeKey(id)).applyRemoteSize(frame.cols, frame.rows)
        return
      }
      if (frame.type === 'peers') { patch(id, { attached: frame.attached }); return }
      if (frame.type === 'control') {
        patch(id, { hasInput: frame.input, claiming: false })
        if (activeGateway?.terminals.mode === 'pty') rawTerminalRuntime(runtimeKey(id)).setInput(frame.input)
      }
    },
    handleClose(id, info) {
      const gateway = activeGateway
      const session = get().sessions.find(candidate => candidate.id === id)
      if (!session) return
      cancelReconnect(id)
      deactivateRawTerminal(runtimeKey(id))
      if (session.status === 'ended') return
      const raw = info.reason || hostTerminalCloseMessage(info.code, info.reason)
      const reason = composeSessionFailure(raw, foreignSessionCount(get().sessions))
      if (info.code === 4004) { patch(id, { status: 'ended', errorMessage: reason }); return }
      if (isTransientTerminalClose(info.code)) {
        // 退出码未知、画面可恢复：自动重新接管，间隔 0.5、1、2、4、8、15 秒。
        if (session.status === 'connecting') {
          // 从未打开成功的标签没有可续传的会话，等待手动重试（重试＝重新新建）。
          patch(id, { status: 'disconnected', errorMessage: reason })
          return
        }
        patch(id, { status: 'reconnecting', errorMessage: undefined })
        if (gateway) {
          scheduleReconnect(gateway, id, 1)
          void get().loadSessions(gateway)
        }
        return
      }
      // 1008 一律不自动重试：登录会话被撤销时页面闸门接管，协议违规与上限显示原因与重试。
      patch(id, { status: 'disconnected', errorMessage: reason })
      if (gateway) void get().loadSessions(gateway)
    },
  }
})
