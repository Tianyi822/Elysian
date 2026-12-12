import { useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { DATABASE_CONTAINER_STATUS_LABELS, RUNTIME_RUN_STATUS_LABELS, type AgentChatTimelineEntry, type AgentChatTimelineSnapshot, type AgentChatToolStatus, type AgentMessage, type RuntimeCall, type RuntimeJSONValue } from '@elysian/contracts'
import type { AgentConversationAdapter } from '../../contracts/agentChat'
import { Check, Terminal, X } from '../../components/icons'
import { isJsonArray, isJsonFields, JsonFieldValue, readJsonFields, type JsonField } from '../../components/JsonFields'
import { LoadingOrb } from '../../components/LoadingOrb'
import { RefreshButton } from '../../components/RefreshState'
import { useAgentChatStore } from '../../stores/agentChatStore'
import type { ChatApprovalHandoff } from '../../stores/chatApprovalsStore'
import { ChatMarkdown } from '../../components/ChatMarkdown'
import { ChatMessageCopy } from './ChatMessageCopy'
import { ChatReasoning } from './ChatReasoning'
import { useSmoothedText } from './useSmoothedText'
import { ChatPlan } from './ChatPlan'
import { ChatUserInputSummary } from './ChatUserInput'
import { ChatRuntimeResult } from './ChatRuntimeResult'
import { ChatToolProgress } from './ChatToolProgress'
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
const toolStatus = (entry: ToolEntry) => showsProgress(entry) && entry.progress?.state === 'unknown' ? 'unknown' : entry.status
const readingResultLabel = '正在等待读取结果'

const databaseResultLabels = new Map([
  ['name', '实例名称'], ['engine', '数据库引擎'], ['version', '版本'], ['status', '实例状态'],
  ['resourceTier', '资源档位'], ['address', '连接地址'], ['id', '实例 ID'], ['ownership', '实例归属'],
  ['official', '官方镜像'], ['reusable', '可复用'], ['adoptable', '可接管'], ['databases', '逻辑库'],
  ['reason', '说明'], ['credentialsNote', '凭据获取'], ['firewallPort', '防火墙'],
])
const databaseResultValues: Readonly<Record<string, Readonly<Record<string, string>>>> = {
  status: DATABASE_CONTAINER_STATUS_LABELS,
  resourceTier: { small: '小型', medium: '中型', large: '大型' },
  ownership: { managed: '面板管理', adopted: '已接管', unmanaged: '未接管' },
}
const firewallResultLabels = new Map([['opened', '已放行'], ['skipped', '未新增规则'], ['failed', '放行失败']])

function databaseInstanceResult(data: JsonField) {
  const object = (value: JsonField | undefined) => isJsonFields(value) && !isJsonArray(value) ? value : undefined
  const task = object(data)
  const receipt = object(task?.result) ?? task
  const instance = object(receipt?.instance)
  if (!receipt || !instance) return
  const fields: [string, JsonField][] = []
  if (receipt.action !== undefined) fields.push(['操作', receipt.action === 'create' ? '创建数据库实例' : receipt.action])
  for (const [key, label] of databaseResultLabels) {
    const raw = Object.hasOwn(instance, key) ? instance[key] : receipt[key]
    if (raw === undefined) continue
    const labels = databaseResultValues[key]
    const value = typeof raw === 'string' && labels && Object.hasOwn(labels, raw) ? labels[raw]! : raw
    const address = key === 'address' ? object(value) : undefined
    const firewall = key === 'firewallPort' ? object(value) : undefined
    if (typeof address?.host === 'string' && address.port !== undefined && Object.keys(address).length === 2) {
      fields.push([label, address.host], ['连接端口', address.port])
    } else if (typeof firewall?.state === 'string' && firewall.port !== undefined && Object.keys(firewall).every(field => ['port', 'state', 'detail'].includes(field))) {
      fields.push(['防火墙端口', firewall.port], ['防火墙状态', firewallResultLabels.get(firewall.state) ?? firewall.state])
      if (typeof firewall.detail === 'string' && firewall.detail) fields.push(['防火墙说明', firewall.detail])
    } else fields.push([label, value])
  }
  const extraInstance = Object.entries(instance).filter(([key]) => !databaseResultLabels.has(key))
  if (extraInstance.length) fields.push(['其他实例字段', Object.fromEntries(extraInstance)])
  const extraReceipt = Object.entries(receipt).filter(([key]) => key !== 'action' && key !== 'instance' && key !== 'credentialsNote' && key !== 'firewallPort')
  if (extraReceipt.length) fields.push(['其他结果字段', Object.fromEntries(extraReceipt)])
  if (task !== receipt) fields.push(['任务回执详情', Object.fromEntries(Object.entries(task!).filter(([key]) => key !== 'result'))])
  return fields
}

function ChatToolData({ label, value, resultFor }: { label: string; value: RuntimeJSONValue; resultFor?: string }) {
  const labelId = useId()
  const result = resultFor !== undefined
  const data = useMemo(() => typeof value === 'string' ? readJsonFields(value, !result) ?? value : value, [value, result])
  const array = isJsonFields(data) && isJsonArray(data)
  const databaseFields = resultFor === 'database_instance_create' ? databaseInstanceResult(data) : undefined
  const fields = databaseFields ?? (isJsonFields(data) ? Object.entries<JsonField>(data) :
    result ? [[typeof data === 'string' ? '文本输出' : '返回值', data] as const] : [])
  return <section className="min-w-0 space-y-1.5" aria-labelledby={labelId}>
    <h4 id={labelId} className="text-xs font-medium text-fg-muted">{label}</h4>
    {fields.length ? <dl className="chat-tool-data chat-tool-fields hover-scrollbar" tabIndex={0}>
      {fields.map(([name, field]) => <div key={name}>
        <dt>{array && result ? `第 ${Number(name) + 1} 项` : name || '空字段名'}</dt>
        <dd><JsonFieldValue value={field} name={name} technical={!result} /></dd>
      </div>)}
    </dl> : result ? <p className="chat-tool-data">{array ? '无条目' : '无字段'}</p> :
      <pre className="chat-tool-data chat-tool-text hover-scrollbar" tabIndex={0}>{typeof value === 'string' ? value || '无参数' : JSON.stringify(value)}</pre>}
  </section>
}

function ChatTool({ entry, runId, api, onProgress, visible, handoff }: {
  entry: ToolEntry; runId: string; api: AgentConversationAdapter; onProgress(): void; visible: boolean; handoff?: ChatApprovalHandoff
}) {
  const [expandedPreference, setExpanded] = useState<boolean>()
  const [result, setResult] = useState<RuntimeCall | null>(null)
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState(false)
  const [retry, setRetry] = useState(0)
  const regionId = useId()
  const status = toolStatus(entry)
  const waitingForResult = !!handoff && pending(status)
  const expanded = expandedPreference ?? (handoff?.stage === 'accepted' && !pending(status))
  const readingResult = !!handoff && !!entry.callId && expanded && !result && !error
  const report = useAgentChatStore(state => state.reportOperation)
  useEffect(() => {
    if (!visible || !expanded || !entry.callId || waitingForResult) return
    const controller = new AbortController()
    setLoading(true)
    setError(false)
    setResult(null)
    void api.calls(runId, controller.signal).then(calls => {
      if (controller.signal.aborted) return
      const call = calls.find(call => call.id === entry.callId && call.modelRequestId === entry.modelRequestId && call.modelCallId === entry.modelCallId)
      if (!call) throw new Error('工具调用记录尚不可用，请重试。')
      setResult(call)
    }).catch(error => {
      if (!controller.signal.aborted) {
        setError(true)
        report(messageOf(error, '工具详情读取失败，请重试。'))
      }
    }).finally(() => { if (!controller.signal.aborted) setLoading(false) })
    return () => controller.abort()
  }, [api, runId, expanded, visible, waitingForResult, entry.callId, entry.modelRequestId, entry.modelCallId, entry.status, entry.endedAt, retry, report])
  useLayoutEffect(() => {
    if (visible) onProgress()
  }, [expanded, visible, result, loading, error, entry.progress, waitingForResult, onProgress])
  const evidence = result?.evidence ?? (result?.error ?? entry.error)?.evidence
  const Icon = status === 'succeeded' ? Check : failed(status) ? X : Terminal
  return <div className="chat-tool" data-status={status} data-reading-result={readingResult || undefined}>
    <ChatDisclosureTrigger className="chat-tool-toggle" expanded={expanded} controls={regionId}
      aria-label={`${expanded ? '收起' : '展开'}工具 ${entry.tool} 详情`} onClick={() => setExpanded(!expanded)}>
      {pending(status) || readingResult ? <LoadingOrb size={14} paused={!visible || (!readingResult && !waitingForResult && status !== 'running' && status !== 'waiting-task')} />
        : <Icon size={14} aria-hidden className="chat-tool-status-icon" />}
      <span className="chat-tool-name">{entry.tool}</span>
      <span className="chat-tool-status" aria-live={handoff ? 'polite' : undefined}>
        {waitingForResult || readingResult ? readingResultLabel : toolLabels[status]}
      </span>
    </ChatDisclosureTrigger>
    {entry.resourceWait && <div className="text-xs text-fg-muted" role="status">
      <p>{entry.resourceWait.message} · 已等待 {entry.resourceWait.elapsedSeconds} 秒</p>
      <p>{entry.resourceWait.resource}{entry.resourceWait.runId && ` · 运行 ${entry.resourceWait.runId}`}{entry.resourceWait.operationId && ` · 操作 ${entry.resourceWait.operationId}`}</p>
    </div>}
    {showsProgress(entry) && <ChatToolProgress tool={entry.tool} progress={entry.progress} unknown={status === 'unknown'} />}
    {expanded && <div id={regionId} role="region" aria-label={`${entry.tool} 详情`} className="chat-tool-details">
      <ChatToolData label="参数" value={entry.argumentsJson} />
      {!handoff && loading && <LoadingOrb size={14} label="读取工具结果" paused={!visible} />}
      {!waitingForResult && error && <RefreshButton label="重试读取工具详情" onPress={() => setRetry(value => value + 1)} busy={loading} />}
      {!waitingForResult && result?.result !== undefined && <ChatToolData label="结果" value={result.result} resultFor={entry.tool} />}
      {(entry.truncated || result?.truncated) && <p className="text-xs text-fg-muted">结果已截断</p>}
      {(result?.error ?? entry.error) && <p className="text-xs text-danger">{(result?.error ?? entry.error)?.message}</p>}
      {evidence?.execution === 'not-started' && <p className="text-xs text-fg-muted">业务变更未执行</p>}
      {evidence?.suggestion && <p className="text-xs text-fg-muted">{evidence?.suggestion}</p>}
      {!!entry.attempts?.length && <><p className="text-xs text-fg-muted">尝试记录</p><ol className="text-xs text-fg-muted">{entry.attempts.map(attempt => <li key={attempt.number}>第 {attempt.number} 次：{attempt.error?.message ?? '已结束'}</li>)}</ol></>}
    </div>}
  </div>
}

function ChatToolGroup({ entries, handoffs, runId, api, onProgress }: {
  entries: readonly ToolEntry[]; handoffs: ReadonlyMap<string, ChatApprovalHandoff>; runId: string; api: AgentConversationAdapter; onProgress(): void
}) {
  const [expandedPreference, setExpanded] = useState<boolean>()
  const regionId = useId()
  const toggle = useRef<HTMLButtonElement>(null)
  const body = useRef<HTMLDivElement>(null)
  const grouped = entries.length > 1
  const expanded = expandedPreference ?? entries.some(entry => handoffs.has(entry.id))
  const visible = !grouped || expanded
  const counts = new Map<string, number>()
  for (const entry of entries) {
    const status = toolStatus(entry)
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
        setExpanded(!expanded)
      }}>
      <span className="chat-tool-group-title">工具调用（{entries.length}）</span>
      <span className="chat-tool-count">{summary.map(item => <span key={item}>{item}</span>)}</span>
    </ChatDisclosureTrigger>}
    <div ref={body} id={regionId} className="chat-tool-group-entries" hidden={!visible}>
      {entries.map(entry => <ChatTool key={entry.id} entry={entry} handoff={handoffs.get(entry.id)} runId={runId} api={api} onProgress={onProgress} visible={visible} />)}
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

export function ChatTimeline({ timeline, answer, active, stopped, stopping, api, onProgress, showPlan = true, handoffs }: {
  timeline: AgentChatTimelineSnapshot; showPlan?: boolean; answer?: AgentMessage; active: boolean; stopped: boolean; stopping?: boolean; api: AgentConversationAdapter; onProgress(): void
  handoffs?: readonly ChatApprovalHandoff[]
}) {
  const hasFinal = timeline.entries.some(entry => entry.kind === 'content' && entry.modelRequestId === timeline.finalResponseId)
  const result = timeline.done && timeline.terminalResult && (!stopped || timeline.terminalResult.report) ? timeline.terminalResult.content : !stopped && answer?.origin === 'runtime' ? answer.content : undefined
  const modelAnswer = answer?.origin === 'runtime' || result ? undefined : answer
  const entries = [...timeline.entries]
  const handoffByEntry = new Map<string, ChatApprovalHandoff>()
  for (const handoff of handoffs ?? []) {
    const operation = handoff.operation
    const id = `${operation.modelRequestId}:tool:${operation.modelCallId}`
    const existing = entries.find(entry => entry.kind === 'tool' &&
      entry.modelRequestId === operation.modelRequestId && entry.modelCallId === operation.modelCallId)
    if (existing) handoffByEntry.set(existing.id, handoff)
    else if (!timeline.done) {
      // 确认卡和时间线独立回读。时间线尚未出现该提议时，沿用服务端的条目身份。
      entries.push({ id, kind: 'tool', modelRequestId: operation.modelRequestId, modelCallId: operation.modelCallId,
        callIndex: operation.callIndex, requestIndex: 0, tool: operation.capability.name, startedAt: operation.createdAt,
        argumentsJson: operation.argumentsJson, status: 'waiting-approval', truncated: false })
      handoffByEntry.set(id, handoff)
    }
  }
  const groups = groupTimelineEntries(entries)
  const current = groups.at(-1)
  useLayoutEffect(onProgress, [timeline.done, result, onProgress])
  return <div className="chat-timeline" aria-label="回复过程">
    {groups.map(entry => {
      if (Array.isArray(entry)) return <ChatToolGroup key={entry[0]!.id} entries={entry} handoffs={handoffByEntry} runId={timeline.runId} api={api} onProgress={onProgress} />
      if (entry.kind === 'user-input') return <ChatUserInputSummary key={entry.id} request={entry.userInput} />
      const final = entry.kind === 'content' && entry.modelRequestId === timeline.finalResponseId && modelAnswer
      const hasBody = timeline.entries.some(item => item.kind === 'content' && item.modelRequestId === entry.modelRequestId)
      return <ChatTextSegment key={entry.id} entry={entry} text={final ? modelAnswer.content : entry.text} active={active && !stopping} copyable={!!final}
        thinking={active && !stopped && !stopping && entry === current && entry.kind === 'reasoning' && entry.status === 'running'}
        quarantined={final ? modelAnswer.quarantined : undefined} showIncomplete={entry.incomplete && !stopped && (entry.kind === 'content' || !hasBody)} onProgress={onProgress} />
    })}
    {modelAnswer && !hasFinal && timeline.done && <article className="chat-message chat-message-assistant" aria-label="助手回复">
      <div className="chat-message-body"><ChatMarkdown text={modelAnswer.content} />
        {modelAnswer.quarantined && <p className="mt-2 text-xs text-danger">此回复包含未核实或已撤回的资料。</p>}
      </div><ChatMessageCopy value={modelAnswer.content} noun="回复内容" />
    </article>}
    {!result && timeline.done && (timeline.status === 'failed' || timeline.status === 'interrupted') && !!timeline.error?.message &&
      <p role="status" className={`text-xs ${timeline.status === 'failed' ? 'text-danger' : 'text-fg-muted'}`}>运行未完成：{timeline.error.message}</p>}
    {stopped && <p role="status" className="text-xs text-fg-muted">已停止</p>}
    {showPlan && <ChatPlan budgetStopped={!!timeline.budgetStop} plan={timeline.plan} status={timeline.status} stopping={stopping} onProgress={onProgress} />}
    {result && <ChatRuntimeResult content={result} />}
    <ChatRecovery timeline={timeline} api={api} />
    {timeline.status === 'recovery-required' && timeline.error?.code === 'continuous-policy-frozen' && <p role="status" className="text-sm text-fg-muted">{timeline.error.message}</p>}
  </div>
}
