import type { AgentOperation, AgentTaskProgress } from '@elysian/contracts'
import { formatBytes } from '../../utils/formatBytes'

export function ChatToolProgress({ tool, progress, unknown }: { tool: string; progress?: AgentTaskProgress; unknown: boolean }) {
  const current = progress?.currentBytes, total = progress?.totalBytes
  const percent = !unknown && progress?.layerId && current !== undefined && total !== undefined && total > 0
    ? Math.min(100, Math.floor(current / total * 100)) : undefined
  const message = progress?.message || (unknown ? '任务结果未确认，须核实实际状态' : '正在执行后台任务')
  return <div className="chat-tool-progress">
    <div className="chat-tool-progress-label" role="status">
      <span>{message}{!unknown && progress?.layerId ? ` · 当前层 ${progress.layerId.slice(0, 12)}` : ''}</span>
      {percent !== undefined && <span className="chat-tool-progress-bytes">{formatBytes(current!)} / {formatBytes(total!)} · {percent}%</span>}
    </div>
    {!unknown && <div className="chat-tool-progress-track" role="progressbar"
      aria-label={`${tool} ${progress?.layerId ? '当前镜像层进度' : '任务进度'}`}
      aria-valuemin={0} aria-valuemax={100} aria-valuenow={percent} aria-valuetext={message}>
      <span key={progress?.layerId ?? 'task'} className={percent === undefined ? 'chat-tool-progress-indeterminate' : undefined}
        style={percent === undefined ? undefined : { width: `${percent}%` }} />
    </div>}
  </div>
}

export function ChatRuntimePreparation({ preparation }: { preparation: NonNullable<AgentOperation['preparation']> }) {
  if (preparation.state === 'ready') return null
  const pulling = preparation.state === 'pulling'
  const message = preparation.error ?? (pulling ? '正在准备运行镜像' :
    preparation.state === 'unknown' ? '镜像准备结果尚未确认' : '镜像准备失败')
  return <div className="chat-tool-progress">
    <p role="status" className="chat-tool-progress-label">{message}</p>
    {pulling && <progress className="mt-1 w-full accent-[var(--color-accent)]" aria-label="镜像下载进度"
      max={preparation.total || undefined} value={preparation.total ? preparation.current ?? 0 : undefined} />}
  </div>
}
