import { Fragment, memo, useMemo, type ClipboardEvent, type DragEvent, type RefObject } from 'react'
import { ButtonPressFeedback } from '../../components/Button'
import { IconButton } from '../../components/IconButton'
import { Bot, Image as ImageIcon, Pencil, X } from '../../components/icons'
import type { useImeEnterGuard } from '../../components/useImeEnterGuard'
import type { AgentConversationAdapter } from '../../contracts/agentChat'
import { useShallow } from 'zustand/react/shallow'
import { chatRunFailure, useAgentChatStore } from '../../stores/agentChatStore'
import { ChatMessageAttachments } from './ChatMessageAttachments'
import { ChatEditorFrame, ChatSendButton } from './ChatEffects'
import { ChatMessageCopy } from './ChatMessageCopy'
import { ChatResponse } from './ChatResponse'
import { ChatSwitchNotice, chatSwitchNotice } from './ChatSwitchNotice'
import { ChatTimeline } from './ChatTimeline'
import type { ChatApprovalState } from './ChatApprovals'
import type { ChatModelOption } from './useChatModels'

type Props = {
  api: AgentConversationAdapter
  approvalRunId: string
  approvals: Pick<ChatApprovalState, 'handoffs' | 'recheck' | 'retry'>
  model?: ChatModelOption
  history: RefObject<HTMLDivElement | null>
  following: RefObject<boolean>
  followContent: () => void
  liveRunId?: string
  waitingForMessage: boolean
  waitingInput: boolean
  busy: boolean
  restoring: boolean
  finalizing: boolean
  stopping: boolean
  editor?: ReturnType<typeof useImeEnterGuard> & {
    editInput: RefObject<HTMLTextAreaElement | null>
    dragFiles: (event: DragEvent<HTMLElement>) => void
    dropFiles: (event: DragEvent<HTMLElement>, editing?: boolean) => void
    pasteFiles: (event: ClipboardEvent<HTMLTextAreaElement>, editing?: boolean) => void
    canResend: boolean
    resend: () => void
  }
}

export const ChatMessageList = memo(function ChatMessageList({ api, approvalRunId, approvals, model, history, following, followContent, liveRunId,
  waitingForMessage, waitingInput, busy, restoring, finalizing, stopping, editor }: Props) {
  const chat = useAgentChatStore(useShallow(state => ({
    messages: state.messages, outgoingMessage: state.outgoingMessage, syncErrorMessage: state.syncErrorMessage,
    restoringAttachments: state.restoringAttachments,
    sending: state.sending, cancelEdit: state.cancelEdit, setEditText: state.setEditText, editMessage: state.editMessage,
  })))
  const session = useAgentChatStore(useShallow(({ session }) => session && ({
    remote: session.remote, messages: session.messages, editing: session.editing, pending: session.pending,
  })))
  const answers = useMemo(() => {
    const result = new Map<string, (typeof chat.messages)[number]>()
    for (const item of chat.messages) {
      if (item.role === 'assistant' && item.origin !== 'runtime' && !result.has(item.runId)) result.set(item.runId, item)
    }
    return result
  }, [chat.messages])
  const lastUserMessage = chat.messages.filter(message => message.role === 'user').at(-1)
  return <ButtonPressFeedback value={false}><div ref={history} className="chat-history hover-scrollbar" onScroll={event => {
    const element = event.currentTarget
    following.current = element.scrollHeight - element.scrollTop - element.clientHeight < 24
  }}>
    {!chat.messages.length && !chat.outgoingMessage && !waitingForMessage ? <div className="chat-empty">
      {session?.remote ? <>
        <h2 className="text-xl font-medium">{chat.syncErrorMessage ? '会话暂时无法读取' : restoring || chat.restoringAttachments ? '正在读取会话…' : '暂无消息'}</h2>
        {!chat.syncErrorMessage && (restoring || chat.restoringAttachments) && <p className="mt-3 text-sm text-fg-muted">正在加载历史消息。</p>}
      </> : <>
      <Bot size={38} className="mb-5 text-fg-muted" aria-hidden />
      <h2 className="text-2xl font-medium tracking-tight sm:text-[28px]">今天想聊什么？</h2>
      <p className="mt-3 text-sm text-fg-muted">选择模型，向 Ely 发送第一条消息。</p>
      {!!session?.messages.length && <p className="mt-3 text-xs text-fg-muted">本地预览消息未发送给模型。</p>}
      </>}
    </div> : <div className="chat-messages" role="log" aria-label="会话消息">
      {chat.messages.filter(message => message.role === 'user').map((message, index, users) => {
        const active = liveRunId === message.runId
        const editing = session?.editing?.messageId === message.id
        const switchText = chatSwitchNotice(users[index - 1], message)
        return <Fragment key={message.id}>
          {switchText && <ChatSwitchNotice text={switchText} />}
          <article className="chat-message" aria-label="你的消息">
            {editing && editor ? <ChatEditorFrame inline><form className="chat-message-editor panel-surface" aria-label="编辑最后一条消息" {...editor.guardProps} onSubmit={event => { event.preventDefault(); if (!editor.isImeKey()) editor.resend() }} onDragOver={editor.dragFiles} onDrop={event => editor.dropFiles(event, true)}
              onKeyDown={event => {
                if (event.key === 'Escape' && !editor.isImeKey(event)) {
                  event.preventDefault()
                  event.stopPropagation()
                  chat.cancelEdit()
                }
              }}>
              <label htmlFor="agent-edit-message" className="sr-only">编辑消息内容</label>
              <textarea id="agent-edit-message" ref={editor.editInput} value={session.editing!.text} rows={4} className="chat-textarea hover-scrollbar"
                disabled={chat.sending || !!session.pending} onChange={event => chat.setEditText(event.target.value)}
                onPaste={event => editor.pasteFiles(event, true)}
                onKeyDown={event => {
                  if (event.key === 'Enter' && !event.shiftKey && !editor.isImeKey(event)) { event.preventDefault(); editor.resend() }
                }} />
              {!!session.editing!.attachments?.length && (() => {
                const editing = session.editing!
                const original = chat.messages.find(message => message.id === editing.messageId)
                return <ul aria-label="随重发发送的图片" className="flex flex-wrap gap-2 px-1 pt-2">
                  <li className="w-full text-xs text-fg-muted">图片将随重发一并发送</li>
                  {editing.attachments!.map(ref => <li key={ref.id} className="flex items-center gap-2 rounded-lg border border-border px-2 py-1 text-xs text-fg-muted">
                    <ImageIcon size={14} aria-hidden /><span className="max-w-40 truncate">{original?.attachments?.find(attachment => attachment.id === ref.id)?.name ?? '图片'}</span>
                  </li>)}
                </ul>
              })()}
              <div className="chat-edit-actions">
                <IconButton label="取消编辑" disabled={chat.sending || !!session.pending} onPress={chat.cancelEdit}><X size={18} aria-hidden /></IconButton>
                <ChatSendButton label={session.pending ? '重试发送' : '发送'} disabled={!editor.canResend} onPress={editor.resend} />
              </div>
            </form></ChatEditorFrame> : <>
              <UserMessage message={message} api={api} />
              {lastUserMessage?.id === message.id && <IconButton
                label={message.attachments?.length && !model?.supportsImage ? '当前模型不支持图片输入，暂不能编辑带图消息' : '编辑这条消息'}
                variant="ghost" tooltipSide="bottom" className="chat-copy chat-edit"
                disabled={busy || restoring || !!session?.pending || (!!message.attachments?.length && !model?.supportsImage)}
                onPress={() => chat.editMessage(message.id)}><Pencil size={13} aria-hidden /></IconButton>}
            </>}
          </article>
          <RunReply message={message} answer={answers.get(message.runId)} active={active} api={api}
            approvals={message.runId === approvalRunId ? approvals : undefined} showPlan={message.runId !== session?.remote?.runId}
            followContent={followContent} waitingInput={active && waitingInput} finalizing={active && finalizing} stopping={active && stopping} />
        </Fragment>
      })}
      {chat.outgoingMessage && <article className="chat-message" aria-label="你的消息">
        <div className="chat-message-body">
          <p className="chat-message-text">{chat.outgoingMessage.content}</p>
          {!!chat.outgoingMessage.attachments.length && <ChatMessageAttachments attachments={chat.outgoingMessage.attachments} fetchBlob={api.attachmentBlob} />}
          {!chat.outgoingMessage.runId && <p role="status" className="mt-1 text-right text-xs text-fg-muted">{chat.sending ? '正在发送…' : '发送结果待确认'}</p>}
        </div>
      </article>}
      {waitingForMessage && <ChatResponse content="" reasoning="" active onProgress={followContent} />}
    </div>}
  </div></ButtonPressFeedback>
})

type Message = ReturnType<typeof useAgentChatStore.getState>['messages'][number]

const UserMessage = memo(function UserMessage({ message, api }: { message: Message; api: AgentConversationAdapter }) {
  return <>
    <div className="chat-message-body">
      <p className="chat-message-text">{message.content}</p>
      {!!message.attachments?.length && <ChatMessageAttachments attachments={message.attachments} fetchBlob={api.attachmentBlob} />}
    </div>
    <ChatMessageCopy value={message.content} noun="这条消息" />
  </>
})

/** 每轮只读取自己的快照，补读历史和当前输出互不触发。 */
const RunReply = memo(function RunReply({ message, answer, active, api, approvals, showPlan, followContent, waitingInput, finalizing, stopping }:
  Pick<Props, 'api' | 'followContent' | 'waitingInput' | 'finalizing' | 'stopping'> & {
    message: Message; answer?: Message; active: boolean; showPlan: boolean; approvals?: Props['approvals']
  }) {
  const id = message.runId
  const { run, snapshot, live, reasoning, syncErrorMessage } = useAgentChatStore(useShallow(state => ({
    run: state.run?.id === id ? state.run : null,
    snapshot: state.timelines[id],
    live: state.liveOutput?.runId === id && (active || (state.run?.id === id ? state.run.status : message.runStatus) === 'cancelled') ? state.liveOutput : null,
    reasoning: state.reasoning[id] ?? '',
    syncErrorMessage: state.syncErrorMessage,
  })))
  const runStatus = run?.status ?? message.runStatus
  const handoffs = approvals ? Object.values(approvals.handoffs) : undefined
  const hasTimeline = snapshot && (snapshot.entries.length || snapshot.done || snapshot.plan || snapshot.wait ||
    snapshot.recovery || snapshot.blockingRecovery?.length || snapshot.status === 'recovery-required')
  const timeline = hasTimeline ? snapshot :
    handoffs?.length ? snapshot ?? { runId: message.runId, status: runStatus ?? 'waiting-approval', done: false, entries: [] } : undefined
  // 旧快照可能只有终态，没有终态报告或错误原因。
  const needsFallback = timeline?.done ? !timeline.terminalResult && !timeline.error?.message : !!syncErrorMessage
  const budgetStopped = (timeline?.budgetStop || run?.budgetStop) && !timeline?.plan && !run?.plan
  const fallback = needsFallback && (budgetStopped ? '本轮额度已用完，进度已保存。' : chatRunFailure(run))
  const stopped = runStatus === 'cancelled' && !snapshot?.terminalResult
  return <>
    {timeline ? <ChatTimeline key={message.runId} timeline={timeline} answer={answer} handoffs={handoffs} showPlan={showPlan}
      approvalActions={active && approvals ? { recheck: approvals.recheck, retry: id => void approvals.retry(id, () => void useAgentChatStore.getState().refresh(api, undefined, [])) } : undefined}
      active={active && !finalizing && !waitingInput} stopped={stopped} stopping={active && stopping} api={api} onProgress={followContent} />
      : <ChatResponse key={message.runId} content={(snapshot || syncErrorMessage ? answer?.content : undefined) ?? live?.content ?? ''} reasoning={reasoning}
        active={active && !finalizing} stopped={stopped} stopping={active && stopping} copyable={!!answer} quarantined={answer?.quarantined} onProgress={followContent} />}
    {fallback && <p role="status" aria-label="运行状态" className="chat-runtime-status">{fallback}</p>}
  </>
})
