import { DeferredMarkdown } from '../../components/DeferredMarkdown'

/** 来自运行内核的状态，独立于模型生成的正文与工具过程。 */
export function ChatRuntimeResult({ content, onReady }: { content: string; onReady?: () => void }) {
  return <div className="chat-runtime-status" role="status" aria-label="运行状态">
    <DeferredMarkdown text={content} onReady={onReady} />
  </div>
}
