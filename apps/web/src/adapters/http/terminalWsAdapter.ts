import type {
  HostTerminalFrame,
  HostTerminalHandlers,
  HostTerminalSessionInfo,
  TerminalAdapter,
  TerminalAttachInfo,
  TerminalSessionSummary,
} from '../../contracts/adapters'
import { hostTerminalCloseMessage } from '../../terminal/terminalCloseMessage'
import { captureAuthGeneration } from '../../utils/authGeneration'
import { readDomainErrorDetail } from './domainJson'
import { RequestTimeoutError, withRequestDeadline } from './requestDeadline'
import { fetchWithSession, reportUnauthorized } from './unauthorized'

export type TerminalSocket = {
  readonly readyState: number
  readonly bufferedAmount?: number
  binaryType?: string
  send(data: string | Uint8Array<ArrayBuffer>): void
  close(code?: number, reason?: string): void
  addEventListener(type: 'open', listener: () => void): void
  addEventListener(type: 'message', listener: (event: { data: unknown }) => void): void
  addEventListener(type: 'close', listener: (event: { code: number; reason: string }) => void): void
  addEventListener(type: 'error', listener: () => void): void
}
export type TerminalSocketFactory = (url: string) => TerminalSocket

/**
 * 终端协议 v3。升级后客户端发的第一帧是 open（新建）或 attach（接管现有会话）；
 * 服务端的第一个帧相应是 ready 或 attached，先于任何二进制输出。会话归面板持有，
 * 关闭一条连接只是离开：disconnect 与 cancel 都只关本条的接管连接，不结束会话。
 */
export const TERMINAL_PROTOCOL = 3
/** 新建本机会话与接管任意会话（本机或容器）共用的端点；在容器内新建走容器端点。 */
const WS_PATH = '/api/terminals/ws'
const STATUS_PATH = '/api/terminals/status'
const SESSIONS_PATH = '/api/terminals/sessions'
/** 会话 ID 只出现在 WS 首帧与这里的请求体里，不进 URL。 */
const KILL_PATH = '/api/terminals/sessions/kill'
const HANDSHAKE_TIMEOUT = 15_000

const MAX_CHUNK = 32 * 1024
const MAX_SEND_BUFFER = 1024 * 1024
/** 会话尺寸的合法范围，与 resize 帧一致。 */
const MAX_DIMENSION = 1000

type FirstFrame = { kind: 'open' } | { kind: 'attach'; session: string; offset: number }

type Connection = {
  socket: TerminalSocket
  handlers: HostTerminalHandlers
  first: FirstFrame
  generation: number
  opened: boolean
  settled: boolean
  id?: string
  /** attached 交代了前缀时暂存其字节数：这条连接上的下一个二进制消息整条是前缀，长度必须与之相等。 */
  prefixBytes?: number
  resolve(info: HostTerminalSessionInfo | TerminalAttachInfo): void
  reject(error: Error): void
  timer: ReturnType<typeof setTimeout>
}

type RawTerminalTransportOptions = {
  /** 新建会话的 WS 路径；容器端点按目标容器取路径。 */
  path: string | ((target?: string) => string)
  /** 新建连接升级失败时读取中文原因的端点。 */
  statusPath: string
  /** 新建连接在拿不到服务端原因时的中文错误。 */
  fallback: string
  /** 接管连接在拿不到服务端原因时的中文错误；接管统一走 /api/terminals/ws 与它的 /status。 */
  attachFallback?: string
  socketFactory?: TerminalSocketFactory
}

type RawTerminalTransport = {
  connect(handlers: HostTerminalHandlers, target?: string): Promise<HostTerminalSessionInfo>
  attach(sessionId: string, offset: number, handlers: HostTerminalHandlers): Promise<TerminalAttachInfo>
  sendInput(id: string, data: Uint8Array): Promise<void>
  resize(id: string, cols: number, rows: number): Promise<void>
  acknowledge(id: string, bytes: number): void
  claimInput(id: string): Promise<void>
  listSessions(): Promise<readonly TerminalSessionSummary[]>
  endSession(id: string): Promise<void>
  disconnect(id: string): Promise<void>
  cancelConnect(): void
  reset(): void
}

const isRecord = (value: unknown): value is Record<string, unknown> => value !== null && typeof value === 'object' && !Array.isArray(value)
const isInteger = (value: unknown): value is number => Number.isInteger(value)
/** 非负的安全整数：流偏移、字节数与连接数。 */
const isCount = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) >= 0
const isDimension = (value: unknown): value is number => isInteger(value) && value >= 1 && value <= MAX_DIMENSION

/**
 * ready／attached 的 session 与列表的一行共用的会话身份：只取契约里的字段。
 * 容器标识只跟容器会话走——本机会话即使多带了也不采用，界面上不会把它当作某个容器的会话。
 */
function parseSessionIdentity(value: unknown): HostTerminalSessionInfo | undefined {
  if (!isRecord(value) || typeof value.id !== 'string' || !value.id || typeof value.user !== 'string' || typeof value.hostLabel !== 'string') return undefined
  if (value.kind !== 'host' && value.kind !== 'container') return undefined
  if (value.containerId !== undefined && (typeof value.containerId !== 'string' || !value.containerId)) return undefined
  const base = { id: value.id, user: value.user, hostLabel: value.hostLabel }
  return value.kind === 'container' && typeof value.containerId === 'string'
    ? { ...base, kind: 'container', containerId: value.containerId }
    : { ...base, kind: value.kind }
}

/**
 * 服务端的第一个帧必须与本连接的方式对应：open 等 ready，attach 等 attached；其余一律无效。
 * attached 逐项校验——这些字段决定本地从哪里续传、是否重建屏幕、是否开启输入，
 * 对不上就不能结算。
 */
function parseFirstFrame(frame: Record<string, unknown>, first: FirstFrame): { info: HostTerminalSessionInfo | TerminalAttachInfo; prefixBytes: number } | undefined {
  if (first.kind === 'open') {
    if (frame.type !== 'ready' || frame.protocol !== TERMINAL_PROTOCOL) return undefined
    const info = parseSessionIdentity(frame.session)
    return info && { info, prefixBytes: 0 }
  }
  if (frame.type !== 'attached' || frame.protocol !== TERMINAL_PROTOCOL) return undefined
  const session = parseSessionIdentity(frame.session)
  // 接管到的必须是请求的那一条：别的会话的输出与输入不能挂在本会话名下。
  if (!session || session.id !== first.session) return undefined
  const { from, end, truncated, prefixBytes, cols, rows, attached, input, own } = frame
  if (!isCount(from) || !isCount(end) || !isCount(prefixBytes) || !isCount(attached) || from > end) return undefined
  if (!isDimension(cols) || !isDimension(rows)) return undefined
  if (typeof truncated !== 'boolean' || typeof input !== 'boolean' || typeof own !== 'boolean') return undefined
  // 非本次登录创建的会话随接管一律只读：说它持有输入权的回执与协议矛盾。
  if (!own && input) return undefined
  return { info: { ...session, from, end, truncated, prefixBytes, cols, rows, attached, input, own }, prefixBytes }
}

/** 首帧之后的服务端帧：形状不符的忽略，不关连接（它们不承载流数据，也不会让偏移记账错位）。 */
function parseFrame(frame: Record<string, unknown>): HostTerminalFrame | undefined {
  switch (frame.type) {
    case 'exit': return isInteger(frame.exitCode) ? { type: 'exit', exitCode: frame.exitCode } : undefined
    case 'resized': return isDimension(frame.cols) && isDimension(frame.rows) ? { type: 'resized', cols: frame.cols, rows: frame.rows } : undefined
    case 'peers': return isCount(frame.attached) ? { type: 'peers', attached: frame.attached } : undefined
    case 'control': return typeof frame.input === 'boolean' ? { type: 'control', input: frame.input } : undefined
    // pong 与未知类型：没有界面需要的事实。
    default: return undefined
  }
}

/**
 * 校验 GET /api/terminals/sessions 响应：外层 sessions 数组，逐行校验会话描述的字段，漂移抛中文错误。
 * own 缺失或不是布尔时整份列表无效——它决定会话是否默认只读，不能默认当作本次登录创建。
 */
export function parseTerminalSessionList(body: unknown): readonly TerminalSessionSummary[] {
  const invalid = () => new Error('终端会话列表响应无效')
  const sessions = isRecord(body) && Array.isArray(body.sessions) ? body.sessions : null
  if (!sessions) throw invalid()
  const rows: TerminalSessionSummary[] = []
  for (const item of sessions) {
    const identity = parseSessionIdentity(item)
    if (!identity || !isRecord(item)) throw invalid()
    const { createdAt, lastActivityAt, cols, rows: itemRows, attached, starting, own } = item
    if (!isCount(createdAt) || !isCount(lastActivityAt) || !isDimension(cols) || !isDimension(itemRows)) throw invalid()
    if (!isCount(attached) || typeof starting !== 'boolean' || typeof own !== 'boolean') throw invalid()
    rows.push({ ...identity, createdAt, lastActivityAt, cols, rows: itemRows, attached, starting, own })
  }
  return rows
}

/**
 * 终端 REST 出口，与握手失败读 /status 是同一套 fetchWithSession 加 reportUnauthorized：
 * 会话失效（401）经全局拦截走「清会话 → 跳 /login」的同一条路，旧登录代次的 401 只失败、不注销新登录。
 */
async function requestTerminal(path: string, init: RequestInit): Promise<Response> {
  let response: Response
  try {
    response = await withRequestDeadline(init, bounded => fetchWithSession(path, bounded))
  } catch (error) {
    // 时限错误自带中文原因（写请求超时的结果未确认）；其余网络错误不裸抛 TypeError。
    if (error instanceof RequestTimeoutError) throw error
    throw new Error('面板服务不可达')
  }
  if (reportUnauthorized(response)) throw new Error('登录状态已失效，请重新登录')
  return response
}

/** 失败原因只给原因本身：页面按「结束终端会话失败：{原因}」自行拼装。 */
async function failRequest(response: Response): Promise<never> {
  throw new Error(await readDomainErrorDetail(response) ?? String(response.status))
}

export function createRawTerminalTransport(options: RawTerminalTransportOptions): RawTerminalTransport {
  const connections = new Set<Connection>()
  const sessions = new Map<string, Connection>()
  const factory: TerminalSocketFactory = options.socketFactory ?? ((url: string) => {
    try { return new WebSocket(url) }
    catch { throw new Error('浏览器无法建立终端连接，请检查浏览器网络策略或更换浏览器重试') }
  })
  const fallbackOf = (connection: Connection) => connection.first.kind === 'attach' ? options.attachFallback ?? options.fallback : options.fallback
  const remove = (connection: Connection) => {
    clearTimeout(connection.timer)
    connections.delete(connection)
    // 只摘掉自己登记的那一条：同一会话的新旧连接交替时不能误删后来者的登记。
    if (connection.id && sessions.get(connection.id) === connection) sessions.delete(connection.id)
  }
  /** 只离开：先注销再关连接，关闭事件不再向运行侧投递，也不结束会话。 */
  function cancel(connection: Connection) {
    remove(connection)
    if (!connection.settled) {
      connection.settled = true
      connection.reject(new Error(fallbackOf(connection)))
    }
    connection.socket.close(1000)
  }
  async function connectError(statusPath: string, fallback: string): Promise<string> {
    try {
      const response = await fetchWithSession(statusPath)
      reportUnauthorized(response)
      const body: unknown = await response.json()
      if (isRecord(body) && typeof body.error === 'string') return body.error
    } catch { /* 不可达时用固定中文错误。 */ }
    return fallback
  }
  function requireSession(id: string): Connection {
    const connection = sessions.get(id)
    if (!connection || connection.socket.readyState !== 1 || connection.generation !== captureAuthGeneration()) {
      throw new Error(`终端会话不存在 ${id}`)
    }
    return connection
  }
  function send(connection: Connection, data: string | Uint8Array) {
    const bytes = typeof data === 'string' ? new TextEncoder().encode(data).byteLength : data.byteLength
    if ((connection.socket.bufferedAmount ?? 0) + bytes > MAX_SEND_BUFFER) {
      connection.socket.close(1008, '终端输入发送缓冲区已满')
      throw new Error('终端输入发送缓冲区已满')
    }
    connection.socket.send(typeof data === 'string' ? data : new Uint8Array(data))
  }
  const firstFrame = (first: FirstFrame) => first.kind === 'attach'
    ? { type: 'attach', session: first.session, offset: first.offset }
    : { type: 'open' }

  function open(first: FirstFrame, handlers: HostTerminalHandlers, target?: string): Promise<HostTerminalSessionInfo | TerminalAttachInfo> {
    const attach = first.kind === 'attach'
    const path = attach ? WS_PATH : typeof options.path === 'function' ? options.path(target) : options.path
    const statusPath = attach ? STATUS_PATH : options.statusPath
    const fallback = attach ? options.attachFallback ?? options.fallback : options.fallback
    const url = new URL(path, window.location.href)
    url.protocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:'
    url.searchParams.set('protocol', String(TERMINAL_PROTOCOL))
    const socket = factory(url.toString())
    socket.binaryType = 'arraybuffer'
    return new Promise((resolve, reject) => {
      const connection: Connection = {
        socket, handlers, first, generation: captureAuthGeneration(), opened: false, settled: false, resolve, reject,
        timer: setTimeout(() => cancel(connection), HANDSHAKE_TIMEOUT),
      }
      connections.add(connection)
      socket.addEventListener('open', () => {
        // 取消或登录代次变化之后才打开的连接不发首帧。
        if (!connections.has(connection) || connection.generation !== captureAuthGeneration()) { cancel(connection); return }
        // 首帧恰好一次：重复到达的 open 事件不再发。
        if (connection.opened) return
        connection.opened = true
        try { send(connection, JSON.stringify(firstFrame(first))) } catch { /* send 已关闭连接，由关闭事件统一结算。 */ }
      })
      socket.addEventListener('message', ({ data }) => {
        if (!connections.has(connection) || connection.generation !== captureAuthGeneration()) { cancel(connection); return }
        if (data instanceof ArrayBuffer || data instanceof Uint8Array) {
          // 首帧之前的二进制违反次序约束：此时无从得知它属于哪一段流。
          if (!connection.id) { socket.close(1008, '终端尚未就绪'); return }
          const bytes = data instanceof Uint8Array ? data : new Uint8Array(data)
          if (bytes.byteLength > MAX_CHUNK) { socket.close(1008, '终端输出帧超出上限'); return }
          if (connection.prefixBytes !== undefined) {
            const expected = connection.prefixBytes
            connection.prefixBytes = undefined
            // 全量重放的前缀是这条连接上的第一个二进制消息，整条等长；对不上则流偏移会错位。
            if (bytes.byteLength !== expected) { socket.close(1008, '终端重放前缀长度不符'); return }
          }
          if (bytes.byteLength) handlers.onFrame(connection.id, { type: 'output', data: bytes })
          return
        }
        if (typeof data !== 'string') { socket.close(1008, '终端消息格式无效'); return }
        let frame: Record<string, unknown>
        try { frame = JSON.parse(data) as Record<string, unknown> } catch { socket.close(1008, '终端消息格式无效'); return }
        if (!isRecord(frame)) { socket.close(1008, '终端消息格式无效'); return }
        if (!connection.id) {
          const settled = parseFirstFrame(frame, first)
          if (!settled) { cancel(connection); return }
          clearTimeout(connection.timer)
          // 同一会话在本传输件里只留一条连接：仍在的那条先关掉，输入与确认只走新连接。
          const previous = sessions.get(settled.info.id)
          if (previous && previous !== connection) cancel(previous)
          connection.id = settled.info.id
          if (settled.prefixBytes > 0) connection.prefixBytes = settled.prefixBytes
          connection.settled = true
          sessions.set(settled.info.id, connection)
          resolve(settled.info)
          return
        }
        const later = parseFrame(frame)
        if (later) handlers.onFrame(connection.id, later)
      })
      socket.addEventListener('close', ({ code, reason }) => {
        if (!connections.has(connection)) return
        remove(connection)
        if (!connection.settled) {
          connection.settled = true
          if (!connection.opened) void connectError(statusPath, fallback).then(message => reject(new Error(message)))
          else {
            // 结算前的关闭携带服务端关闭码：接管流程据此区分已结束（4004）、停止重试（1008）与可重试（1006/1011/4001）。
            const closeError: Error & { code?: number } = new Error(hostTerminalCloseMessage(code, reason, fallback))
            closeError.code = code
            reject(closeError)
          }
        } else if (connection.id) handlers.onClose(connection.id, { code, reason })
      })
      socket.addEventListener('error', () => { /* close 或连接超时统一结算。 */ })
    })
  }

  return {
    connect(handlers, target) { return open({ kind: 'open' }, handlers, target) as Promise<HostTerminalSessionInfo> },
    async attach(sessionId, offset, handlers) {
      if (typeof sessionId !== 'string' || !sessionId) throw new Error('终端会话标识无效')
      if (!isCount(offset)) throw new Error('终端接管偏移无效')
      // 同一会话在本传输件里只留一条连接：仍在的那条先关掉，输入与确认只走新连接。
      const live = sessions.get(sessionId)
      if (live) cancel(live)
      return open({ kind: 'attach', session: sessionId, offset }, handlers) as Promise<TerminalAttachInfo>
    },
    async sendInput(id: string, data: Uint8Array) {
      const connection = requireSession(id)
      for (let offset = 0; offset < data.byteLength; offset += MAX_CHUNK) send(connection, new Uint8Array(data.subarray(offset, offset + MAX_CHUNK)))
    },
    async resize(id: string, cols: number, rows: number) {
      if (!isDimension(cols) || !isDimension(rows)) return
      send(requireSession(id), JSON.stringify({ type: 'resize', cols, rows }))
    },
    acknowledge(id: string, bytes: number) {
      if (!Number.isSafeInteger(bytes) || bytes <= 0) return
      const connection = sessions.get(id)
      if (connection?.socket.readyState === 1 && connection.generation === captureAuthGeneration()) send(connection, JSON.stringify({ type: 'ack', bytes }))
    },
    /** 申请输入权只在这里发出：attach 与自动重新接管都不带抢占语义。 */
    async claimInput(id: string) { send(requireSession(id), JSON.stringify({ type: 'claim' })) },
    async listSessions() {
      const response = await requestTerminal(SESSIONS_PATH, { cache: 'no-store' })
      if (!response.ok) return failRequest(response)
      let body: unknown
      try { body = await response.json() } catch { throw new Error('终端会话列表响应无效') }
      return parseTerminalSessionList(body)
    },
    async endSession(id: string) {
      const response = await requestTerminal(KILL_PATH, {
        method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ session: id }),
      })
      // 404 是会话不存在或已结束：结束本就幂等，这与成功是同一个结果，不当作失败。
      if (response.status === 404 || response.ok) return
      return failRequest(response)
    },
    async disconnect(id: string) {
      const connection = sessions.get(id)
      if (!connection) throw new Error(`终端会话不存在 ${id}`)
      cancel(connection)
    },
    cancelConnect() { for (const connection of [...connections]) if (!connection.settled) cancel(connection) },
    reset() { for (const connection of [...connections]) cancel(connection) },
  }
}

export function createTerminalWsAdapter(socketFactory?: TerminalSocketFactory): TerminalAdapter & { reset(): void } {
  return {
    mode: 'pty',
    ...createRawTerminalTransport({
      path: WS_PATH, statusPath: STATUS_PATH, fallback: '连接本机终端失败', attachFallback: '终端连接中断', socketFactory,
    }),
  }
}
