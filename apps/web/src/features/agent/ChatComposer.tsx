import { useRef, type ClipboardEvent, type DragEvent, type RefObject } from 'react'
import { useShallow } from 'zustand/react/shallow'
import { Link } from 'react-router'
import { AGENT_COMPOSER_FILE_ACCEPT } from '../../adapters/local/agentTextFiles'
import { GooeySelect } from '../../components/GooeySelect'
import { IconButton } from '../../components/IconButton'
import { Brain, Hand, ShieldAlert, ShieldCheck, Square, type IconComponent } from '../../components/icons'
import { LoadingOrb } from '../../components/LoadingOrb'
import { RefreshButton } from '../../components/RefreshState'
import type { useImeEnterGuard } from '../../components/useImeEnterGuard'
import type { AgentChatPermissionMode, AgentConversationAdapter } from '../../contracts/agentChat'
import { useAgentChatStore } from '../../stores/agentChatStore'
import { ChatApprovals, showChatApproval, type ChatApprovalState } from './ChatApprovals'
import { ChatAttachment } from './ChatAttachment'
import { ChatAttachButton, ChatEditorFrame, ChatSendButton } from './ChatEffects'
import { ChatPlan } from './ChatPlan'
import { ChatUserInput } from './ChatUserInput'
import { ChatUsageIndicator } from './ChatUsageIndicator'
import { reasoningLabel, type ChatModelOption, type useChatModels } from './useChatModels'

const PERMISSION_MODES: readonly { value: AgentChatPermissionMode; label: string; description: string; Icon: IconComponent }[] = [
  { value: 'ask', label: '请求批准', description: '需要批准的操作，按服务端规则请求确认。', Icon: Hand },
  { value: 'assist', label: '帮我批准', description: '自动批准可恢复的工作区写入，以及无宿主写权限、无出网的隔离执行。', Icon: ShieldCheck },
  { value: 'full', label: '完全开放', description: '已开放的面板工具自动执行。宿主机终端变更与脚本仍需逐次确认。', Icon: ShieldAlert },
]

type Props = {
  api: AgentConversationAdapter
  approvals?: ChatApprovalState
  chat: Pick<ReturnType<typeof useAgentChatStore.getState>,
    'session' | 'run' | 'inputError' | 'uploadingAttachments' | 'refreshing' | 'sending' | 'restoringAttachments' |
    'remoteSession' | 'refresh' | 'stop' | 'setUserInputAnswer' | 'answerUserInput' | 'removeAttachment' |
    'setDraft' | 'setPermissionMode' | 'setModel' | 'setReasoningLevel'>
  input: RefObject<HTMLTextAreaElement | null>
  model?: ChatModelOption
  models: readonly ChatModelOption[]
  status: ReturnType<typeof useChatModels>['status']
  reasoningLevels: ChatModelOption['reasoningLevels']
  reasoningLevel: string
  readError?: string | null
  retryReadLabel: string
  retryReads: () => void
  liveRunId?: string
  waitingInput: boolean
  stopping: boolean
  finalizing: boolean
  restoring: boolean
  attachmentsLocked: boolean
  controls: ReturnType<typeof useImeEnterGuard> & {
    preferencesLocked: boolean
    canSend: boolean
    send: () => void
    dragFiles: (event: DragEvent<HTMLElement>) => void
    dropFiles: (event: DragEvent<HTMLElement>, editing?: boolean) => void
    pasteFiles: (event: ClipboardEvent<HTMLTextAreaElement>, editing?: boolean) => void
    addFiles: (files: File[]) => void
    followContent: () => void
  }
}

function CurrentUsage({ runId }: { runId?: string }) {
  const timeline = useAgentChatStore(useShallow(state => {
    const snapshot = runId ? state.timelines[runId] : undefined
    return snapshot && { usage: snapshot.usage, contextUsage: snapshot.contextUsage, cacheHitUsage: snapshot.cacheHitUsage }
  }))
  return <ChatUsageIndicator timeline={timeline} />
}

function CurrentPlan({ chat, stopping, followContent }: Pick<Props, 'chat' | 'stopping'> & { followContent(): void }) {
  const { session, run } = chat
  const id = session?.remote?.runId
  const plan = useAgentChatStore(state => id ? state.timelines[id]?.plan : undefined)
  const budgetStop = useAgentChatStore(state => id ? state.timelines[id]?.budgetStop : undefined)
  const status = useAgentChatStore(state => id ? state.timelines[id]?.status : undefined)
  return <ChatPlan plan={plan ?? (run?.id === id ? run?.plan : undefined)} budgetStopped={!!(budgetStop ?? run?.budgetStop)}
    status={status ?? run?.status ?? 'queued'} stopping={stopping} onProgress={followContent} />
}

export function ChatComposer({ api, chat, approvals, input, model, models, status, reasoningLevels, reasoningLevel, readError, retryReadLabel,
  retryReads, liveRunId, waitingInput, stopping, finalizing, restoring, attachmentsLocked, controls }: Props) {
  const session = chat.session
  const run = chat.run
  const fileInput = useRef<HTMLInputElement>(null)
  const { guardProps, isImeKey, preferencesLocked, canSend, send, dragFiles, dropFiles, pasteFiles, addFiles, followContent } = controls
  const inputEntry = useAgentChatStore(state => waitingInput && run
    ? state.timelines[run.id]?.entries.find(entry => entry.kind === 'user-input' && entry.userInput.status === 'pending') : undefined)
  const inputRequest = inputEntry?.kind === 'user-input' ? inputEntry.userInput : undefined
  const inputDraft = session?.userInput?.id === inputRequest?.id ? session?.userInput : undefined
  const permissionMode = PERMISSION_MODES.find(mode => mode.value === session?.permissionMode) ?? PERMISSION_MODES[0]!
  const PermissionIcon = permissionMode.Icon
  /** 模型标识与设置页的「模型 ID」列同一口径；服务名放副行，不占触发器宽度。 */
  const modelOptions = models.map(item => {
    const duplicate = models.some(other => other.id !== item.id && other.model === item.model)
    return { value: item.id, label: duplicate ? `${item.model} · ${item.serviceName}` : item.model,
      description: duplicate ? undefined : item.serviceName }
  })
  const modelSelectionLocked = status !== 'ready' || preferencesLocked
  const modelUnavailable = api.available && status === 'ready' && !chat.restoringAttachments && !restoring && (!models.length || (session?.remote && !model))
  const inputHints = [
    modelUnavailable ? '请选择支持文本与工具调用的可用模型，或前往设置添加模型。' : null,
    !api.available ? '当前为本地演示，请在已连接后端的面板中使用聊天。' : null,
    session?.attachments.length && !session.draft.trim() && model?.supportsImage ? '请输入问题或说明后发送。' : null,
    session?.attachments.length && model && !model.supportsImage ? '当前模型不支持图片输入，请移除附件或切换支持图片的模型。' : null,
    session?.attachments.some(attachment => !attachment.serverId) ? '存在旧版本添加、尚未上传的附件，请移除后重新添加。' : null,
  ].filter(Boolean)
  const showApprovals = approvals && (
    approvals.approvals.some(approval => showChatApproval(approval, approvals.handoffs[approval.id])) ||
    (!Object.keys(approvals.handoffs).length && !approvals.acting)
  )
  return <div className="chat-compose-area">
    {chat.inputError && <p role="alert" className="mb-3 text-xs text-danger">{chat.inputError}</p>}
    {inputHints.length > 0 && <div role="status" className="mb-3 space-y-1 text-xs text-fg-muted">{[...new Set(inputHints)].map(hint => <p key={hint}>{hint}</p>)}</div>}
    {stopping && <p role="status" className="mb-3 text-xs text-fg-muted">正在停止…</p>}
    {chat.uploadingAttachments && <p role="status" className="mb-3 flex items-center gap-2 text-xs text-fg-muted"><LoadingOrb size={13} />正在处理文件…</p>}
    {readError && <div className="mb-3 flex items-start justify-between gap-3 text-xs text-danger">
      <p role="alert">{readError}</p>
      <RefreshButton label={retryReadLabel} busy={chat.refreshing || status === 'loading'} onPress={retryReads} />
    </div>}
    {modelUnavailable && <div className="mb-3 text-right text-xs text-fg-muted"><Link className="underline underline-offset-4 hover:text-fg" to="/settings?tab=models">前往设置添加模型</Link></div>}

    <CurrentPlan key={`${session?.id}:${session?.remote?.runId}`} chat={chat} stopping={stopping} followContent={followContent} />
    {showApprovals ? <ChatApprovals key={run?.id} state={approvals} onChanged={() => void chat.refresh(api, undefined, [])} onCancel={() => void chat.stop(api)} /> : inputRequest ? <ChatUserInput key={`${session?.id}:${inputRequest.id}`} request={inputRequest} answers={inputDraft?.answers ?? {}}
      submitting={chat.sending || stopping} pending={!!inputDraft?.pending}
      onAnswer={(questionId, answer) => chat.setUserInputAnswer(inputRequest, questionId, answer)}
      onSubmit={() => void chat.answerUserInput(api, inputRequest)} onCancel={() => void chat.stop(api)} /> :
    <ChatEditorFrame><form className="chat-composer panel-surface" {...guardProps} onSubmit={event => { event.preventDefault(); if (!isImeKey()) send() }} aria-label="消息输入框" onDragOver={dragFiles} onDrop={event => dropFiles(event)}>
      {!!session?.attachments.length && <ul aria-label="本地附件" className="hover-scrollbar flex max-h-52 flex-wrap gap-2 overflow-y-auto px-4 pt-4">
        {session.attachments.map(attachment => <ChatAttachment key={attachment.id} attachment={attachment}
          onRemove={chat.sending || session.pending ? undefined : () => chat.removeAttachment(attachment.id)} />)}
      </ul>}
      <label htmlFor="agent-message" className="sr-only">发送给 Ely 的消息</label>
      <textarea
        id="agent-message" ref={input} value={session?.draft ?? ''} rows={2}
        placeholder={restoring ? '正在读取会话…' : '向 Ely 发送消息…'} className="chat-textarea hover-scrollbar"
        disabled={!session || chat.restoringAttachments || chat.sending || !!session.pending}
        onChange={event => chat.setDraft(event.target.value)}
        onPaste={event => pasteFiles(event)}
        onKeyDown={event => { if (event.key === 'Enter' && !event.shiftKey && !isImeKey(event)) { event.preventDefault(); send() } }}
      />
      <input ref={fileInput} type="file" multiple hidden aria-label="选择文件" accept={AGENT_COMPOSER_FILE_ACCEPT} disabled={attachmentsLocked} onChange={event => {
        const files = Array.from(event.target.files ?? [])
        event.target.value = ''
        if (files.length) addFiles(files)
      }} />
      <div className="chat-composer-tools">
        <ChatAttachButton onPress={() => fileInput.current?.click()} disabled={attachmentsLocked || !api.available} />
        <div className="chat-permission" data-mode={permissionMode.value} title={`${permissionMode.label}：${permissionMode.description}`}>
          {/* 说明较长：面板加宽到 336px，最短的一条说明正好排成一行，不再只剩两三个字折行。 */}
          <GooeySelect portal ariaLabel="权限模式" width={336} value={permissionMode.value} onSelect={chat.setPermissionMode}
            items={PERMISSION_MODES.map(({ Icon, ...mode }) => ({ ...mode, icon: <Icon size={16} className={mode.value === 'full' ? 'text-danger' : undefined} /> }))}
            leadingIcon={<PermissionIcon size={16} aria-hidden />}
            disabled={preferencesLocked} triggerClassName="chat-select chat-permission-select" />
        </div>
        <div className="chat-model">
          <CurrentUsage key={session?.id} runId={session?.remote?.runId} />
          <GooeySelect portal align="end" ariaLabel="选择模型" value={model?.id} onSelect={chat.setModel}
            items={modelOptions}
            fallbackLabel={status === 'loading' ? '加载模型…' : status === 'error' ? '模型不可用' : '选择模型'}
            disabled={modelSelectionLocked} triggerClassName="chat-select chat-model-select" />
        </div>
        {reasoningLevels.length > 0 && <GooeySelect portal align="end" ariaLabel="选择思考等级" value={reasoningLevel}
          items={reasoningLevels.map(level => ({ value: level, label: reasoningLabel(level) }))}
          onSelect={chat.setReasoningLevel}
          disabled={modelSelectionLocked} leadingIcon={<Brain size={16} aria-hidden />}
          triggerClassName="chat-select chat-reasoning-select" className="shrink-0" />}
        {chat.sending
          ? <IconButton label="正在发送消息" disabled busy className="chat-send chat-pending"><LoadingOrb size={18} /></IconButton>
          : liveRunId && !finalizing && !chat.remoteSession?.activeWorkflowId
          ? <IconButton label={stopping ? '正在停止' : '停止回复'} onPress={() => void chat.stop(api)} disabled={stopping} className="chat-send chat-stop"><Square size={16} fill="currentColor" aria-hidden /></IconButton>
          : <ChatSendButton label={session?.pending && !session.pending.input.replaceMessageId ? '重试发送' : '发送消息'} onPress={send} disabled={!canSend} />}
      </div>
    </form></ChatEditorFrame>}
  </div>
}
