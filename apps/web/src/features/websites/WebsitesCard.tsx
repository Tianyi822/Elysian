import type { JSX } from 'react'
import { Link } from 'react-router'
import type { WebsiteDeploymentTask, WebsiteProject, WebsiteProjectKind } from '@elysian/contracts'
import {
  WEBSITE_CATEGORY_LABELS,
  WEBSITE_RUN_STATE_LABELS,
} from '@elysian/contracts'
import { Globe, Pencil, Play, Square, Trash2 } from '../../components/icons'
import { CTL_CARD_ACTION, CTL_TILE } from '../../components/formControl'
import { IconButton } from '../../components/IconButton'
import { StatusTag } from '../../components/StatusTag'
import type { StatusTone } from '../../components/StatusTag'
import { DeploymentActions, DeploymentStatus, type OpenDeployment } from './WebsiteDeploymentViews'
import { Button } from '../../components/Button'

/*
 * 网站项目卡片与容器、数据库共用网格和信息格，同一行的操作区底部对齐。
 * 纯展示组件，数据与回调全部由 props 注入，列布局由面板负责。
 * 卡片整体点击打开详情；内部的链接与按钮都要阻断冒泡，避免误触发。
 */

const RUN_TONE: Record<WebsiteProject['runState'], StatusTone> = {
  running: 'success',
  stopped: 'neutral',
  unknown: 'warning',
}

/** 运行时短名：写入「运行时版本」格，不再单独用类型标签。 */
const RUNTIME_SHORT: Record<WebsiteProjectKind, string> = {
  java: 'Java',
  node: 'Node',
  go: 'Go',
  python: 'Python',
  html: 'HTML',
}

/** 元信息格：标签在上、值在下，密度与容器卡片的指标格一致。 */
function MetaCell({ label, value, numeric = false }: { label: string; value: string; numeric?: boolean }) {
  return (
    <p className={CTL_TILE}>
      <span className="block text-xs text-fg-subtle">{label}</span>
      <span className={`mt-0.5 block wrap-anywhere font-medium text-fg ${numeric ? 'tabular-nums' : ''}`}>
        {value}
      </span>
    </p>
  )
}

/** 运行时版本格文案：有版本时「Java 17」，HTML 等无版本时只写短名。 */
function runtimeVersionLabel(project: WebsiteProject): string {
  if (project.deploymentTarget === 'static') return 'Caddy'
  const short = RUNTIME_SHORT[project.kind]
  return project.runtimeVersion ? `${short} ${project.runtimeVersion}` : short
}

export function WebsitesCard({
  project,
  busy,
  refreshing = false,
  onOpenDetail,
  onToggleRunning,
  onOpenSettings,
  onOpenRemove,
  update,
  onOpenTask,
}: {
  project: WebsiteProject
  busy: boolean
  /** 列表刷新在途：保留卡片内容并标记可访问的忙碌状态。 */
  refreshing?: boolean
  onOpenDetail: () => void
  onToggleRunning: () => void
  onOpenSettings: () => void
  onOpenRemove: () => void
  update?: WebsiteDeploymentTask
  onOpenTask?: OpenDeployment
}): JSX.Element {
  const running = project.runState === 'running'
  const subtitle = project.accessMode === 'domain' ? project.domain : project.note

  return (
    <article
      aria-label={project.name}
      aria-busy={refreshing}
      onClick={onOpenDetail}
      className="flex h-full min-w-0 cursor-pointer flex-col gap-2 panel-surface p-4"
    >
      <div className="flex min-w-0 items-center gap-2">
        <span className="inline-flex size-10 shrink-0 items-center justify-center rounded-lg border border-control-line bg-surface-raised text-fg-muted">
          <Globe aria-hidden size={18} />
        </span>
        <div className="min-w-0 flex-1">
          <h3 className="wrap-anywhere text-sm font-semibold">{project.name}</h3>
          {subtitle && <p title={subtitle} className="mt-0.5 truncate text-xs text-fg-muted">{subtitle}</p>}
        </div>
        <StatusTag label={WEBSITE_RUN_STATE_LABELS[project.runState]} tone={RUN_TONE[project.runState]} />
      </div>
      {/* 元信息：端口、环境、运行时（含类型短名）；PID 仅运行中且有进程号。 */}
      <div className="grid grid-cols-2 gap-2 [&>:last-child:nth-child(odd)]:col-span-2">
        {project.port !== null && <MetaCell label="端口" value={String(project.port)} numeric />}
        <MetaCell label="环境" value={WEBSITE_CATEGORY_LABELS[project.category]} />
        <MetaCell label="运行时版本" value={runtimeVersionLabel(project)} />
        <MetaCell label="访问方式" value={project.accessMode === 'domain' ? '域名 HTTPS' : '直连 HTTP'} />
        {project.deploymentTarget !== 'static' && running && project.pid !== null ? <MetaCell label="PID" value={String(project.pid)} numeric /> : null}
        {project.buildRuntimeVersion && <MetaCell label="构建版本" value={`${RUNTIME_SHORT[project.kind]} ${project.buildRuntimeVersion}`} />}
      </div>
      <p className={CTL_TILE}>
        <span className="block text-xs text-fg-subtle">根目录</span>
        <Link
          to={`/files${project.rootDir}`}
          title={project.rootDir}
          onClick={(event) => event.stopPropagation()}
          className="mt-0.5 block truncate text-xs font-medium text-fg transition-colors hover:text-accent-fg"
        >
          {project.rootDir}
        </Link>
      </p>
      {project.detail && <p className="text-xs text-warning wrap-anywhere">{project.detail}</p>}
      {update && onOpenTask && <div className="space-y-2 rounded-lg border border-line p-2">
        <DeploymentStatus task={update} />
        <DeploymentActions task={update} onOpen={onOpenTask} />
      </div>}
      <div className="mt-auto flex flex-wrap items-center gap-2">
        <Button variant="outline"
          type="button"
          className={CTL_CARD_ACTION}
          onClick={(event) => {
            event.stopPropagation()
            onOpenDetail()
          }}
        >
          详情
        </Button>
        <div className="ml-auto flex items-center gap-1.5" onClick={(event) => event.stopPropagation()}>
          <IconButton
            label={running ? '停止' : '启动'}
            onPress={onToggleRunning}
            disabled={busy || project.runState === 'unknown'}
          >
            {running ? <Square aria-hidden size={14} /> : <Play aria-hidden size={14} />}
          </IconButton>
          <IconButton label="设置" onPress={onOpenSettings} disabled={busy || project.runState === 'unknown'}>
            <Pencil aria-hidden size={14} />
          </IconButton>
          <IconButton label="删除" tone="danger-hover" onPress={onOpenRemove} disabled={busy || project.runState === 'unknown'}>
            <Trash2 aria-hidden size={14} />
          </IconButton>
        </div>
      </div>
    </article>
  )
}
