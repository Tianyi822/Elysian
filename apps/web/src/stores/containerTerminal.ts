import type { ElysianGateway, HostTerminalCloseInfo, HostTerminalFrame, TerminalAttachInfo } from '../contracts/adapters'
import { hostTerminalCloseMessage } from '../terminal/terminalCloseMessage'
import { isTransientTerminalClose, TERMINAL_RECONNECT_DELAYS } from '../terminal/terminalReconnect'
import { deactivateRawTerminal, disposeRawTerminal, rawTerminalRuntime } from '../terminal/rawTerminalRuntime'
import { CONTAINER_TERMINAL_CLOSE_FALLBACK } from '../utils/containerCopy'
import { captureAuthGeneration } from '../utils/authGeneration'
import { messageOf } from '../utils/errorMessage'

/**
 * 容器终端窗口的会话状态（9.2）：窗口里的会话归面板持有，与终端页可各持一条接管连接。
 * 临时断线按已提交偏移续传原会话，窗口关闭只离开。
 */
export type ContainerTerminalStatus = 'connecting' | 'attaching' | 'connected' | 'reconnecting' | 'disconnected' | 'ended'

export type ContainerTerminalSession = {
  containerId: string
  sessionId: string
  openId?: string
  prompt?: string
  status: ContainerTerminalStatus
  /** 关闭、接管失败或进程退出的原因；窗口内 alert 展示。 */
  errorMessage?: string
  /** 结束请求失败的原因；显示「结束终端会话失败：{原因}」与重试，窗口保留。 */
  endError?: string
  /** 会话是否由本次登录创建；为假的会话只读接管，只能经确认后接管输入。 */
  own: boolean
  /** 本连接是否持有输入权。 */
  hasInput: boolean
  /** 已发送 claim、尚未收到 control 回执。 */
  claiming: boolean
  /** 当前接管连接数（peers 帧），大于 1 时显示多连接提示。 */
  attached: number
}

type TerminalDisplay = { terminal?: ContainerTerminalSession }

export type ContainerTerminalState = TerminalDisplay & {
  /** 容器页的「终端」按钮：先刷新会话列表，该容器恰有一条会话就接管（own 时 attached 后立即 claim），否则新建。 */
  openTerminal(gateway: ElysianGateway, containerId: string): Promise<void>
  /** 窗口标题栏的「另开一条」：绕过列表在同一容器直接新建。 */
  openAnotherTerminal(gateway: ElysianGateway, containerId: string): Promise<void>
  /** 窗口的「关闭」只离开：断开本连接，会话保留。 */
  closeTerminal(gateway: ElysianGateway): Promise<void>
  /** 窗口的「结束会话」（组件先弹与终端页相同的确认）：成功清空窗口，失败保留原因与重试。 */
  endTerminal(gateway: ElysianGateway): Promise<void>
  retryTerminal(gateway: ElysianGateway): Promise<void>
  /** 用户手势（点击、聚焦）：只对已连接、本次登录创建且未持有输入权的会话申请。 */
  requestClaim(gateway: ElysianGateway): void
  /** 非本次登录创建的会话经确认后的「接管输入」。 */
  claimForeign(gateway: ElysianGateway): void
  applyTerminalFrame(sessionId: string, frame: HostTerminalFrame): void
  handleTerminalClose(sessionId: string, info: HostTerminalCloseInfo): void
}

/** 结束与接管的超额失败映射为可操作文案（与终端页同一映射）。 */
function composeSessionFailure(message: string, foreignCount: number): string {
  if (message.includes('并发终端会话已达上限')) {
    const base = '并发终端会话已达上限（5），请先结束不再使用的会话'
    return foreignCount > 0 ? `${base}，其中 ${foreignCount} 条不是本次登录创建的` : base
  }
  if (message.includes('同时接管的连接数已达上限')) return '同时接管的连接数已达上限（8），请先在其他设备上离开这条会话'
  return message
}

let pendingTerminalSeq = 1

function nextPendingTerminalId(): string {
  const id = `pending-ctr-term-${pendingTerminalSeq}`
  pendingTerminalSeq += 1
  return id
}

export function createContainerTerminal(
  get: () => TerminalDisplay,
  set: (update: Partial<TerminalDisplay> | ((state: TerminalDisplay) => Partial<TerminalDisplay>)) => void,
) {
  let activeGateway: ElysianGateway | undefined
  let openInFlight: Promise<void> | undefined
  let reconnectTimer: ReturnType<typeof setTimeout> | undefined
  let connectionAttempt = 0

  function cancelReconnect() {
    clearTimeout(reconnectTimer)
    reconnectTimer = undefined
  }

  function detach(gateway: ElysianGateway | undefined, session: ContainerTerminalSession) {
    cancelReconnect()
    connectionAttempt++
    openInFlight = undefined
    if (session.status === 'connecting' || session.status === 'attaching' || session.status === 'reconnecting') {
      gateway?.containers.cancelTerminalConnect?.()
    }
    void gateway?.containers.disconnectTerminal(session.sessionId).catch(() => {})
  }

  function releaseTerminalSession(gateway: ElysianGateway | undefined, session: ContainerTerminalSession) {
    detach(gateway, session)
    disposeRawTerminal(`container:${session.sessionId}`)
  }

  function patch(changes: Partial<ContainerTerminalSession>) {
    set(state => state.terminal ? { terminal: { ...state.terminal, ...changes } } : {})
  }

  function handleTerminalClose(sessionId: string, info: HostTerminalCloseInfo): void {
    const session = get().terminal
    if (!session || session.sessionId !== sessionId || session.status !== 'connected') return
    cancelReconnect()
    deactivateRawTerminal(`container:${sessionId}`)
    const raw = info.reason || hostTerminalCloseMessage(info.code, info.reason, CONTAINER_TERMINAL_CLOSE_FALLBACK)
    const reason = composeSessionFailure(raw, session.own ? 0 : 1)
    if (info.code === 4004) { patch({ status: 'ended', errorMessage: reason }); return }
    if (activeGateway && isTransientTerminalClose(info.code)) {
      patch({ status: 'reconnecting', hasInput: false, claiming: false, errorMessage: reason })
      scheduleReconnect(activeGateway, session, 0)
      return
    }
    patch({ status: 'disconnected', hasInput: false, claiming: false, errorMessage: reason })
  }

  function scheduleReconnect(gateway: ElysianGateway, session: ContainerTerminalSession, attempt: number) {
    const generation = captureAuthGeneration()
    const current = () => generation === captureAuthGeneration()
      && get().terminal?.openId === session.openId && get().terminal?.status === 'reconnecting'
    reconnectTimer = setTimeout(async () => {
      reconnectTimer = undefined
      if (!current()) return
      const retry = await attachExisting(gateway, session.sessionId, session.openId, 'automatic')
      if (!retry || !current()) return
      if (attempt + 1 === TERMINAL_RECONNECT_DELAYS.length) {
        patch({ status: 'disconnected' })
      } else {
        scheduleReconnect(gateway, session, attempt + 1)
      }
    }, TERMINAL_RECONNECT_DELAYS[attempt])
  }

  function applyTerminalFrame(sessionId: string, frame: HostTerminalFrame): void {
    const session = get().terminal
    if (!session || session.sessionId !== sessionId || session.status !== 'connected') return
    const gateway = activeGateway
    if (frame.type === 'output') {
      if (gateway?.containers.terminalMode === 'pty') rawTerminalRuntime(`container:${sessionId}`).write(frame.data)
      return
    }
    if (frame.type === 'exit') {
      cancelReconnect()
      deactivateRawTerminal(`container:${sessionId}`)
      patch({ status: 'ended', errorMessage: `会话已退出（退出码 ${frame.exitCode}）` })
      return
    }
    if (frame.type === 'resized') {
      if (gateway?.containers.terminalMode === 'pty') rawTerminalRuntime(`container:${sessionId}`).applyRemoteSize(frame.cols, frame.rows)
      return
    }
    if (frame.type === 'peers') { patch({ attached: frame.attached }); return }
    if (frame.type === 'control') {
      patch({ hasInput: frame.input, claiming: false })
      if (gateway?.containers.terminalMode === 'pty') rawTerminalRuntime(`container:${sessionId}`).setInput(frame.input)
    }
  }

  function configureRuntime(gateway: ElysianGateway, sessionId: string, hasInput: boolean, replay?: TerminalAttachInfo, offset = 0) {
    if (gateway.containers.terminalMode !== 'pty') return
    const instance = rawTerminalRuntime(`container:${sessionId}`)
    if (replay) instance.applyRemoteSize(replay.cols, replay.rows)
    instance.configure({
      send: data => gateway.containers.sendTerminalInput(sessionId, data),
      resize: (cols, rows) => gateway.containers.resizeTerminal(sessionId, cols, rows),
      acknowledge: bytes => gateway.containers.acknowledgeTerminal(sessionId, bytes),
      onError: message => {
        void gateway.containers.disconnectTerminal(sessionId).catch(() => {})
        handleTerminalClose(sessionId, { code: 1006, reason: message })
      },
      requestInput: () => requestClaim(gateway),
    })
    if (replay) instance.beginReplay(replay.from, replay.end, replay.prefixBytes, replay.from !== offset, replay.truncated)
    instance.setInput(hasInput)
  }

  /** 用户手势（点击、聚焦）：只对已连接、本次登录创建且未持有输入权的会话申请。 */
  function requestClaim(gateway: ElysianGateway): void {
    activeGateway = gateway
    const session = get().terminal
    if (!session || session.status !== 'connected' || !session.own || session.hasInput || session.claiming) return
    const attempt = connectionAttempt
    patch({ claiming: true })
    void gateway.containers.claimTerminalInput(session.sessionId).catch(() => { if (attempt === connectionAttempt) patch({ claiming: false }) })
  }

  /** 非本次登录创建的会话经确认后的「接管输入」。 */
  function claimForeign(gateway: ElysianGateway): void {
    activeGateway = gateway
    const session = get().terminal
    if (!session || session.status !== 'connected' || session.own || session.hasInput || session.claiming) return
    const attempt = connectionAttempt
    patch({ claiming: true })
    void gateway.containers.claimTerminalInput(session.sessionId).catch(() => { if (attempt === connectionAttempt) patch({ claiming: false }) })
  }

  /** 结算前的帧先缓冲（不按会话 ID 过滤），绑定后按同一顺序应用。 */
  function earlyHandlers(current: () => boolean, accepted: () => boolean, earlyFrames: Array<{ id: string; frame: HostTerminalFrame }>, earlyClose: { value?: { id: string; info: HostTerminalCloseInfo } }) {
    return {
      onFrame(frameId: string, frame: HostTerminalFrame) {
        if (!current()) return
        if (accepted()) applyTerminalFrame(frameId, frame)
        else earlyFrames.push({ id: frameId, frame })
      },
      onClose(closeId: string, info: HostTerminalCloseInfo) {
        if (!current()) return
        if (accepted()) handleTerminalClose(closeId, info)
        else earlyClose.value = { id: closeId, info }
      },
    }
  }

  function trackAttempt(openId: string | undefined): () => boolean {
    const generation = captureAuthGeneration()
    const attempt = ++connectionAttempt
    return () => generation === captureAuthGeneration()
      && attempt === connectionAttempt && get().terminal?.openId === openId
  }

  async function attachExisting(gateway: ElysianGateway, sessionId: string, openId: string | undefined, kind: 'open' | 'manual' | 'automatic'): Promise<boolean> {
    const current = trackAttempt(openId)
    const earlyFrames: Array<{ id: string; frame: HostTerminalFrame }> = []
    const earlyClose: { value?: { id: string; info: HostTerminalCloseInfo } } = {}
    let accepted = false
    const isPty = gateway.containers.terminalMode === 'pty'
    const offset = isPty ? rawTerminalRuntime(`container:${sessionId}`).resumeOffset() : 0
    try {
      const info: TerminalAttachInfo = await gateway.containers.attachTerminal(sessionId, offset, earlyHandlers(current, () => accepted, earlyFrames, earlyClose))
      if (!current()) {
        if (get().terminal?.sessionId !== info.id) void gateway.containers.disconnectTerminal(info.id).catch(() => {})
        return false
      }
      configureRuntime(gateway, sessionId, info.input, info, offset)
      set(state => state.terminal && state.terminal.openId === openId ? { terminal: {
        ...state.terminal, sessionId: info.id, prompt: info.prompt, status: 'connected', own: info.own,
        hasInput: info.input, claiming: false, attached: info.attached, errorMessage: undefined, endError: undefined,
      } } : {})
      accepted = true
      // 打开窗口是明确的用户动作：本次登录创建的会话在 attached 之后立即拿走输入权。
      if (kind === 'open' && info.own && !info.input) {
        patch({ claiming: true })
        void gateway.containers.claimTerminalInput(info.id).catch(() => { if (current()) patch({ claiming: false }) })
      }
      for (const { frame } of earlyFrames.splice(0)) applyTerminalFrame(info.id, frame)
      if (earlyClose.value) handleTerminalClose(earlyClose.value.id, earlyClose.value.info)
    } catch (error) {
      if (!current()) return false
      // 服务端的关闭码随拒绝带回：4004 是会话已结束，立即转已结束（9.2）；1008 显示原因等待重开。
      const closeCode = (error as { code?: number }).code
      const raw = messageOf(error, '接管终端失败')
      const composed = composeSessionFailure(raw, get().terminal?.own ? 0 : 1)
      if (closeCode === 4004) { patch({ status: 'ended', errorMessage: raw }); return false }
      const retry = kind === 'automatic' && closeCode !== 1008
      patch({ status: retry ? 'reconnecting' : 'disconnected', errorMessage: composed === raw ? `接管终端失败：${raw}` : composed })
      return retry
    }
    return false
  }

  async function openNew(gateway: ElysianGateway, containerId: string, pendingId: string): Promise<void> {
    const current = trackAttempt(pendingId)
    const earlyFrames: Array<{ id: string; frame: HostTerminalFrame }> = []
    const earlyClose: { value?: { id: string; info: HostTerminalCloseInfo } } = {}
    let accepted = false
    try {
      const info = await gateway.containers.connectTerminal(containerId, earlyHandlers(current, () => accepted, earlyFrames, earlyClose))
      if (!current()) {
        void gateway.containers.disconnectTerminal(info.id).catch(() => {})
        return
      }
      configureRuntime(gateway, info.id, true)
      set(state => state.terminal?.openId === pendingId ? { terminal: {
        ...state.terminal, sessionId: info.id, prompt: info.prompt, status: 'connected', own: true,
        hasInput: true, claiming: false, attached: 1, errorMessage: undefined, endError: undefined,
      } } : {})
      accepted = true
      for (const { frame } of earlyFrames.splice(0)) applyTerminalFrame(info.id, frame)
      if (earlyClose.value) handleTerminalClose(earlyClose.value.id, earlyClose.value.info)
    } catch (error) {
      if (!current()) return
      set(state => state.terminal?.openId === pendingId ? { terminal: { ...state.terminal, status: 'disconnected', errorMessage: messageOf(error, '连接容器终端失败') } } : {})
    }
  }

  async function openSerial(gateway: ElysianGateway, containerId: string, mode: 'auto' | 'another'): Promise<void> {
    if (openInFlight) return openInFlight
    activeGateway = gateway
    const generation = captureAuthGeneration()
    const pendingId = nextPendingTerminalId()
    // 已有窗口先离开：会话保留，终端页仍可接管；先释放再置 pending，避免覆盖泄漏。
    const previous = get().terminal
    if (previous) releaseTerminalSession(gateway, previous)
    // 打开即置 pending 显示（connecting）：关闭、移除与登出在任何阶段都能释放并解除阻挡。
    set({ terminal: { containerId, sessionId: pendingId, openId: pendingId, prompt: '$ ', status: 'connecting', own: true, hasInput: false, claiming: false, attached: 0 } })
    const promise = (async () => {
      if (mode === 'auto') {
        // 先刷新会话列表：该容器恰有一条会话就接管，否则（无、多条或列表不可得）新建。
        let listed: Awaited<ReturnType<ElysianGateway['terminals']['listSessions']>> = []
        try { listed = await gateway.terminals.listSessions() } catch { listed = [] }
        if (generation !== captureAuthGeneration() || get().terminal?.openId !== pendingId) return
        const matches = listed.filter(row => row.kind === 'container' && row.containerId === containerId)
        if (matches.length === 1) {
          set(state => state.terminal?.openId === pendingId ? { terminal: {
            ...state.terminal, sessionId: matches[0]!.id, prompt: undefined, status: 'attaching',
            own: matches[0]!.own, hasInput: false, claiming: false, attached: matches[0]!.attached,
          } } : {})
          await attachExisting(gateway, matches[0]!.id, pendingId, 'open')
          return
        }
      }
      await openNew(gateway, containerId, pendingId)
    })()
    openInFlight = promise
    try { await promise } finally { if (openInFlight === promise) openInFlight = undefined }
  }

  return {
    state: {
      terminal: undefined,
      openTerminal: (gateway, containerId) => openSerial(gateway, containerId, 'auto'),
      openAnotherTerminal: (gateway, containerId) => openSerial(gateway, containerId, 'another'),
      closeTerminal: async gateway => {
        const session = get().terminal
        if (session) releaseTerminalSession(gateway, session)
        set({ terminal: undefined })
      },
      endTerminal: async gateway => {
        const session = get().terminal
        if (!session) return
        activeGateway = gateway
        if (session.status === 'ended' || session.sessionId.startsWith('pending-ctr-term-')) {
          releaseTerminalSession(gateway, session)
          set({ terminal: undefined })
          return
        }
        detach(gateway, session)
        deactivateRawTerminal(`container:${session.sessionId}`)
        patch({ status: 'disconnected', hasInput: false, claiming: false })
        try {
          await gateway.containers.endTerminal(session.sessionId)
          if (get().terminal?.openId !== session.openId || get().terminal?.sessionId !== session.sessionId) return
          disposeRawTerminal(`container:${session.sessionId}`)
          set({ terminal: undefined })
        } catch (error) {
          if (get().terminal?.openId !== session.openId || get().terminal?.sessionId !== session.sessionId) return
          patch({ endError: `结束终端会话失败：${messageOf(error, '结束终端会话失败')}`, status: 'disconnected' })
        }
      },
      retryTerminal: async gateway => {
        const session = get().terminal
        if (!session || session.status !== 'disconnected' || session.endError) return
        if (session.sessionId.startsWith('pending-ctr-term-')) {
          await openSerial(gateway, session.containerId, 'auto')
          return
        }
        activeGateway = gateway
        patch({ status: 'attaching', errorMessage: undefined })
        await attachExisting(gateway, session.sessionId, session.openId, 'manual')
      },
      requestClaim,
      claimForeign,
      applyTerminalFrame,
      handleTerminalClose,
    } as ContainerTerminalState,
    releaseTerminal: releaseTerminalSession,
  }
}
