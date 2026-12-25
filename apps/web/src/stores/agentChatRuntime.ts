import { RUNTIME_RUN_STATUS_LABELS, type AgentChatOutput, type AgentChatTimelineSnapshot, type AgentMessage, type AgentMessageAttachment, type AgentSession } from '@elysian/contracts'
import type { AgentChatRun, AgentChatSession, AgentConversationAdapter } from '../contracts/agentChat'
import { AgentHttpError } from '../contracts/agentHttpError'
import { messageOf } from '../utils/errorMessage'

type RuntimeDisplay = {
  remoteSession: AgentSession | null
  messages: readonly AgentMessage[]
  /** 仅用于发送过程的即时回显，正式消息回读后移除，不写入公开历史或本地消息记录。 */
  outgoingMessage: { content: string; attachments: readonly AgentMessageAttachment[]; runId?: string } | null
  reasoning: Readonly<Record<string, string>>
  timelines: Readonly<Record<string, AgentChatTimelineSnapshot>>
  liveOutput: AgentChatOutput | null
  streamingRunId?: string
  confirmedReplyId?: string
  run: AgentChatRun | null
  recoveryChecks: number
  stopping: boolean
  refreshing: boolean
  syncErrorMessage?: string
}

type RuntimeActions = {
  beginRecoveryCheck(): () => void
  stop(api: AgentConversationAdapter): Promise<void>
  refresh(api: AgentConversationAdapter, signal?: AbortSignal, refreshRunIds?: readonly string[]): Promise<void>
  watchOutput(api: AgentConversationAdapter, runId: string, signal: AbortSignal): Promise<void>
}

export type AgentChatRuntimeState = RuntimeDisplay & RuntimeActions

type RuntimeContext = {
  get: () => AgentChatRuntimeState & { session: AgentChatSession | null }
  set: (state: Partial<RuntimeDisplay & { inputError: string | null }> | ((state: RuntimeDisplay) => Partial<RuntimeDisplay>)) => void
  current: () => AgentChatSession
  update: (patch: Partial<AgentChatSession>) => boolean
  reportInput: (message: string) => void
  captureLifetime: () => () => boolean
  acceptRun: (run: AgentChatRun) => void
  onMessagesUpdated: (messages: readonly AgentMessage[]) => void
  onSessionMissing: (api: AgentConversationAdapter, id: string) => Promise<void>
}

export const isChatRunActive = (run: AgentChatRun | null) => !!run && ['queued', 'running', 'waiting-input', 'waiting-approval', 'waiting-resource', 'waiting-task', 'waiting-recovery', 'waiting-model', 'waiting-storage', 'recovery-required'].includes(run.status)
export const isChatReplyActive = (run: AgentChatRun | null) => isChatRunActive(run) && run?.phase !== 'final-memory'
export function hasActiveChatRun({ run, remoteSession, confirmedReplyId }: Pick<RuntimeDisplay, 'run' | 'remoteSession' | 'confirmedReplyId'>) {
  const activeRunId = remoteSession?.activeRunId
  return Boolean(remoteSession?.activeWorkflowId ||
    activeRunId && activeRunId !== confirmedReplyId ||
    isChatRunActive(run) && run?.id !== confirmedReplyId)
}
export const chatRunFailure = (run: AgentChatRun | null) => run && !isChatRunActive(run) && run.status !== 'succeeded' && run.status !== 'cancelled' && !run.budgetStop
  ? `${RUNTIME_RUN_STATUS_LABELS[run.status]}${run.error ? `：${run.error.message}` : ''}`
  : null
const failureMessage = (error: unknown) => messageOf(error, '会话请求失败')

export function createAgentChatRuntime({ get, set, current, update, reportInput, captureLifetime, acceptRun, onMessagesUpdated, onSessionMissing }: RuntimeContext) {
  let remoteVersion = 0
  type Refresh = {
    api: AgentConversationAdapter
    localId: string
    remoteId: string
    signal?: AbortSignal
    promise: Promise<void>
    followUp?: Set<string>
    followSignal?: AbortSignal
  }
  let pending: Refresh | undefined
  const completedReasoning = new Set<string>()

  const removeReplacedMessage = (messages: readonly AgentMessage[], messageId: string) => {
    const replaced = messages.find(message => message.id === messageId || message.replacesMessageId === messageId)
    return replaced ? messages.filter(message => message.runId !== replaced.runId) : [...messages]
  }
  const setMessages = (messages: readonly AgentMessage[]) => {
    const ids = new Set(messages.map(message => message.runId))
    for (const id of completedReasoning) if (!ids.has(id)) completedReasoning.delete(id)
    set(state => ({ messages,
      outgoingMessage: messages.some(message => message.role === 'user' && message.runId === state.outgoingMessage?.runId) ? null : state.outgoingMessage,
      reasoning: Object.fromEntries(Object.entries(state.reasoning).filter(([id]) => ids.has(id))),
      timelines: Object.fromEntries(Object.entries(state.timelines).filter(([id]) => ids.has(id))),
      liveOutput: state.liveOutput && ids.has(state.liveOutput.runId) ? state.liveOutput : null }))
    onMessagesUpdated(messages)
  }

  const actions: RuntimeActions = {
    beginRecoveryCheck() {
      const lifetime = captureLifetime()
      const localId = get().session?.id
      set(state => ({ recoveryChecks: state.recoveryChecks + 1 }))
      return () => {
        if (lifetime() && get().session?.id === localId) set(state => ({ recoveryChecks: Math.max(0, state.recoveryChecks - 1) }))
      }
    },
    async stop(api) {
      const run = get().run
      if (!run || !isChatRunActive(run) || run.id === get().confirmedReplyId || get().stopping || run.cancelRequestedAt) return
      const localId = current().id
      const lifetime = captureLifetime()
      const valid = () => lifetime() && get().session?.id === localId && get().run?.id === run.id
      set({ stopping: true, inputError: null })
      try {
        const stopped = await api.cancelRun(run.id)
        if (valid()) { remoteVersion += 1; set({ run: stopped }) }
      } catch (error) { if (valid()) reportInput(failureMessage(error)) }
      finally {
        if (valid()) { await get().refresh(api, undefined, []); if (valid()) set({ stopping: false }) }
      }
    },
    async watchOutput(api, runId, signal) {
      const localId = current().id
      const lifetime = captureLifetime()
      const valid = () => lifetime() && !signal.aborted && get().session?.id === localId && get().run?.id === runId
      const disconnect = () => {
        if (lifetime() && get().session?.id === localId && get().streamingRunId === runId) set({ streamingRunId: undefined })
      }
      signal.addEventListener('abort', disconnect, { once: true })
      try {
        let lastStatus = get().run?.status
        await api.stream(runId, output => {
          const state = get()
          if (!valid() || output.runId !== runId || (output.timeline && output.timeline.runId !== runId) || !isChatRunActive(state.run)) return
          const succeeded = output.done && output.timeline?.done && output.timeline.status === 'succeeded'
          // REST 确认可能先到达；仍接受最终流式内容。
          if (state.confirmedReplyId === runId && !succeeded) return
          if (state.timelines[runId]?.done && !output.done) return
          const status = output.timeline?.status
          const stateChanged = status && status !== lastStatus
          if (status) lastStatus = status
          set(state => ({ streamingRunId: status === 'running' && !output.done ? runId : undefined, liveOutput: output, reasoning: { ...state.reasoning, [runId]: output.reasoning },
            ...(succeeded ? { confirmedReplyId: runId } : {}),
            ...(output.timeline ? { timelines: { ...state.timelines, [runId]: output.timeline } } : {}) }))
          if (stateChanged && !output.done) void get().refresh(api, signal, [])
        }, signal)
        if (valid()) {
          set({ streamingRunId: undefined })
          await get().refresh(api, signal, [])
        }
      } catch {
        if (valid()) set({ streamingRunId: undefined, syncErrorMessage: '实时连接暂时中断，正在重新连接；已接收的内容已保留。' })
      } finally {
        signal.removeEventListener('abort', disconnect)
      }
    },
    refresh(api, signal, refreshRunIds) {
      const session = current()
      if (!session.remote || signal?.aborted) return Promise.resolve()
      const localId = session.id, remoteId = session.remote.sessionId
      if (pending?.api === api && pending.localId === localId && pending.remoteId === remoteId && !pending.signal?.aborted) {
        // 指定回读（含空数组）要求读到操作后的事实。普通轮询只等待现有读取。
        if (refreshRunIds) {
          if (!pending.followUp) pending.followSignal = signal
          else if (!signal) pending.followSignal = undefined
          pending.followUp ??= new Set()
          for (const id of refreshRunIds) pending.followUp.add(id)
        }
        return pending.promise
      }
      const read: Refresh = { api, localId, remoteId, signal, promise: Promise.resolve() }
      pending = read
      read.promise = (async () => {
        let targets = refreshRunIds
        try {
          while (pending === read && !read.signal?.aborted) {
            await refreshOnce(api, read.signal, targets)
            if (!read.followUp || current().id !== localId || current().remote?.sessionId !== remoteId) break
            targets = [...read.followUp]
            read.signal = read.followSignal
            read.followUp = undefined
          }
        } finally {
          if (pending === read) pending = undefined
        }
      })()
      return read.promise
    },
  }

  async function refreshOnce(api: AgentConversationAdapter, signal?: AbortSignal, refreshRunIds?: readonly string[]) {
    const session = current()
    if (!session.remote) return
    const lifetime = captureLifetime()
    const version = ++remoteVersion
    const valid = () => lifetime() && !signal?.aborted && get().session?.id === session.id && version === remoteVersion
    set({ refreshing: true })
    let sessionMissing = false
    try {
      let remote = await api.getSession(session.remote.sessionId, signal).catch(error => {
        sessionMissing = error instanceof AgentHttpError && error.status === 404
        throw error
      })
      let taskId: string | undefined
      let latestRun: AgentChatRun | undefined
      let cursor = ''
      for (;;) {
        const page = await api.listTasks(remote.id, cursor, signal)
        if (!valid()) return
        taskId = page.items.find(task => task.kind === 'agent')?.id
        if (taskId || !page.hasMore) break
        if (page.nextCursor === cursor) throw new Error('会话任务分页未前进，请重新读取')
        cursor = page.nextCursor
      }
      if (taskId) {
        const task = await api.getTask(taskId, signal)
        if (!valid()) return
        if (task.kind !== 'agent' || task.sessionId !== remote.id) throw new Error('会话任务归属不一致，请重新读取')
        latestRun = task.latestRun
      }
      if (!valid()) return
      // 工作流的活动运行只用于显示忙碌，不成为聊天任务的续轮指针。
      update({ remote: { sessionId: remote.id, taskId, runId: latestRun?.id } })
      const runId = remote.activeRunId ?? latestRun?.id
      // 先读运行，再读消息；终态回执后的最终答复一定被读取。
      let run = runId ? latestRun?.id === runId ? latestRun : await api.getRun(runId, signal) : null
      if (!valid()) return
      if (remote.activeRunId && run && !isChatRunActive(run)) remote = await api.getSession(remote.id, signal)
      if (!valid()) return
      // 独立于分页消息与工具历史来确认可用性。
      if (run?.status === 'succeeded' && run.id === get().run?.id && !remote.activeRunId && !remote.activeWorkflowId) {
        set({ remoteSession: remote, confirmedReplyId: run.id })
      }
      let messages = [...get().messages]
      let after = messages.at(-1)?.seq ?? '0'
      for (;;) {
        const page = await api.messages(remote.id, after, signal)
        if (!valid()) return
        for (const message of page.items) {
          if (message.replacesMessageId) messages = removeReplacedMessage(messages, message.replacesMessageId)
          messages.push(message)
        }
        after = page.nextCursor
        if (!page.hasMore) break
      }
      if (!valid()) return
      if (run) messages = messages.map(message => message.runId === run.id && message.runStatus !== run.status ? { ...message, runStatus: run.status } : message)
      const previous = get().messages
      if (previous.length !== messages.length || messages.some((item, index) => item !== previous[index])) setMessages(messages)
      set({ remoteSession: remote, run, syncErrorMessage: undefined })
      // 从历史新打开的会话，以服务端模型初始化本地偏好。
      if (!current().modelId) update({ modelId: remote.modelProfileId })
      if (latestRun) acceptRun(latestRun)
      if (run) set({ run })
      // 只有成功读过终态的旧轮才跳过；生成中快照仍需补齐，以服务端快照替换而非累加。
      const runIds = [...new Set([...messages.map(message => message.runId), ...(run ? [run.id] : [])])]
      const readTimeline = async (id: string) => {
        if (id !== run?.id && !refreshRunIds?.includes(id) && !get().timelines[id]?.blockingRecovery?.length && completedReasoning.has(id)) return
        if (id === run?.id && isChatRunActive(run) && get().streamingRunId === id && !refreshRunIds?.includes(id)) return
        const before = get().timelines[id]
        const timeline = await api.timeline(id, signal)
        if (!valid()) return
        // 读取期间若有 SSE 到达，以更新的流式快照为准；终态稍后重新回读确认。
        if (get().timelines[id] !== before || (before?.done && !timeline.done)) return
        if (timeline.done) completedReasoning.add(id)
        const text = timeline.entries.flatMap(entry => entry.kind === 'reasoning' ? [entry.text] : []).join('\n\n')
        set(state => ({ reasoning: { ...state.reasoning, [id]: text }, timelines: { ...state.timelines, [id]: timeline } }))
      }
      for (let i = 0; i < runIds.length && valid(); i += 3) {
        const results = await Promise.allSettled(runIds.slice(i, i + 3).map(readTimeline))
        const failure = results.find(result => result.status === 'rejected')
        if (failure) throw failure.reason
      }
    } catch (error) {
      if (valid()) {
        if (sessionMissing) await onSessionMissing(api, session.remote.sessionId)
        else set({ syncErrorMessage: failureMessage(error) })
      }
    } finally {
      if (lifetime() && version === remoteVersion && get().session?.id === session.id) set({ refreshing: false })
    }
  }
  return {
    actions,
    setMessages,
    invalidateReads() { remoteVersion += 1; pending = undefined },
    clearTimelineCache() { completedReasoning.clear() },
  }
}
