import type { AgentOperation, AgentTaskProgress } from '@elysian/contracts'
import { formatBytes } from '../../utils/formatBytes'
import { ProgressBar } from '../../components/ProgressBar'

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
    {!unknown && <ProgressBar key={progress?.layerId ?? 'task'} value={percent}
      label={`${tool} ${progress?.layerId ? '当前镜像层进度' : '任务进度'}`} valueText={message} />}
  </div>
}

export function ChatRuntimePreparation({ preparation }: { preparation: NonNullable<AgentOperation['preparation']> }) {
  if (preparation.state === 'ready') return null
  const pulling = preparation.state === 'pulling'
  const message = preparation.error ?? (pulling ? '正在准备运行镜像' :
    preparation.state === 'unknown' ? '镜像准备结果尚未确认' : '镜像准备失败')
  const percent = pulling && preparation.total && preparation.total > 0 && preparation.current !== undefined
    ? Math.max(0, Math.min(100, Math.floor(preparation.current / preparation.total * 100))) : undefined
  return <div className="chat-tool-progress">
    <p role="status" className="chat-tool-progress-label">{message}</p>
    {pulling && <ProgressBar value={percent} label="镜像下载进度" valueText={message} />}
  </div>
}
