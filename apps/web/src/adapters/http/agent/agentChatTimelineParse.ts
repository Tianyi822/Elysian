import { parseContinuousFields, parseExecutionEvidence, parseRecovery, parseRecoveryFailure, parseRunReport, parseAttempts } from './agentRecoveryParse'
import { RUNTIME_RUN_STATUSES, type AgentTaskProgress, type AgentResourceWait, type AgentChatCacheHitUsage, type AgentChatContextBreakdown, type AgentChatContextUsage, type AgentChatTimelineEntry, type AgentChatTimelineSnapshot, type AgentChatToolStatus, type RuntimeCall, type RuntimeJSONValue, type RuntimeRunStatus, type RuntimeUsage } from '@elysian/contracts'
import { parseRunPlan } from './agentPlanParse'
import { parseBudgetFields } from './agentBudgetParse'
import { parseUserInput } from './agentUserInputParse'

const invalid = () => new Error('Agent 时间线响应格式无效')
const object = (value: unknown): Record<string, unknown> => {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw invalid()
  return value as Record<string, unknown>
}
const string = (value: unknown): string => { if (typeof value !== 'string') throw invalid(); return value }
const optional = (value: unknown) => value === undefined ? undefined : string(value)
const integer = (value: unknown): number => { if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < 0) throw invalid(); return value }
const boolean = (value: unknown): boolean => { if (typeof value !== 'boolean') throw invalid(); return value }
const status = (value: unknown): RuntimeRunStatus => {
  if (!(RUNTIME_RUN_STATUSES as readonly unknown[]).includes(value)) throw invalid()
  return value as RuntimeRunStatus
}
const failure = parseRecoveryFailure
const usage = (value: unknown): RuntimeUsage => {
  const row = object(value)
  const out: RuntimeUsage = { calls: integer(row.calls), resultBytes: integer(row.resultBytes) }
  for (const key of ['modelRequests', 'tokens', 'estimatedTokens', 'actualTokens', 'cachedTokens'] as const) {
    if (row[key] !== undefined) out[key] = integer(row[key])
  }
  return out
}
const cacheHitUsage = (value: unknown): AgentChatCacheHitUsage => {
  const row = object(value)
  const inputTokens = integer(row.inputTokens)
  const cachedTokens = integer(row.cachedTokens)
  if (cachedTokens > inputTokens) throw invalid()
  return { inputTokens, cachedTokens }
}
const contextBreakdown = (value: unknown): AgentChatContextBreakdown => {
  const row = object(value)
  const out = { messages: integer(row.messages), systemTools: integer(row.systemTools), other: integer(row.other),
    skills: integer(row.skills), systemPrompt: integer(row.systemPrompt), mcpTools: integer(row.mcpTools) }
  if (!Number.isSafeInteger(Object.values(out).reduce((sum, count) => sum + count, 0))) throw invalid()
  return out
}
const contextUsage = (value: unknown): AgentChatContextUsage => {
  const row = object(value)
  const modelRequestId = string(row.modelRequestId)
  const model = string(row.model)
  const contextTokens = integer(row.contextTokens)
  if (!modelRequestId || !model) throw invalid()
  return { modelRequestId, model, contextTokens,
    ...(row.totalTokens === undefined ? {} : { totalTokens: integer(row.totalTokens) }),
    ...(row.estimatedBreakdown === undefined ? {} : { estimatedBreakdown: contextBreakdown(row.estimatedBreakdown) }) }
}
const toolStatuses: readonly AgentChatToolStatus[] = ['planned', 'waiting-input', 'waiting-approval', 'waiting-resource', 'waiting-task', 'running', 'succeeded', 'failed', 'cancelled', 'unknown', 'denied', 'expired', 'revoked', 'not-executed']

function taskProgress(value: unknown): AgentTaskProgress {
  const row = object(value)
  if (row.state !== 'running' && row.state !== 'unknown') throw invalid()
  const progress: AgentTaskProgress = { state: row.state, message: string(row.message),
    ...(row.updatedAt === undefined ? {} : { updatedAt: string(row.updatedAt) }),
    ...(row.layerId === undefined ? {} : { layerId: string(row.layerId) }) }
  if (row.currentBytes !== undefined || row.totalBytes !== undefined) {
    const current = row.currentBytes, total = row.totalBytes
    if (!progress.layerId || typeof current !== 'number' || typeof total !== 'number' ||
      !Number.isFinite(current) || !Number.isFinite(total) || current < 0 || total <= 0 ||
      current > total || total > Number.MAX_SAFE_INTEGER) throw invalid()
    progress.currentBytes = current
    progress.totalBytes = total
  }
  return progress
}

function resourceWait(value: unknown): AgentResourceWait {
  const row = object(value)
  const wait = { resource: string(row.resource), runId: optional(row.runId), operationId: optional(row.operationId),
    since: string(row.since), elapsedSeconds: integer(row.elapsedSeconds), message: string(row.message), unknown: boolean(row.unknown) }
  if (wait.elapsedSeconds < 0 || wait.resource.length > 512 || !Number.isFinite(Date.parse(wait.since))) throw invalid()
  return wait
}

function blockingRecovery(value: unknown): NonNullable<AgentChatTimelineSnapshot['blockingRecovery']> {
  if (!Array.isArray(value)) throw invalid()
  const seen = new Set<string>()
  return value.map(item => {
    const row = object(item)
    const leaseId = row.leaseId === undefined ? undefined : string(row.leaseId)
    const blocker = { runId: string(row.runId), operationId: string(row.operationId), ...(leaseId === undefined ? {} : { leaseId }), tool: string(row.tool), message: string(row.message), verifiable: boolean(row.verifiable) }
    const identity = leaseId === undefined ? blocker.operationId : `lease:${leaseId}`
    if (leaseId === undefined ? !blocker.runId.trim() || !blocker.operationId.trim() : !leaseId.trim() || leaseId.length > 128 || !!blocker.operationId || blocker.verifiable) throw invalid()
    if (blocker.runId.length > 128 || blocker.operationId.length > 128 ||
      (blocker.verifiable && !blocker.tool.trim()) || blocker.tool.length > 128 || !blocker.message.trim() || blocker.message.length > 512 || seen.has(identity)) throw invalid()
    seen.add(identity)
    return blocker
  })
}

export function parseChatTimeline(value: unknown, runId: string): AgentChatTimelineSnapshot {
  const row = object(value)
  if (row.runId !== runId || !Array.isArray(row.entries)) throw invalid()
  const seen = new Set<string>()
  const requests = new Map<number, string>()
  let previousIndex = -1
  let previousOrder = -1
  const entries = row.entries.map((value): AgentChatTimelineEntry => {
    const entry = object(value)
    const base = { id: string(entry.id), modelRequestId: string(entry.modelRequestId), requestIndex: integer(entry.requestIndex), startedAt: string(entry.startedAt), endedAt: optional(entry.endedAt) }
    const order = entry.kind === 'reasoning' ? 0 : entry.kind === 'content' ? 1 : 2 + integer(entry.callIndex)
    if (!base.id || !base.modelRequestId || seen.has(base.id) || base.requestIndex < previousIndex ||
      (base.requestIndex === previousIndex && order <= previousOrder) ||
      (requests.has(base.requestIndex) && requests.get(base.requestIndex) !== base.modelRequestId)) throw invalid()
    seen.add(base.id)
    requests.set(base.requestIndex, base.modelRequestId)
    previousIndex = base.requestIndex
    previousOrder = order
    if (entry.kind === 'reasoning' || entry.kind === 'content') {
      return { ...base, kind: entry.kind, text: string(entry.text), status: status(entry.status), incomplete: boolean(entry.incomplete) }
    }
    if (entry.kind === 'user-input') {
      const userInput = parseUserInput(entry.userInput, runId)
      if (userInput.modelRequestId !== base.modelRequestId || userInput.modelCallId !== entry.modelCallId || userInput.callId !== entry.callId) throw invalid()
      return { ...base, kind: 'user-input', userInput }
    }
    if (entry.kind !== 'tool' || !(toolStatuses as readonly unknown[]).includes(entry.status)) throw invalid()
    return { ...base, kind: 'tool', tool: string(entry.tool), modelCallId: string(entry.modelCallId), callIndex: integer(entry.callIndex),
      ...(entry.attempts === undefined ? {} : { attempts: parseAttempts(entry.attempts) }), argumentsJson: string(entry.argumentsJson), callId: optional(entry.callId), status: entry.status as AgentChatToolStatus, error: failure(entry.error), truncated: boolean(entry.truncated),
      ...(entry.progress === undefined ? {} : { progress: taskProgress(entry.progress) }),
      ...(entry.resourceWait === undefined ? {} : { resourceWait: resourceWait(entry.resourceWait) }) }
  })
  const finalResponseId = optional(row.finalResponseId)
  const terminalResult = row.terminalResult === undefined ? undefined : (() => {
    const result = object(row.terminalResult)
    if ((result.origin !== 'runtime' && result.origin !== 'model') || !string(result.content).trim() || !row.done || !['failed', 'interrupted', 'cancelled'].includes(String(row.status))) throw invalid()
    return { origin: result.origin, content: string(result.content), ...(result.report === undefined ? {} : { report: parseRunReport(result.report) }) } as const
  })()
  if (finalResponseId && !entries.some(entry => entry.kind === 'content' && entry.modelRequestId === finalResponseId)) throw invalid()
  return { ...(row.recovery === undefined ? {} : { recovery: parseRecovery(row.recovery) }), runId, status: status(row.status), done: boolean(row.done), finalResponseId, entries,
    ...parseContinuousFields(row),
 ...parseBudgetFields(row, runId),
    ...(row.blockingRecovery === undefined ? {} : { blockingRecovery: blockingRecovery(row.blockingRecovery) }),
    ...(terminalResult === undefined ? {} : { terminalResult }),
    ...(row.plan === undefined ? {} : { plan: parseRunPlan(row.plan) }),
    ...(row.error === undefined ? {} : { error: failure(row.error) }),
    ...(row.usage === undefined ? {} : { usage: usage(row.usage) }),
    ...(row.contextUsage === undefined ? {} : { contextUsage: contextUsage(row.contextUsage) }),
    ...(row.cacheHitUsage === undefined ? {} : { cacheHitUsage: cacheHitUsage(row.cacheHitUsage) }) }
}

export function parseChatCall(value: unknown, runId: string): RuntimeCall {
  const row = object(value)
  if (row.runId !== runId) throw invalid()
  return { ...(row.evidence === undefined ? {} : { evidence: parseExecutionEvidence(row.evidence) }), ...(row.attempts === undefined ? {} : { attempts: parseAttempts(row.attempts) }), id: string(row.id), runId, tool: string(row.tool), status: status(row.status), stepIndex: integer(row.stepIndex),
    startedAt: optional(row.startedAt), endedAt: optional(row.endedAt), argumentsJson: optional(row.argumentsJson),
    args: row.args == null ? {} : object(row.args) as Readonly<Record<string, RuntimeJSONValue>>,
    result: row.result as RuntimeJSONValue | undefined, error: failure(row.error), truncated: boolean(row.truncated),
    operationId: optional(row.operationId), modelRequestId: optional(row.modelRequestId), modelCallId: optional(row.modelCallId) }
}
