import * as Dialog from '@radix-ui/react-dialog'
import { useCallback, useEffect, useRef, useState } from 'react'
import type { ReactNode } from 'react'
import { Link } from 'react-router'
import {
  WEBSITE_CATEGORY_LABELS,
  WEBSITE_PROJECT_KIND_LABELS,
  WEBSITE_RUN_STATE_LABELS,
} from '@elysian/contracts'
import { captureAuthGeneration } from '../../utils/authGeneration'
import { messageOf } from '../../utils/errorMessage'
import type { WebsiteAccessLogPage, WebsiteDeploymentTask, WebsiteProject } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { DeploymentHistory, type OpenDeployment } from './WebsiteDeploymentViews'
import { Button } from '../../components/Button'
import { CopyButton } from '../../components/CopyButton'
import { IconButton } from '../../components/IconButton'
import { RefreshButton } from '../../components/RefreshState'
import { X } from '../../components/icons'
import { formatDate } from '../../components/format'
import { StatusTag } from '../../components/StatusTag'
import type { StatusTone } from '../../components/StatusTag'
import { useWebsitesStore } from '../../stores/websitesStore'
import { formatFromMiB } from '../../utils/formatBytes'

/* 与容器卡片同一套状态配色：状态一律「文字 + 颜色」表达。 */
const RUN_STATE_TONE: Record<WebsiteProject['runState'], StatusTone> = {
  running: 'success',
  stopped: 'neutral',
  unknown: 'warning',
}

function routeStatusLabel(project: WebsiteProject): string {
  if (project.deploymentTarget === 'static') return project.runState === 'unknown' ? '待核实' : project.routeApplied ? '路由已下发' : '路由已停用'
  if (project.accessMode === 'direct') return 'IP＋端口直连'
  if (!project.routeApplied) return '待下发'
  return project.runState === 'stopped' ? '路由已下发，项目未运行' : '路由已下发'
}

/** 今日流量：满 1 GB 换算成 GB 保留一位小数，否则按 MB 展示。 */
function formatTodayTraffic(mb: number): string {
  return formatFromMiB(mb, { unit: 'legacy', digits: { mega: 'raw' } })
}

/** 分节卡片：圆角玻璃底色与亮边；action 放节标题右侧的次要控件。 */
function Section({
  title,
  action,
  children,
}: {
  title: string
  action?: ReactNode
  children: ReactNode
}) {
  return (
    <section aria-label={title} className="panel-surface px-4 py-3.5">
      <div className="flex items-center justify-between gap-2">
        <h3 className="text-sm font-medium text-fg">{title}</h3>
        {action}
      </div>
      <div className="mt-3">{children}</div>
    </section>
  )
}

/** 键值行：标签弱化、值左对齐，便于窄栏扫描。 */
function Row({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="grid grid-cols-[5rem_1fr] items-baseline gap-x-4 gap-y-1 py-1.5">
      <dt className="text-xs text-fg-muted">{label}</dt>
      <dd className="min-w-0 text-sm text-fg">{children}</dd>
    </div>
  )
}

/** 运行快览里的单个指标格。 */
function Metric({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="panel-surface px-3 py-2.5">
      <div className="text-xs text-fg-muted">{label}</div>
      <div className="mt-1 text-sm font-medium tabular-nums text-fg">{children}</div>
    </div>
  )
}

/** 右侧滑出的项目详情面板：Esc 与点遮罩可关，同一时间只开一个。 */
export function WebsiteDetailSheet({ tasks = [], isBusy, onOpenTask, onUpdate, onRollback }: {
  tasks?: readonly WebsiteDeploymentTask[]
  isBusy?: (id: string) => boolean
  onOpenTask?: OpenDeployment
  onUpdate?: (project: WebsiteProject) => void
  onRollback?: (project: WebsiteProject) => void
}) {
  const gateway = useGateway()
  const detailTarget = useWebsitesStore((s) => s.detailTarget)
  const detailLogs = useWebsitesStore((s) => s.detailLogs)
  const detailLogsLoading = useWebsitesStore((s) => s.detailLogsLoading)
  const detailLogsError = useWebsitesStore(state => state.detailLogsError)
  const closeDetail = useWebsitesStore((s) => s.closeDetail)
  const reloadDetailLogs = useWebsitesStore((s) => s.reloadDetailLogs)
  // 关闭瞬间目标已被清空，冻结最后一份项目给退出动画当内容，
  // open 与「组件存活」解耦后 Radix 才有机会播完 data-state=closed 的动画。
  const lastRef = useRef(detailTarget)
  if (detailTarget) lastRef.current = detailTarget
  const project = detailTarget ?? lastRef.current

  if (!project) return null

  const busy = project.runState === 'unknown' || isBusy?.(project.id)
  const staticSite = project.deploymentTarget === 'static'

  return (
    <Dialog.Root
      open={Boolean(detailTarget)}
      onOpenChange={(open) => {
        if (!open) closeDetail()
      }}
    >
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-40 bg-overlay motion-reduce:animate-none data-[state=open]:animate-drawer-overlay-in data-[state=closed]:animate-drawer-overlay-out" />
        <Dialog.Content
          aria-describedby={undefined}
          className="fixed inset-y-0 right-0 z-50 flex w-full max-w-xl flex-col overflow-y-auto panel-surface rounded-none p-6 shadow-xl will-change-transform motion-reduce:animate-none data-[state=open]:animate-sheet-panel-in data-[state=closed]:animate-sheet-panel-out"
        >
          <header className="flex items-start justify-between gap-3">
            <div className="flex min-w-0 flex-wrap items-center gap-2 wrap-anywhere">
              <Dialog.Title className="text-lg font-semibold tracking-tight">{project.name}</Dialog.Title>
              <StatusTag
                label={WEBSITE_RUN_STATE_LABELS[project.runState]}
                tone={RUN_STATE_TONE[project.runState]}
              />
            </div>
            <Dialog.Close asChild>
              <span>
                {/* Dialog 聚焦关闭按钮会顺带打开 tooltip，其浮层压住 dialog 导致 Esc 失灵，视觉提示关掉。 */}
                <IconButton label="关闭抽屉" variant="ghost" tooltip={false}>
                  <X aria-hidden size={16} />
                </IconButton>
              </span>
            </Dialog.Close>
          </header>
          <div className="mt-5 space-y-4">
            {project.detail && <p role="alert" className="text-sm text-warning wrap-anywhere">{project.detail}</p>}
            <section aria-label="运行快览">
              <div className="grid grid-cols-2 gap-2.5 sm:grid-cols-4">
                {!staticSite && <Metric label="PID">{project.pid ?? '—'}</Metric>}
                {project.port !== null && <Metric label="端口">{project.port}</Metric>}
                <Metric label="今日流量">{formatTodayTraffic(project.traffic.todayMb)}</Metric>
                <Metric label="累计流量">{project.traffic.totalGb} GB</Metric>
              </div>
            </section>
            <Section title="基本信息">
              <dl className="divide-y divide-line">
                <Row label="类型">{WEBSITE_PROJECT_KIND_LABELS[project.kind]}</Row>
                <Row label="分类">{WEBSITE_CATEGORY_LABELS[project.category]}</Row>
                {project.runtimeVersion !== null && (
                  <Row label="运行时版本">
                    <span className="tabular-nums">{project.runtimeVersion}</span>
                  </Row>
                )}
                {staticSite && <>
                  <Row label="运行环境">宿主机 Caddy</Row>
                  <Row label="单页应用">{project.spaFallback ? '开启' : '关闭'}</Row>
                </>}
                {project.buildRuntimeVersion && <Row label="构建版本">{project.buildRuntimeVersion}</Row>}
                {!staticSite && <Row label="容器 ID">
                  {project.containerId ? (
                    <span className="break-all font-mono text-xs">{project.containerId}</span>
                  ) : (
                    '—'
                  )}
                </Row>}
                <Row label="根目录">
                  <Link
                    to={`/files${project.rootDir}`}
                    className="break-all text-accent-fg hover:underline"
                  >
                    {project.rootDir}
                  </Link>
                </Row>
                {project.currentRelease && <Row label="产物目录"><Link to={`/files${project.currentRelease.directory}`} className="break-all text-accent-fg hover:underline">{project.currentRelease.directory}</Link></Row>}
                <Row label="Git 地址">
                  {project.gitUrl ? (
                    <span className="break-all font-mono text-xs">{project.gitUrl}</span>
                  ) : (
                    '—'
                  )}
                </Row>
                <Row label="到期时间">
                  {project.expiryAt ? (
                    <span className="tabular-nums">{formatDate(project.expiryAt)}</span>
                  ) : (
                    '长期有效'
                  )}
                </Row>
                <Row label="备注">
                  <span className="break-all">{project.note ?? '—'}</span>
                </Row>
              </dl>
            </Section>
            <Section title="访问与证书">
              <dl className="divide-y divide-line">
                <Row label="访问方式">{project.accessMode === 'direct' ? `IP＋端口直连（HTTP，端口 ${project.port}）` : '域名 HTTPS'}</Row>
                <Row label="域名">
                  {project.domain ? (
                    <span className="break-all">{project.domain}</span>
                  ) : (
                    '—'
                  )}
                </Row>
                <Row label={staticSite ? "站点路由" : "域名路由"}>
                  <StatusTag
                    label={routeStatusLabel(project)}
                    tone={project.routeApplied ? 'success' : 'neutral'}
                  />
                </Row>
                {project.certificate ? <Row label="证书"><span>{project.certificate.applied ? '已下发' : '待下发'} · 有效至 {project.certificate.notAfter.slice(0, 10)}{Date.parse(project.certificate.notAfter) - Date.now() < 30 * 86400_000 ? ' · 请尽快重新上传' : ''}</span></Row> : null}
              </dl>
            </Section>
            {!staticSite && <Section
              title="部署命令"
              action={
                project.deployCommand ? (
                  <CopyButton
                    label="部署命令"
                    value={project.deployCommand}
                    tooltip="复制部署命令"
                  />
                ) : undefined
              }
            >
              {project.deployCommand ? (
                <code className="block break-all panel-surface px-3 py-2.5 font-mono text-xs leading-5 text-fg">
                  {project.deployCommand}
                </code>
              ) : (
                <p className="text-sm text-fg-muted">尚未配置启动命令</p>
              )}
            </Section>}
            {staticSite && detailTarget && <AccessLogs key={project.id} id={project.id} />}
            <Section
              title={staticSite ? '运行事件' : '运行日志'}
              action={
                <RefreshButton
                  label="刷新日志"
                  busy={detailLogsLoading}
                  onPress={() => void reloadDetailLogs(gateway)}
                />
              }
            >
              {/* 刷新不清旧日志：store 保留 detailLogs 只置 loading，这里同样让旧内容
                  留屏，进行中状态只由刷新按钮转圈表达；加载文案只在没有
                  任何旧内容时占位。 */}
              {detailLogsError ? <p role="alert" className="mb-2 text-xs text-danger">{detailLogsError}</p> : null}
              {detailLogs && detailLogs.length > 0 ? (
                <div className="relative rounded-xl" aria-busy={detailLogsLoading}>
                  <pre className="max-h-80 overflow-y-auto whitespace-pre-wrap break-all panel-surface px-3 py-2.5 font-mono text-xs leading-5 text-fg">
                    {detailLogs.map((line, index) => (
                      <span key={`${index}-${line}`} className="block">
                        {line || '\u00A0'}
                      </span>
                    ))}
                  </pre>
                </div>
              ) : detailLogsLoading && detailLogs === undefined ? (
                <p role="status" className="text-sm text-fg-muted">
                  {staticSite ? '正在加载运行事件…' : '正在加载运行日志…'}
                </p>
              ) : (
                <p className="text-sm text-fg-muted">暂无日志</p>
              )}
            </Section>
            {onOpenTask && <Section title="部署记录与构建日志">
              <DeploymentHistory tasks={tasks.filter(task => task.projectId === project.id && task.projectStatus !== 'deleted')} onOpen={onOpenTask} />
            </Section>}
            {onUpdate && gateway.websites.deployment && <Section title="版本管理">
              <dl className="divide-y divide-line">
                {project.currentRelease && <Row label="发布版本"><span className="break-all font-mono text-xs">{project.currentRelease.commit || project.currentRelease.id}</span></Row>}
                {project.currentRelease && <Row label="就绪检查">{staticSite && 'Caddy 路由和首页内容'}{project.currentRelease.healthCheck?.mode === 'http'
                  ? <span className="wrap-anywhere">{staticSite && " · "}HTTP {project.currentRelease.healthCheck.path} · {project.currentRelease.healthCheck.expectedStatus} · {project.currentRelease.healthCheck.timeoutSeconds} 秒</span>
                  : !staticSite && '仅检查 TCP 端口'}</Row>}
                {project.previousRelease && <Row label="上一版本">
                  <span className="break-all font-mono text-xs">{project.previousRelease.commit || project.previousRelease.id}</span>
                </Row>}
              </dl>
              <p className="mt-2 text-xs text-fg-muted">更新或回滚切换版本时可能短暂中断访问。</p>
              <div className="mt-2 flex flex-wrap gap-2">
                <Button variant="outline" type="button" disabled={busy} onClick={() => onUpdate(project)}>更新版本</Button>
                {onRollback && project.previousRelease && <Button variant="outline" type="button" disabled={busy}
                  onClick={() => onRollback(project)}>回滚上一版本</Button>}
              </div>
            </Section>}
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  )
}

function AccessLogs({ id }: { id: string }) {
  const { websites } = useGateway()
  const [page, setPage] = useState<WebsiteAccessLogPage>()
  const [error, setError] = useState<string>()
  const [busy, setBusy] = useState(false)
  const generation = useRef(0)
  const load = useCallback(async (cursor?: string) => {
    const request = ++generation.current
    const auth = captureAuthGeneration()
    const current = () => request === generation.current && auth === captureAuthGeneration()
    setBusy(true)
    setError(undefined)
    try {
      const data = await websites.accessLogs(id, cursor)
      if (current()) setPage(previous => cursor && previous
        ? { ...data, entries: [...previous.entries, ...data.entries] } : data)
    } catch (cause) {
      if (current()) setError(messageOf(cause, '读取访问日志失败'))
    } finally {
      if (current()) setBusy(false)
    }
  }, [websites, id])
  useEffect(() => {
    void load()
    return () => { generation.current++ }
  }, [load])
  return <Section title="访问日志" action={<RefreshButton label="刷新访问日志" busy={busy} onPress={() => void load()} />}>
    {error && <p role="alert" className="text-xs text-danger">{error}</p>}
    {page?.entries.length ? <ol aria-busy={busy} className="max-h-80 overflow-auto text-xs">
      {page.entries.map((entry, index) => <li key={index} className="grid grid-cols-[1fr_auto_auto] gap-2 py-1 tabular-nums">
        <code className="wrap-anywhere">{entry.path}</code><span>{entry.status}</span><span>{entry.durationMs.toFixed(2)} ms</span>
      </li>)}
    </ol> : !error && <p role="status" className="text-xs text-fg-muted">{busy ? '正在加载访问日志…' : '暂无访问日志'}</p>}
    {page?.next && <Button type="button" variant="outline" disabled={busy} onClick={() => void load(page.next)}>加载更早</Button>}
  </Section>
}
