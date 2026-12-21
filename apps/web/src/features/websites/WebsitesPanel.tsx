import { deploymentTaskSummary } from './deploymentTaskSummary'
import { formatDateTime } from '../../components/format'
import { useWebsiteDeploymentsStore } from '../../stores/websiteDeploymentsStore'
import type { WebsiteCategory, WebsiteProject, WebsiteDeploymentTask } from '@elysian/contracts'
import { useState, useEffect, useMemo } from 'react'
import { WEBSITE_CATEGORIES, WEBSITE_CATEGORY_LABELS, websiteDeploymentIsActive } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { RefreshCw } from '../../components/icons'
import { SearchInput } from '../../components/SearchInput'
import { EmptyState } from '../../components/states/StateViews'
import { StaleDataBanner } from '../../components/states/StaleDataBanner'
import { RefreshButton } from '../../components/RefreshState'
import { useWebsitesStore } from '../../stores/websitesStore'
import { accessConfigEntryVisible, useDependencyProbeStore } from '../../stores/dependencyProbeStore'
import { CTL_CARD_GRID, CTL_TOOLBAR } from '../../components/formControl'
import { GooeySelect } from '../../components/GooeySelect'
import { WebsiteDetailSheet } from './WebsiteDetailSheet'
import { WebsitesCard } from './WebsitesCard'
import { WebsitesCreateDialog } from './WebsitesCreateDialog'
import { WebsitesRemoveDialog } from './WebsitesRemoveDialog'
import { WebsitesSettingsDialog } from './WebsitesSettingsDialog'
import { CaddyConfigDialog } from './CaddyConfigDialog'
import { filterWebsiteProjects } from './websitesListing'
import { useFeedbackMessage } from '../../components/useFeedbackMessage'
import { useSilentPolling } from '../../components/useSilentPolling'
import { useMessageStore } from '../../stores/messageStore'
import { Button, ButtonPressFeedback } from '../../components/Button'
import { messageOf } from '../../utils/errorMessage'
import { captureAuthGeneration } from '../../utils/authGeneration'

/**
 * 网站项目面板：工具栏（搜索、分类、刷新与项目操作）、代理通道横幅、Docker 区
 * 同款卡片网格、详情抽屉。五种运行时类型共用一张列表，类型在创建时选择、
 * 在卡片与详情抽屉上以标签呈现。横幅是域级状态：通道不可用或配置漂移时如实
 * 呈现，不影响四状态判定。
 */

const TOOL_BUTTON_CLASS = 'max-sm:px-2 max-[360px]:text-xs'

/** 反向代理通道横幅：unavailable 为降级说明，active 且有 detail 为漂移说明附对账按钮。 */
function ProxyStatusBanner({
  detail,
  unavailable,
  reconciling,
  onReconcile,
}: {
  detail: string | null
  unavailable: boolean
  reconciling: boolean
  onReconcile: () => void
}) {
  useFeedbackMessage(unavailable
    ? `反向代理通道不可用${detail ? `：${detail}` : ''}。当前无法核对域名路由或证书状态。`
    : `反向代理配置未完全生效：${detail ?? '请重新下发配置'}`, 'warning')
  if (unavailable) {
    return (
      <p
        role="status"
        className="mb-4 rounded-xl border border-warning/40 bg-warning/10 px-4 py-3 text-xs text-warning"
      >
        反向代理通道不可用{detail ? `：${detail}` : ''}。站点容器照常运行；当前无法核对域名路由或证书状态。
      </p>
    )
  }
  return (
    <div
      role="status"
      className="mb-4 flex flex-wrap items-center gap-3 rounded-xl border border-warning/40 bg-warning/10 px-4 py-3 text-xs text-warning"
    >
      <p className="min-w-0 flex-1">反向代理配置未完全生效：{detail}。</p>
      <Button variant="warning"
        type="button"
        onClick={onReconcile}
        isLoading={reconciling}
        loadingText="正在重新下发…"
        leftIcon={<RefreshCw aria-hidden size={12} />}
        className="action-button gap-1.5 border border-warning/50 px-3 py-1.5 font-medium text-warning transition-colors hover:bg-warning/20 disabled:cursor-not-allowed disabled:opacity-50"
      >
        重新下发反向代理配置
      </Button>
    </div>
  )
}

export function WebsitesPanel() {
  const [caddyConfigOpen, setCaddyConfigOpen] = useState(false)
  const gateway = useGateway()
  const [redeployTarget, setRedeployTarget] = useState<WebsiteProject>()
  const [selectedTask, setSelectedTask] = useState<WebsiteDeploymentTask>()
  const [taskListOpen, setTaskListOpen] = useState(false)
  const tasks = useWebsiteDeploymentsStore((s) => s.tasks)
  const taskError = useWebsiteDeploymentsStore((s) => s.errorMessage)
  const [operationError, setOperationError] = useState<string>()
  useFeedbackMessage(operationError)
  useFeedbackMessage(taskError)
  const [rollbackIds, setRollbackIds] = useState<readonly string[]>([])
  const hasActiveTask = tasks.some((task) => websiteDeploymentIsActive(task.state))
  const pendingTaskCount = tasks.filter((task) => websiteDeploymentIsActive(task.state) || task.state === 'awaiting-config').length
  useEffect(() => { void useWebsiteDeploymentsStore.getState().load(gateway) }, [gateway])
  const taskListScope = useMemo(() => [gateway, taskListOpen, hasActiveTask], [gateway, taskListOpen, hasActiveTask])
  useSilentPolling(() => useWebsiteDeploymentsStore.getState().load(gateway), {
    intervalMs: 2000, enabled: taskListOpen || hasActiveTask, pauseOnHidden: false, scope: taskListScope,
  })
  const refreshError = useWebsitesStore(s => s.errorMessage)
  const projects = useWebsitesStore((s) => s.projects)
  const proxyStatus = useWebsitesStore((s) => s.proxyStatus)
  const search = useWebsitesStore((s) => s.search)
  const category = useWebsitesStore((s) => s.category)
  const refreshing = useWebsitesStore((s) => s.refreshing)
  const reconciling = useWebsitesStore((s) => s.reconciling)
  const createDialogOpen = useWebsitesStore((s) => s.createDialogOpen)
  // 渲染期要用的状态必须走订阅选择器：getState() 读到的是不触发重渲染的瞬时值，
  // busy 与 settingsTarget 若不订阅，卡片的禁用与弹窗的预填都会静默失效。
  const busyIds = useWebsitesStore((s) => s.busyProjectIds)
  const settingsTarget = useWebsitesStore((s) => s.settingsTarget)
  const setSearch = useWebsitesStore((s) => s.setSearch)
  const setCategory = useWebsitesStore((s) => s.setCategory)
  const openCreate = useWebsitesStore((s) => s.openCreate)
  const load = useWebsitesStore((s) => s.load)
  const reconcileProxy = useWebsitesStore((s) => s.reconcileProxy)
  // 「访问配置」入口由探测报告驱动：Docker 与 Caddy 都就绪才出现，缺 Caddy 时不显示入口。
  const dependencyReport = useDependencyProbeStore((s) => s.report)
  const dependencyStatus = useDependencyProbeStore((s) => s.status)
  const rechecking = useDependencyProbeStore((s) => s.rechecking)
  const recheck = useDependencyProbeStore((s) => s.recheck)

  const filtered = filterWebsiteProjects(projects, { category, search })

  async function rollbackProject(project: WebsiteProject) {
    const deployment = gateway.websites.deployment
    if (!deployment) return
    const auth = captureAuthGeneration()
    setOperationError(undefined)
    setRollbackIds((ids) => [...ids, project.id])
    try {
      const task = await deployment.rollback(project.id)
      if (auth !== captureAuthGeneration()) return
      useWebsiteDeploymentsStore.getState().put(task)
      setSelectedTask(task)
      useMessageStore.getState().notify({ tone: 'info', message: `已提交项目 ${project.name} 的回滚任务` })
    } catch (error) {
      if (auth === captureAuthGeneration()) setOperationError(messageOf(error, '回滚提交失败'))
    } finally {
      if (auth === captureAuthGeneration()) setRollbackIds((ids) => ids.filter((id) => id !== project.id))
    }
  }

  // 空态上下等分留白。窄屏页头已占用 3rem，在底部留出对应空间。
  return (
    <div className={filtered.length === 0
      ? 'grid min-h-[calc(100%-3rem)] grid-cols-1 grid-rows-[1fr_auto_1fr] max-md:pb-12 md:min-h-full'
      : undefined}>
      <div className="flex flex-col">
        <ButtonPressFeedback value={false}>
          {/* 空间不足时操作组留在铃铛左侧，筛选组整行移到下方。窄屏首行左侧还要给导航按钮留位。 */}
          <div role="group" aria-label="网站项目工具栏"
            className={`${CTL_TOOLBAR} -mt-12 mb-4 flex flex-wrap-reverse items-center gap-2 md:-mt-2 [--ctl-height:var(--message-button-size)] [--easyui-search-height:var(--ctl-height)]`}>
            <div className="flex min-w-0 basis-full items-center gap-2 md:flex-[1_1_20rem]">
              <SearchInput
                id="website-search"
                expandOnFocus={false}
                label="搜索项目名称或备注"
                value={search}
                onChange={setSearch}
                placeholder="搜索项目"
                className="flex-1 sm:max-w-56"
              />
              <GooeySelect
                width={168}
                className="shrink-0"
                ariaLabel="项目分类"
                items={[
                  { value: 'all', label: '全部分类' },
                  ...WEBSITE_CATEGORIES.map((value: WebsiteCategory) => ({
                    value,
                    label: WEBSITE_CATEGORY_LABELS[value],
                  })),
                ]}
                value={category}
                onSelect={setCategory}
              />
              <RefreshButton onPress={() => { void Promise.all([load(gateway), recheck(gateway)]) }} busy={refreshing || rechecking} />
            </div>
            <div className="mr-10 ml-auto flex min-w-0 flex-wrap items-center justify-end gap-2 whitespace-nowrap max-md:ml-10 max-md:flex-1 max-[360px]:gap-1">
              <Button variant="success" type="button" onClick={openCreate} className={TOOL_BUTTON_CLASS}>
                添加项目
              </Button>
              <Button variant="secondary" type="button" className={`${TOOL_BUTTON_CLASS} aria-expanded:bg-surface-raised`}
                aria-expanded={taskListOpen} onClick={() => setTaskListOpen((value) => !value)}>
                部署任务{pendingTaskCount > 0 ? `（${pendingTaskCount}）` : ''}
              </Button>
              {accessConfigEntryVisible(dependencyReport, dependencyStatus) ? (
                <Button variant="outline" type="button" onClick={() => setCaddyConfigOpen(true)} className={TOOL_BUTTON_CLASS}>
                  访问配置
                </Button>
              ) : null}
            </div>
          </div>
        </ButtonPressFeedback>
        {refreshError ? <StaleDataBanner className="mb-3" error={refreshError} onRetry={() => void load(gateway)} /> : null}
        {taskListOpen && <div className="mb-4 space-y-2 panel-surface p-4" aria-label="部署任务列表">
          {taskError ? <p role="alert" className="text-xs text-danger">{taskError}</p> : tasks.length === 0 ? <p className="text-xs text-fg-muted">暂无部署任务</p> : tasks.map((task) => <Button unstyled type="button" key={task.id} onClick={() => setSelectedTask(task)} className="flex w-full flex-wrap items-center justify-between gap-2 rounded-lg border border-line p-3 text-left text-xs hover:bg-surface-raised"><span className="min-w-0 break-all">{task.name}</span><span className="flex flex-col gap-1 text-right"><span>{deploymentTaskSummary(task)}</span>{!websiteDeploymentIsActive(task.state) && task.state !== 'awaiting-config' ? <time dateTime={task.updatedAt} className="text-fg-muted">完成于 {formatDateTime(task.updatedAt)}</time> : null}</span></Button>)}
        </div>}
        {projects.some((project) => project.accessMode === 'domain') && (proxyStatus.state === 'unavailable' || proxyStatus.detail !== null) ? (
          <ProxyStatusBanner
            detail={proxyStatus.detail}
            unavailable={proxyStatus.state === 'unavailable'}
            reconciling={reconciling}
            onReconcile={() => void reconcileProxy(gateway)}
          />
        ) : null}
      </div>

      {filtered.length === 0 ? (
        <EmptyState
          variant="page"
          title={projects.length === 0 ? '还没有网站项目' : '没有匹配的项目'}
          description={projects.length === 0
            ? '点击右上角的「添加项目」，上传压缩包或从 Git 仓库导入代码。\n部署后，可在这里查看运行状态和日志。'
            : '试试其他关键词，或切换项目分类。'}
        />
      ) : (
        <ul aria-label="网站项目列表" className={CTL_CARD_GRID}>
          {filtered.map((project) => (
            <li key={project.id} className="h-full min-w-0">
              <WebsitesCard
                project={project}
                busy={busyIds.includes(project.id) || rollbackIds.includes(project.id) || tasks.some((task) => task.projectId === project.id && (websiteDeploymentIsActive(task.state) || task.state === 'awaiting-config'))}
                refreshing={refreshing}
                onOpenDetail={() => useWebsitesStore.getState().openDetail(gateway, project)}
                onToggleRunning={() =>
                  void useWebsitesStore
                    .getState()
                    .setRunning(gateway, project, project.runState !== 'running')
                }
                onRedeploy={() => setRedeployTarget(project)}
                onRollback={project.previousRelease ? () => void rollbackProject(project) : undefined}
                onOpenSettings={() => useWebsitesStore.getState().openSettings(project)}
                onOpenRemove={() => useWebsitesStore.getState().openRemove(project)}
              />
            </li>
          ))}
        </ul>
      )}

      {createDialogOpen ? <WebsitesCreateDialog /> : null}
      {redeployTarget ? <WebsitesCreateDialog project={redeployTarget} onClose={() => setRedeployTarget(undefined)} /> : null}
      {selectedTask ? <WebsitesCreateDialog existingTask={selectedTask} project={projects.find((project) => project.id === selectedTask.projectId)} onClose={() => setSelectedTask(undefined)} /> : null}
      {caddyConfigOpen ? (
        <CaddyConfigDialog
          onClose={() => setCaddyConfigOpen(false)}
          onAddProject={() => { setCaddyConfigOpen(false); openCreate() }}
        />
      ) : null}
      {/* 设置弹窗的表单初始值取自 settingsTarget，必须条件挂载：
          常驻挂载时 useState 惰性初始化只跑一次（目标是 undefined），预填会永久失效。 */}
      {settingsTarget ? <WebsitesSettingsDialog key={settingsTarget.id} /> : null}
      <WebsitesRemoveDialog />
      <WebsiteDetailSheet />
    </div>
  )
}
