import type { AgentApproval } from '@elysian/contracts'
import { Check, ShieldAlert, Square, X } from '../../components/icons'
import { useFeedbackMessage } from '../../components/useFeedbackMessage'
import { RuntimeAccessCard } from '../../components/RuntimeAccessCard'
import { ApprovalCard, ApprovalDetails } from '../../components/ApprovalCard'
import { Button } from '../../components/Button'
import type { ChatApprovalHandoff, createChatApprovalsStore } from '../../stores/chatApprovalsStore'

export type ChatApprovalState = ReturnType<ReturnType<typeof createChatApprovalsStore>['getState']>

export function showChatApproval(approval: AgentApproval, handoff?: ChatApprovalHandoff) {
  return approval.kind !== 'workflow-gate' && approval.status === 'pending' && !handoff
}

export function ChatApprovals({ state, onChanged, onCancel }: { state: ChatApprovalState; onChanged(): void; onCancel(): void }) {
  const { errorMessage, acting, status, handoffs, pending, load, decide, decideAccess } = state
  const approvals = state.approvals.filter(approval => showChatApproval(approval, handoffs[approval.id]))
  const loading = status === 'loading'
  useFeedbackMessage(errorMessage)
  return <section aria-label="待审批操作" className="hover-scrollbar mb-3 max-h-[min(65dvh,36rem)] min-w-0 space-y-2 overflow-y-auto py-1 text-xs">
    <h2 className="flex items-center gap-2 px-1 text-sm font-medium text-fg-muted"><ShieldAlert size={16} aria-hidden />待审批操作</h2>
    {loading && <p role="status" className="text-fg-muted">正在读取审批…</p>}
    {errorMessage && <Button variant="link" type="button" className="underline" disabled={acting} onClick={load}>重新读取审批</Button>}
    {!loading && !errorMessage && !approvals.length && <p className="text-fg-muted">暂无待审批操作。</p>}
    {approvals.map(approval => {
      const operation = approval.operation
      const host = operation.hostPlan
      const grant = operation.execution?.grant
      const targetLabel = approval.target && [approval.target.label, ...approval.target.notes].join(' · ')
      if (approval.access) return <RuntimeAccessCard key={approval.id} title={operation.capability.source === 'mcp' ? operation.capability.originalName ?? operation.capability.name : operation.capability.name} access={approval.access} operation={operation} targetLabel={targetLabel}
        busy={acting || loading || !!errorMessage} pending={!acting && status === 'ready' ? pending[approval.id] : undefined} onDecision={decision => void decideAccess(approval, decision, onChanged)} onCancel={onCancel} />
      return <ApprovalCard key={approval.id} title={operation.capability.name} operation={operation} targetLabel={targetLabel}>
        {host && <section aria-label="宿主机执行计划" className="min-w-0 space-y-2 wrap-anywhere">
          <p className="font-medium">{host.user} · {host.target}{host.background && ' · 后台运行'}</p>
          <p className="whitespace-pre-wrap text-danger">{host.impact}</p>
          <pre className="whitespace-pre-wrap font-mono" dir="ltr">{host.script ?? host.command}</pre>
          <p>执行参数 <code dir="ltr">{JSON.stringify(host.argv)}</code></p>
          {host.after !== undefined && <div className="space-y-1">
            <p>变更前</p><pre className="whitespace-pre-wrap text-fg-muted">{host.before ?? '空或不存在'}</pre>
            <p>变更后</p><pre className="whitespace-pre-wrap">{host.after}</pre>
          </div>}
          <p className="text-xs text-fg-muted">仅限本次操作，有效至 {new Date(approval.expiresAt).toLocaleString()}</p>
        </section>}
        {operation.capability.name === 'host_process_cancel' && <p>停止当前任务中以 ely-agent 运行的进程及其子进程 <code>{operation.argumentsJson}</code>，有效至 {new Date(approval.expiresAt).toLocaleString()}</p>}
        {!!operation.resourceClaims?.length && <ul aria-label="操作目标" className="space-y-1 font-mono">{operation.resourceClaims.map((claim, index) => <li key={index} className="wrap-anywhere">{claim.kind} / {claim.authority} / {claim.key} · {claim.access}{claim.subtree && ' · 含子项'}</li>)}</ul>}
        {grant && !!(grant.directories.length || grant.network.length) && <div className="space-y-1 text-sm leading-5 wrap-anywhere">
          <h4 className="font-medium">授权范围</h4>
          {grant.directories.map((directory, index) => <code key={directory.path} className="block text-xs">{directory.path} → /grants/{index} · {directory.access}</code>)}
          {grant.network.map(endpoint => <code key={`${endpoint.host}:${endpoint.port}`} className="block text-xs">{endpoint.scheme}://{endpoint.host}:{endpoint.port}</code>)}
        </div>}
        {(!host && operation.capability.name !== 'host_process_cancel' && !operation.capability.readOnly && (operation.capability.source === 'builtin' || grant?.directories.some(d => d.access === 'rw'))) && <p className="text-xs text-danger">可能产生不可回滚的外部修改或删除。</p>}
        <ApprovalDetails operation={operation} runtimeDetails={
          <div className="space-y-2">
            <p>任务工作区 v{operation.workspaceRevision}</p>
            {operation.execution && <code className="block">{operation.execution.profile.image}</code>}
          </div>} />
        {operation.fileChanges?.map(change => <div key={change.path} aria-label={`文件变更 ${change.path}`} className="min-w-0 border-t border-line pt-2">
          <code className="block break-all font-medium">{change.path}</code>
          <div className="mt-2 grid min-w-0 gap-2 sm:grid-cols-2">{(['before', 'after'] as const).map(side => {
            const content = change[side]
            return <div key={side} className="min-w-0"><p className="mb-1 text-fg-muted">{side === 'before' ? '修改前' : '修改后'}</p>{!content ? <p className="text-fg-muted">不存在</p> : <>
              <p className="break-all font-mono text-fg-muted">{content.bytes !== undefined && `${content.bytes} B · `}{content.digest}</p>
              {content.text === undefined ? <p className="mt-1 text-fg-muted">{content.bytes === undefined ? '未保存对应版本的读取回执，按摘要核对。' : '较大或非文本文件，按摘要核对。'}</p> : <pre className="hover-scrollbar mt-1 max-h-40 overflow-auto whitespace-pre-wrap break-all bg-surface-raised p-2 font-mono">{content.text || '空文件'}</pre>}
            </>}</div>
          })}</div>
        </div>)}
        <div className="flex flex-wrap items-center gap-2 border-t border-line pt-3">
          <Button variant="primary" type="button" disabled={acting || loading || !!errorMessage || approval.status !== 'pending'} onClick={() => void decide(approval, 'approved', onChanged)} leftIcon={<Check size={14} aria-hidden />}>批准</Button>
          <Button variant="destructive" type="button" disabled={acting || loading || !!errorMessage || approval.status !== 'pending'} onClick={() => void decide(approval, 'denied', onChanged)} leftIcon={<X size={14} aria-hidden />}>拒绝</Button>
          <Button variant="outline" type="button" disabled={acting} onClick={onCancel} leftIcon={<Square size={12} aria-hidden />} className="sm:ml-auto">取消本轮</Button>
        </div>
      </ApprovalCard>
    })}
  </section>
}
