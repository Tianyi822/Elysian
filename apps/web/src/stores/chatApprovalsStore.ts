import { createStore } from 'zustand'
import type { AgentAccessDecisionInput, AgentApproval, AgentChatTimelineEntry, AgentChatTimelineSnapshot, AgentOperation, AgentOperationApproval } from '@elysian/contracts'
import type { AgentChatGovernance } from '../contracts/agentChat'
import { subscribeWhileVisible } from '../adapters/subscribeWhileVisible'
import { messageOf } from '../utils/errorMessage'
import { randomId } from '../utils/randomId'
import { readAuthorizationPending, saveAuthorizationPending } from './authorizationPending'
import { createRequestGuard } from './requestGuard'

type ToolEntry = Extract<AgentChatTimelineEntry, { kind: 'tool' }>
type ClosedApproval = 'denied' | 'expired' | 'revoked' | 'cancelled' | 'not-executed'

export type ChatApprovalHandoff = {
  approvalId: string
  operation: AgentOperation
  accessRevision?: number
  stage: 'submitting' | 'checking' | 'verifying' | 'retry-ready' | 'accepted' | 'closed'
  outcome?: ClosedApproval
  message?: string
}

type ChatApprovalsState = {
  approvals: readonly AgentOperationApproval[]
  pending: Record<string, AgentAccessDecisionInput>
  handoffs: Record<string, ChatApprovalHandoff>
  errorMessage?: string
  acting: boolean
  status: 'idle' | 'loading' | 'ready' | 'error'
  observe(): () => void
  load(): void
  syncTimeline(timeline: AgentChatTimelineSnapshot): void
  recheck(approvalId: string): void
  retry(approvalId: string, onChanged: () => void): Promise<void>
  decide(approval: AgentOperationApproval, decision: 'approved' | 'denied', onChanged: () => void): Promise<void>
  decideAccess(approval: AgentApproval, decision: AgentAccessDecisionInput['decision'], onChanged: () => void): Promise<void>
}

export function isCheckingApproval(handoff: ChatApprovalHandoff) {
  return handoff.stage === 'checking' || handoff.stage === 'verifying' || handoff.stage === 'retry-ready'
}

export function indexTimeline(entries: readonly AgentChatTimelineEntry[], includeTools: boolean) {
  const bodies = new Set<string>()
  const tools = new Map<string, ToolEntry>()
  const identity = (item: AgentOperation | ToolEntry) => JSON.stringify([item.modelRequestId, item.modelCallId])
  for (const entry of entries) {
    if (entry.kind === 'content') bodies.add(entry.modelRequestId)
    if (includeTools && entry.kind === 'tool') {
      const key = identity(entry)
      if (!tools.has(key)) tools.set(key, entry)
    }
  }
  return { bodies, findTool: (operation: AgentOperation) => tools.get(identity(operation)) }
}

function sameOperation(left: AgentOperation, right: AgentOperation) {
  return left.id === right.id && left.runId === right.runId &&
    left.modelRequestId === right.modelRequestId && left.modelCallId === right.modelCallId
}

function matchesAccess(row: AgentOperationApproval, input?: AgentAccessDecisionInput) {
  return input ? row.access?.revision === input.expectedRevision && row.access.digest === input.expectedDigest : !row.access
}

function isClosed(status: string): status is ClosedApproval {
  return status === 'denied' || status === 'expired' || status === 'revoked' || status === 'cancelled' || status === 'not-executed'
}

function settledHandoff(handoff: ChatApprovalHandoff, status: string): ChatApprovalHandoff {
  return { ...handoff, stage: isClosed(status) ? 'closed' : 'accepted',
    outcome: isClosed(status) ? status : undefined, message: undefined }
}

function newHandoff(row: AgentOperationApproval, stage: ChatApprovalHandoff['stage']): ChatApprovalHandoff {
  return { approvalId: row.id, operation: row.operation, accessRevision: row.access?.revision, stage }
}

/** 单个 Run 的审批提交与回读。确认交给工具行后，待审批快照只作为核实证据。 */
export function createChatApprovalsStore(api: AgentChatGovernance | undefined, runId: string) {
  return createStore<ChatApprovalsState>((set, get) => {
    const lifetime = createRequestGuard()
    let isObserved: (() => boolean) | undefined
    let stopReading: (() => void) | undefined

    function applyRead(rows: readonly AgentApproval[]) {
      const operations = rows.filter((row): row is AgentOperationApproval => row.kind !== 'workflow-gate' && row.runId === runId)
      const ids = new Set(operations.map(row => row.id))
      const state = get()
      const handoffs = { ...state.handoffs }
      const pending = { ...state.pending }

      for (const row of operations) {
        const input = pending[row.id]
        let handoff = handoffs[row.id]
        const approved = row.status === 'approved' || row.status === 'consumed'
        if (row.status === 'pending' && row.access) {
          for (const [id, previous] of Object.entries(handoffs)) {
            if (id !== row.id && previous.accessRevision !== undefined && row.access.revision > previous.accessRevision &&
              sameOperation(previous.operation, row.operation)) {
              delete handoffs[id]
              delete pending[id]
            }
          }
        }
        // 刷新页面后，仍未确认的授权及正在准备的运行环境继续由工具行承接。
        if (!handoff && (input && input.decision !== 'denied' || approved && row.operation.preparation && row.operation.preparation.state !== 'ready')) {
          handoff = newHandoff(row, 'checking')
        }
        if (handoff && handoff.stage !== 'closed') {
          if (sameOperation(handoff.operation, row.operation) && (approved || isClosed(row.status))) {
            handoffs[row.id] = settledHandoff({ ...handoff, operation: row.operation }, row.status)
          } else if (isCheckingApproval(handoff) && row.status === 'pending') {
            if (sameOperation(handoff.operation, row.operation) && matchesAccess(row, input)) {
              handoffs[row.id] = {
                ...handoff,
                operation: row.operation,
                stage: handoff.stage === 'checking' ? 'checking' : 'retry-ready',
                message: handoff.stage === 'checking' ? handoff.message : undefined,
              }
            } else {
              delete handoffs[row.id]
              delete pending[row.id]
            }
          }
        }
        if (input && (row.status !== 'pending' || !matchesAccess(row, input))) delete pending[row.id]
      }

      // 列表可能缺少该条记录。保留原请求，直到取得实际审批或执行证据。
      for (const [id, handoff] of Object.entries(handoffs)) {
        if (!ids.has(id) && (handoff.stage === 'verifying' || handoff.stage === 'retry-ready')) {
          handoffs[id] = { ...handoff, stage: 'checking', message: '暂未读到该确认记录。' }
        }
      }
      saveAuthorizationPending(runId, pending)
      set({ approvals: operations.filter(row => row.status === 'pending'), pending, handoffs, status: 'ready', errorMessage: undefined })
    }

    function readWhileVisible(current: () => boolean) {
      if (!api) return
      const governance = api
      stopReading = subscribeWhileVisible(() => {
        const controller = new AbortController()
        let timer: ReturnType<typeof setTimeout> | undefined
        const canRead = () => current() && !controller.signal.aborted
        async function read() {
          try {
            const rows = await governance.approvals(runId, controller.signal)
            if (canRead()) applyRead(rows)
          } catch (cause) {
            if (!canRead()) return
            const message = messageOf(cause, '读取审批失败')
            set(state => ({
              status: 'error',
              errorMessage: message,
              handoffs: Object.fromEntries(Object.entries(state.handoffs).map(([id, handoff]) => [
                id, isCheckingApproval(handoff) ? { ...handoff, stage: 'checking', message } : handoff,
              ])),
            }))
          } finally {
            if (canRead()) timer = setTimeout(() => void read(), 2000)
          }
        }
        void read()
        return () => { controller.abort(); clearTimeout(timer) }
      })
    }

    async function submit(approval: AgentOperationApproval, decision: AgentAccessDecisionInput['decision'], onChanged: () => void, input?: AgentAccessDecisionInput) {
      const current = isObserved
      if (!api || !current?.() || get().acting || approval.runId !== runId) return
      stopReading?.()
      stopReading = undefined
      const confirmed = decision !== 'denied'
      const pending = input ? { ...get().pending, [approval.id]: input } : get().pending
      if (input) saveAuthorizationPending(runId, pending)
      set(state => ({
        acting: true, pending, errorMessage: undefined,
        handoffs: confirmed ? { ...state.handoffs, [approval.id]: newHandoff(approval, 'submitting') } : state.handoffs,
      }))
      try {
        const receipt = input ? await api.decideAccess(approval.id, input) : await api.decide(approval.id, confirmed ? 'approved' : 'denied')
        if (!current()) return
        if (receipt.kind === 'workflow-gate' || receipt.id !== approval.id || receipt.runId !== runId || !sameOperation(approval.operation, receipt.operation) ||
          (confirmed ? receipt.status !== 'approved' && receipt.status !== 'consumed' && !isClosed(receipt.status) : receipt.status !== 'denied')) {
          throw new Error('审批回执与本次确认不匹配。')
        }
        const state = get()
        const handoff = state.handoffs[approval.id]
        const pending = { ...state.pending }
        delete pending[approval.id]
        saveAuthorizationPending(runId, pending)
        set({
          pending,
          approvals: state.approvals.filter(row => row.id !== approval.id),
          handoffs: handoff?.stage === 'submitting' ? {
            ...state.handoffs, [approval.id]: settledHandoff({ ...handoff, operation: receipt.operation }, receipt.status),
          } : state.handoffs,
        })
        onChanged()
      } catch (cause) {
        if (current()) {
          const message = messageOf(cause, '审批结果尚未确认')
          const handoff = get().handoffs[approval.id]
          if (handoff?.stage === 'submitting') {
            set(state => ({ handoffs: { ...state.handoffs, [approval.id]: { ...handoff, stage: 'checking', message } } }))
          } else if (!confirmed) {
            set({ errorMessage: message })
          }
        }
      } finally {
        if (current()) {
          set({ acting: false, status: 'loading' })
          readWhileVisible(current)
        }
      }
    }

    return {
      approvals: [], pending: readAuthorizationPending(runId), handoffs: {}, acting: false, status: 'idle',
      observe() {
        const current = lifetime.replace()
        isObserved = current
        get().load()
        return () => {
          lifetime.invalidate()
          isObserved = undefined
          stopReading?.()
          stopReading = undefined
        }
      },
      load() {
        if (get().acting) return
        stopReading?.()
        set({ status: api ? 'loading' : 'idle', errorMessage: undefined })
        if (isObserved?.()) readWhileVisible(isObserved)
      },
      syncTimeline(timeline) {
        if (timeline.runId !== runId) return
        const state = get()
        const handoffs = { ...state.handoffs }
        const pending = { ...state.pending }
        let changed = false
        const { findTool } = indexTimeline(timeline.entries, true)
        for (const [id, handoff] of Object.entries(handoffs)) {
          const entry = findTool(handoff.operation)
          if (!timeline.done && (entry?.kind !== 'tool' || (!entry.callId && (entry.status === 'planned' || entry.status === 'waiting-approval')))) continue

          if (entry?.kind !== 'tool') {
            delete handoffs[id]
            changed = true
          } else {
            const status = timeline.done && (entry.status === 'planned' || entry.status === 'waiting-approval')
              ? 'not-executed' : entry.status
            if (handoff.stage !== 'closed' && (handoff.stage !== 'accepted' || isClosed(status))) {
              handoffs[id] = settledHandoff(handoff, status)
              changed = true
            }
          }
          if (pending[id]) {
            delete pending[id]
            changed = true
          }
        }
        if (timeline.done && Object.keys(pending).length) {
          for (const id of Object.keys(pending)) delete pending[id]
          changed = true
        }
        if (changed) {
          saveAuthorizationPending(runId, pending)
          set({ handoffs, pending })
        }
      },
      recheck(id) {
        const current = isObserved
        const { acting, handoffs } = get()
        const handoff = handoffs[id]
        if (!current?.() || acting || handoff?.stage !== 'checking') return
        stopReading?.()
        set({ handoffs: { ...handoffs, [id]: { ...handoff, stage: 'verifying', message: undefined } } })
        readWhileVisible(current)
      },
      async retry(id, onChanged) {
        const { approvals, handoffs, pending } = get()
        const row = approvals.find(approval => approval.id === id)
        const handoff = handoffs[id]
        const input = pending[id]
        if (!row || handoff?.stage !== 'retry-ready' || !sameOperation(handoff.operation, row.operation) || !matchesAccess(row, input)) return
        await submit(row, input?.decision ?? 'once', onChanged, input)
      },
      async decide(approval, decision, onChanged) {
        if (get().handoffs[approval.id]) return
        await submit(approval, decision === 'approved' ? 'once' : 'denied', onChanged)
      },
      async decideAccess(approval, decision, onChanged) {
        if (approval.kind === 'workflow-gate' || !approval.access || get().handoffs[approval.id]) return
        const input = get().pending[approval.id] ?? {
          requestId: randomId(), expectedRevision: approval.access.revision, expectedDigest: approval.access.digest, decision,
        }
        await submit(approval, input.decision, onChanged, input)
      },
    }
  })
}
