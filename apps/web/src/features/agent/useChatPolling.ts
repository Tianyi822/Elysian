import { useShallow } from 'zustand/react/shallow'
import { useEffect, useMemo, useRef } from 'react'
import type { AgentConversationAdapter } from '../../contracts/agentChat'
import { isChatRunActive, useAgentChatStore } from '../../stores/agentChatStore'
import { useSilentPolling } from '../../components/useSilentPolling'
import { subscribeWhileVisible } from '../../adapters/subscribeWhileVisible'

type ChatState = ReturnType<typeof useAgentChatStore.getState>

export function useChatDirectoryPolling(api: AgentConversationAdapter, loadSessions: ChatState['loadSessions'], expanded: boolean) {
  const opening = useRef(false)
  useEffect(() => { opening.current = expanded }, [expanded, api])
  useSilentPolling(async () => {
    const state = useAgentChatStore.getState()
    const initial = opening.current
    opening.current = false
    if (state.listStatus !== 'loading' && (initial || state.sessions.some(row => row.activeRunId || row.activeWorkflowId) || state.localSessions.some(row => row.pending))) {
      await loadSessions(api, { silent: true })
    }
  }, { intervalMs: 5000, enabled: api.available && expanded, immediate: true, scope: api })
}

function readPolicy(state: ChatState, id: string | undefined, busy: boolean) {
  const run = state.run
  const timeline = id ? state.timelines[id] : undefined
  const ready = !!id && run?.id === id && !busy && !state.remoteSession?.activeWorkflowId && !state.syncErrorMessage
    && !state.session?.pending && !state.sending && !state.stopping && !state.recoveryChecks && !run.cancelRequestedAt && run.phase !== 'preparing-runtime'
  const streaming = ready && state.streamingRunId === id && run.status === 'running'
  const confirmed = ready && state.remoteSession?.id === state.session?.remote?.sessionId && run.sessionId === state.remoteSession?.id
    && timeline?.runId === id && timeline.status === run.status && !timeline.done && state.remoteSession?.activeRunId === id
  const retry = confirmed && (run.status === 'waiting-model' || run.status === 'waiting-storage') && timeline.wait?.kind === run.status
  const waiting = retry || (confirmed && (
    (run.status === 'waiting-input' && !state.session?.userInput?.pending && timeline.entries.some(entry => entry.kind === 'user-input' && entry.userInput.runId === id && entry.userInput.status === 'pending')) ||
    (run.status === 'recovery-required' && timeline.recovery?.status !== 'verifying' && timeline.recovery?.status !== 'correcting')
  ))
  return {
    intervalMs: streaming ? 10_000 : waiting ? 5000 : 1500,
    streamingRunId: waiting || run?.status === 'waiting-input' || run?.status === 'waiting-approval' ? undefined : id,
    nextAt: retry ? timeline.wait?.nextAt : undefined,
  }
}

export function useChatPolling(api: AgentConversationAdapter, chat: Pick<ChatState, 'session' | 'restoringAttachments' | 'sending' | 'refresh' | 'watchOutput'>, runId?: string, waitingForMessage = false, approvalBusy = false) {
  const localSessionId = chat.session?.id
  const remoteSessionId = chat.session?.remote?.sessionId
  const { intervalMs, streamingRunId, nextAt } = useAgentChatStore(useShallow(state =>
    readPolicy(state, runId, waitingForMessage || approvalBusy)))
  const enabled = !!remoteSessionId && !chat.restoringAttachments && !chat.sending && api.available
  const detailScope = useMemo(() => [api, localSessionId, remoteSessionId], [api, localSessionId, remoteSessionId])
  const read = async (signal: AbortSignal) => {
    await chat.refresh(api, signal)
    const latest = useAgentChatStore.getState()
    return Boolean(isChatRunActive(latest.run) || latest.remoteSession?.activeRunId || latest.remoteSession?.activeWorkflowId || latest.session?.pending)
  }
  useSilentPolling(read, { intervalMs, enabled, immediate: intervalMs === 1500, onFocus: read,
    abortOnHidden: true, scope: detailScope })

  // 到点只额外核对一次。过期的 nextAt 不触发自旋，常规定时读取继续兜底。
  useEffect(() => {
    if (!enabled || !nextAt) return
    return subscribeWhileVisible(() => {
      const delay = Date.parse(nextAt) - Date.now()
      if (!(delay > 0 && delay <= 2_147_483_647)) return () => {}
      const controller = new AbortController()
      const timer = setTimeout(() => { void chat.refresh(api, controller.signal) }, delay)
      return () => { clearTimeout(timer); controller.abort() }
    })
  }, [api, enabled, nextAt, detailScope, chat.refresh, runId])

  useEffect(() => {
    if (!streamingRunId || !api.available) return
    return subscribeWhileVisible(() => {
      const controller = new AbortController()
      let timer: ReturnType<typeof setTimeout> | undefined
      const connect = async () => {
        await chat.watchOutput(api, streamingRunId, controller.signal)
        if (!controller.signal.aborted) timer = setTimeout(() => { void connect() }, 1000)
      }
      void connect()
      return () => { controller.abort(); clearTimeout(timer) }
    })
  }, [api, streamingRunId, chat.watchOutput])
}
