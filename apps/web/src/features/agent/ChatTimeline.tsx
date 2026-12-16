import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react'
import { RUNTIME_RUN_STATUS_LABELS, type AgentChatTimelineEntry, type AgentChatTimelineSnapshot, type AgentChatToolStatus, type AgentMessage, type RuntimeCall } from '@elysian/contracts'
import type { AgentConversationAdapter } from '../../contracts/agentChat'
import { Check, Terminal, X } from '../../components/icons'
import { Button } from '../../components/Button'
import { LoadingOrb } from '../../components/LoadingOrb'
import { RefreshButton } from '../../components/RefreshState'
import { useAgentChatStore } from '../../stores/agentChatStore'
import { isCheckingApproval, matchesApprovalTool, type ChatApprovalHandoff } from '../../stores/chatApprovalsStore'
import { ChatMarkdown } from '../../components/ChatMarkdown'
import { ChatMessageCopy } from './ChatMessageCopy'
import { ChatReasoning } from './ChatReasoning'
import { useSmoothedText } from './useSmoothedText'
import { ChatPlan } from './ChatPlan'
import { ChatUserInputSummary } from './ChatUserInput'
import { ChatRuntimeResult } from './ChatRuntimeResult'
import { ChatToolParameters, ChatToolResult } from './ChatToolData'
import { ChatRuntimePreparation, ChatToolProgress } from './ChatToolProgress'
import { ChatRecovery } from './ChatRecovery'
import { ChatDisclosureTrigger } from './ChatDisclosureTrigger'
import { messageOf } from '../../utils/errorMessage'

type ToolEntry = Extract<AgentChatTimelineEntry, { kind: 'tool' }>
const toolLabels: Record<AgentChatToolStatus, string> = {
  planned: '等待执行', 'waiting-input': '等待回答', 'waiting-approval': '等待批准', 'waiting-resource': '等待资源', 'waiting-task': '执行中', running: '执行中',
  succeeded: '成功', failed: '失败', cancelled: '已取消', unknown: '结果未确认', denied: '已拒绝', expired: '审批已过期', revoked: '审批已撤销', 'not-executed': '未执行',
}
const pending = (status: AgentChatToolStatus) => ['planned', 'waiting-approval', 'waiting-resource', 'waiting-task', 'running'].includes(status)
const failed = (status: AgentChatToolStatus) => ['failed', 'denied', 'expired', 'revoked'].includes(status)
const showsProgress = (entry: ToolEntry) => entry.status === 'waiting-task' || !!entry.progress && (entry.status === 'running' || entry.status === 'unknown')
function toolStatus(entry: ToolEntry, handoff?: ChatApprovalHandoff) {
  if (showsProgress(entry) && entry.progress?.state === 'unknown') return 'unknown'
  if (handoff?.outcome && (entry.status === 'planned' || entry.status === 'waiting-approval')) return handoff.outcome
  return entry.status
}
const readingResultLabel = '正在等待读取结果'
type ApprovalActions = { recheck(id: string): void; retry(id: string): void }

function ChatTool({ entry, runId, api, onProgress, visible, handoff, approvalActions }: {
  entry: ToolEntry; runId: string; api: AgentConversationAdapter; onProgress(): void; visible: boolean
  handoff?: ChatApprovalHandoff; approvalActions?: ApprovalActions
}) {
  const [expandedPreference, setExpanded] = useState<{ expanded: boolean; settled: boolean }>()
  const [result, setResult] = useState<RuntimeCall | null>(null)
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string>()
  const [retry, setRetry] = useState(0)
  const regionId = useId()
  const trigger = useRef<HTMLButtonElement>(null)
  const status = toolStatus(entry, handoff)
  const handedOff = !!handoff
  const waitingForResult = handedOff && pending(status)
  const settled = handedOff && !waitingForResult
  const expanded = expandedPreference?.settled === settled ? expandedPreference.expanded : settled
  const readingResult = settled && !!entry.callId && expanded && (loading || !result && !error)
  const checking = handoff && approvalActions && waitingForResult && !entry.callId &&
    (status === 'planned' || status === 'waiting-approval') && isCheckingApproval(handoff)
  const preparation = waitingForResult && handoff?.stage === 'accepted' && !entry.callId && handoff.operation.preparation
  const report = useAgentChatStore(state => state.reportOperation)
  useEffect(() => {
    if (!visible || !expanded || !entry.callId || waitingForResult) return
    const controller = new AbortController()
    setLoading(true)
    setError(undefined)
    setResult(null)
    void api.calls(runId, controller.signal).then(calls => {
      if (controller.signal.aborted) return
      const call = calls.find(call => call.id === entry.callId && call.runId === runId && call.tool === entry.tool &&
        call.modelRequestId === entry.modelRequestId && call.modelCallId === entry.modelCallId)
      if (!call) throw new Error('工具调用记录尚不可用，请重试。')
      setResult(call)
    }).catch(error => {
      if (!controller.signal.aborted) {
        const message = messageOf(error, '工具详情读取失败，请重试。')
        setError(message)
        if (!handedOff) report(message)
      }
    }).finally(() => { if (!controller.signal.aborted) setLoading(false) })
    return () => controller.abort()
  }, [api, runId, expanded, visible, waitingForResult, handedOff, entry.callId, entry.tool, entry.modelRequestId, entry.modelCallId, entry.status, entry.endedAt, retry, report])
  useLayoutEffect(() => {
    const button = trigger.current
    if (visible && handoff?.stage === 'submitting' && button && button.ownerDocument.activeElement === button.ownerDocument.body) {
      button.focus({ preventScroll: true })
    }
  }, [visible, handoff?.stage])
  useLayoutEffect(() => {
    if (visible) onProgress()
  }, [expanded, visible, result, loading, error, entry.progress, waitingForResult, checking, handoff?.stage, handoff?.message, preparation, onProgress])
  const evidence = result?.evidence ?? (result?.error ?? entry.error)?.evidence
  const Icon = status === 'succeeded' ? Check : failed(status) ? X : Terminal
  return <div className="chat-tool" data-status={status} data-reading-result={readingResult || undefined}>
    <ChatDisclosureTrigger ref={trigger} className="chat-tool-toggle" expanded={expanded} controls={regionId}
      aria-label={`${expanded ? '收起' : '展开'}工具 ${entry.tool} 详情`} onClick={() => setExpanded({ expanded: !expanded, settled })}>
      {pending(status) || readingResult ? <LoadingOrb size={14} paused={!visible || (!readingResult && !waitingForResult && status !== 'running' && status !== 'waiting-task')} />
        : <Icon size={14} aria-hidden className="chat-tool-status-icon" />}
      <span className="chat-tool-name">{entry.tool}</span>
      <span className="chat-tool-status" aria-live={handoff ? 'polite' : undefined}>
        {waitingForResult || readingResult ? readingResultLabel : toolLabels[status]}
      </span>
    </ChatDisclosureTrigger>
    {checking && <div className="chat-tool-progress flex flex-wrap items-center gap-2">
      <p role="status">{handoff.stage === 'retry-ready' ? '服务端仍在等待确认。' : handoff.message ?? '正在核实确认状态。'}</p>
      {handoff.stage === 'retry-ready'
        ? <Button variant="outline" size="sm" onClick={() => approvalActions.retry(handoff.approvalId)}>按原选择重试</Button>
        : <Button variant="outline" size="sm" isLoading={handoff.stage === 'verifying'} onClick={() => approvalActions.recheck(handoff.approvalId)}>重新核实</Button>}
    </div>}
    {entry.resourceWait && <div className="text-xs text-fg-muted" role="status">
      <p>{entry.resourceWait.message} · 已等待 {entry.resourceWait.elapsedSeconds} 秒</p>
      <p>{entry.resourceWait.resource}{entry.resourceWait.runId && ` · 运行 ${entry.resourceWait.runId}`}{entry.resourceWait.operationId && ` · 操作 ${entry.resourceWait.operationId}`}</p>
    </div>}
    {expanded && <>
      {preparation && <ChatRuntimePreparation preparation={preparation} />}
      {showsProgress(entry) && <ChatToolProgress tool={entry.tool} progress={entry.progress} unknown={status === 'unknown'} />}
      <div id={regionId} role="region" aria-label={`${entry.tool} 详情`} className="chat-tool-details">
      <ChatToolParameters tool={entry.tool} raw={entry.argumentsJson} call={result} />
      {!handoff && loading && <LoadingOrb size={14} label="读取工具结果" paused={!visible} />}
      {!waitingForResult && error && <div className="flex flex-wrap items-center gap-2">
        {handedOff && <p role="status" className="text-xs text-danger">{error}</p>}
        <RefreshButton label="重试读取工具详情" onPress={() => setRetry(value => value + 1)} busy={loading} />
      </div>}
      {!waitingForResult && result?.result !== undefined && <ChatToolResult tool={entry.tool} value={result.result} />}
      {(entry.truncated || result?.truncated) && <p className="text-xs text-fg-muted">结果已截断</p>}
      {(result?.error ?? entry.error) && <p className="text-xs text-danger">{(result?.error ?? entry.error)?.message}</p>}
      {evidence?.execution === 'not-started' && <p className="text-xs text-fg-muted">业务变更未执行</p>}
      {evidence?.suggestion && <p className="text-xs text-fg-muted">{evidence?.suggestion}</p>}
      {!!entry.attempts?.length && <><p className="text-xs text-fg-muted">尝试记录</p><ol className="text-xs text-fg-muted">{entry.attempts.map(attempt => <li key={attempt.number}>第 {attempt.number} 次：{attempt.error?.message ?? '已结束'}</li>)}</ol></>}
      </div>
    </>}
  </div>
}

function ChatToolGroup({ entries, handoffs, runId, api, onProgress, approvalActions }: {
  entries: readonly ToolEntry[]; handoffs: ReadonlyMap<string, ChatApprovalHandoff>; runId: string; api: AgentConversationAdapter; onProgress(): void
  approvalActions?: ApprovalActions
}) {
  const [expandedPreference, setExpanded] = useState<{ expanded: boolean; handoffKey: string }>()
  const regionId = useId()
  const toggle = useRef<HTMLButtonElement>(null)
  const body = useRef<HTMLDivElement>(null)
  const grouped = entries.length > 1
  const handoffKey = entries.filter(entry => handoffs.has(entry.id))
    .map(entry => `${entry.id}:${pending(toolStatus(entry, handoffs.get(entry.id)))}`).join(' ')
  const expanded = expandedPreference?.handoffKey === handoffKey ? expandedPreference.expanded : !!handoffKey
  const visible = !grouped || expanded
  const counts = new Map<string, number>()
  for (const entry of entries) {
    const status = toolStatus(entry, handoffs.get(entry.id))
    const label = handoffs.has(entry.id) && pending(status) ? readingResultLabel : toolLabels[status]
    counts.set(label, (counts.get(label) ?? 0) + 1)
  }
  const summary = Array.from(counts, ([label, count]) => `${label} ${count}`)
  const summaryKey = summary.join(' · ')
  useLayoutEffect(() => {
    const content = body.current
    if (!visible && content?.contains(content.ownerDocument.activeElement)) toggle.current?.focus({ preventScroll: true })
    onProgress()
  }, [visible, summaryKey, onProgress])

  return <div className="chat-tool-group" data-grouped={grouped || undefined}>
    {grouped && <ChatDisclosureTrigger ref={toggle} className="chat-tool-group-toggle"
      expanded={expanded} controls={regionId} onClick={event => {
        if (expanded) event.currentTarget.focus({ preventScroll: true })
        setExpanded({ expanded: !expanded, handoffKey })
      }}>
      <span className="chat-tool-group-title">工具调用（{entries.length}）</span>
      <span className="chat-tool-count">{summary.map(item => <span key={item}>{item}</span>)}</span>
    </ChatDisclosureTrigger>}
    <div ref={body} id={regionId} className="chat-tool-group-entries" hidden={!visible}>
      {entries.map(entry => <ChatTool key={entry.id} entry={entry} handoff={handoffs.get(entry.id)} approvalActions={approvalActions}
        runId={runId} api={api} onProgress={onProgress} visible={visible} />)}
    </div>
  </div>
}

function groupTimelineEntries(entries: readonly AgentChatTimelineEntry[]) {
  const groups: (Exclude<AgentChatTimelineEntry, ToolEntry> | ToolEntry[])[] = []
  for (const entry of entries) {
    if (entry.kind === 'tool') {
      if (entry.tool === 'update_plan' && entry.status !== 'failed') continue
      const previous = groups.at(-1)
      if (Array.isArray(previous)) previous.push(entry)
      else groups.push([entry])
    } else {
      groups.push(entry)
    }
  }
  return groups
}

function ChatTextSegment({ entry, text, active, thinking, copyable, quarantined, showIncomplete, onProgress }: {
  entry: Extract<AgentChatTimelineEntry, { kind: 'reasoning' | 'content' }>; text: string; active: boolean; thinking: boolean; copyable: boolean; quarantined?: boolean; showIncomplete: boolean; onProgress(): void
}) {
  const shown = useSmoothedText(text, active && entry.status === 'running')
  useLayoutEffect(onProgress, [shown, onProgress])
  return <div className="chat-response" data-streaming={active && entry.status === 'running' || undefined}>
    {entry.kind === 'reasoning' ? <ChatReasoning text={shown} active={active && entry.status === 'running'} thinking={thinking} /> : !!shown && <article className={`chat-message chat-message-assistant${copyable ? '' : ' chat-message-intermediate'}`} aria-label="助手回复">
      <div className="chat-message-body"><ChatMarkdown text={shown} />
        {quarantined && <p className="mt-2 text-xs text-danger">此回复包含未核实或已撤回的资料。</p>}
      </div>
      {copyable && <ChatMessageCopy value={text} noun="回复内容" />}
    </article>}
    {showIncomplete && <p role="status" className="text-xs text-fg-muted">未完成{entry.status !== 'succeeded' && ` · ${RUNTIME_RUN_STATUS_LABELS[entry.status]}`}</p>}
  </div>
}

export function ChatTimeline({ timeline, answer, active, stopped, stopping, api, onProgress, showPlan = true, handoffs, approvalActions }: {
  timeline: AgentChatTimelineSnapshot; showPlan?: boolean; answer?: AgentMessage; active: boolean; stopped: boolean; stopping?: boolean; api: AgentConversationAdapter; onProgress(): void
  handoffs?: readonly ChatApprovalHandoff[]
  approvalActions?: ApprovalActions
}) {
  const hasFinal = timeline.entries.some(entry => entry.kind === 'content' && entry.modelRequestId === timeline.finalResponseId)
  const result = timeline.done && timeline.terminalResult && (!stopped || timeline.terminalResult.report) ? timeline.terminalResult : !stopped && answer?.origin === 'runtime' ? answer : undefined
  const modelAnswer = answer?.origin === 'runtime' || result ? undefined : answer
  const reply = result?.origin === 'model' ? result : !hasFinal && timeline.done ? modelAnswer : undefined
  const entries = [...timeline.entries]
  const handoffByEntry = new Map<string, ChatApprovalHandoff>()
  for (const handoff of handoffs ?? []) {
    const operation = handoff.operation
    if (operation.runId !== timeline.runId) continue
    const id = `${operation.modelRequestId}:tool:${operation.modelCallId}`
    const existing = entries.find(entry => entry.kind === 'tool' && matchesApprovalTool(operation, entry))
    if (existing) handoffByEntry.set(existing.id, handoff)
    else if (!timeline.done) {
      // 确认卡和时间线独立回读。时间线尚未出现该提议时，沿用服务端的条目身份。
      entries.push({ id, kind: 'tool', modelRequestId: operation.modelRequestId, modelCallId: operation.modelCallId,
        callIndex: operation.callIndex, requestIndex: entries.at(-1)?.requestIndex ?? 0, tool: operation.capability.name, startedAt: operation.createdAt,
        argumentsJson: operation.argumentsJson, status: 'waiting-approval', truncated: false })
      handoffByEntry.set(id, handoff)
    }
  }
  const groups = groupTimelineEntries(entries)
  const current = groups.at(-1)
  useLayoutEffect(onProgress, [timeline.done, result?.content, onProgress])
  return <div className="chat-timeline" aria-label="回复过程">
    {groups.map(entry => {
      if (Array.isArray(entry)) return <ChatToolGroup key={entry[0]!.id} entries={entry} handoffs={handoffByEntry}
        approvalActions={approvalActions} runId={timeline.runId} api={api} onProgress={onProgress} />
      if (entry.kind === 'user-input') return <ChatUserInputSummary key={entry.id} request={entry.userInput} />
      const final = entry.kind === 'content' && entry.modelRequestId === timeline.finalResponseId && modelAnswer
      const hasBody = timeline.entries.some(item => item.kind === 'content' && item.modelRequestId === entry.modelRequestId)
      return <ChatTextSegment key={entry.id} entry={entry} text={final ? modelAnswer.content : entry.text} active={active && !stopping} copyable={!!final}
        thinking={active && !stopped && !stopping && entry === current && entry.kind === 'reasoning' && entry.status === 'running'}
        quarantined={final ? modelAnswer.quarantined : undefined} showIncomplete={entry.incomplete && !stopped && (entry.kind === 'content' || !hasBody)} onProgress={onProgress} />
    })}
    {reply && <article className="chat-message chat-message-assistant" aria-label="助手回复">
      <div className="chat-message-body"><ChatMarkdown text={reply.content} />
        {answer?.quarantined && <p className="mt-2 text-xs text-danger">此回复包含未核实或已撤回的资料。</p>}
      </div><ChatMessageCopy value={reply.content} noun="回复内容" />
    </article>}
    {!result && timeline.done && (timeline.status === 'failed' || timeline.status === 'interrupted') && !!timeline.error?.message &&
      <p role="status" className={`text-xs ${timeline.status === 'failed' ? 'text-danger' : 'text-fg-muted'}`}>运行未完成：{timeline.error.message}</p>}
    {stopped && <p role="status" className="text-xs text-fg-muted">已停止</p>}
    {showPlan && <ChatPlan budgetStopped={!!timeline.budgetStop} plan={timeline.plan} status={timeline.status} stopping={stopping} onProgress={onProgress} />}
    {result?.origin === 'runtime' && <ChatRuntimeResult content={result.content} />}
    <ChatRecovery timeline={timeline} api={api} />
    {timeline.status === 'recovery-required' && timeline.error?.code === 'continuous-policy-frozen' && <p role="status" className="text-sm text-fg-muted">{timeline.error.message}</p>}
  </div>
}
