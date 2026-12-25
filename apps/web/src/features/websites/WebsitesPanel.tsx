import { deploymentCancellable, useWebsiteDeploymentsStore } from '../../stores/websiteDeploymentsStore'
import type { WebsiteCategory, WebsiteProject, WebsiteDeploymentTask } from '@elysian/contracts'
import { useState, useEffect } from 'react'
import { WEBSITE_CATEGORIES, WEBSITE_CATEGORY_LABELS } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { RefreshCw } from '../../components/icons'
import { SearchInput } from '../../components/SearchInput'
import { EmptyState } from '../../components/states/StateViews'
import { StaleDataBanner } from '../../components/states/StaleDataBanner'
import { RefreshButton } from '../../components/RefreshState'
import { useWebsitesStore } from '../../stores/websitesStore'
import { useDependencyProbeStore } from '../../stores/dependencyProbeStore'
import { CTL_CARD_GRID, CTL_TOOLBAR } from '../../components/formControl'
import { GooeySelect } from '../../components/GooeySelect'
import { WebsiteDetailSheet } from './WebsiteDetailSheet'
import { WebsitesCard } from './WebsitesCard'
import { WebsitesRemoveDialog } from './WebsitesRemoveDialog'
import { TemporaryProjectCard, type OpenDeployment } from './WebsiteDeploymentViews'
import { filterWebsiteProjects, projectDeployments } from './websitesListing'
import { useFeedbackMessage } from '../../components/useFeedbackMessage'
import { useSilentPolling } from '../../components/useSilentPolling'
import { useMessageStore } from '../../stores/messageStore'
import { Button, ButtonPressFeedback } from '../../components/Button'
import { messageOf } from '../../utils/errorMessage'
import { captureAuthGeneration } from '../../utils/authGeneration'
import { deferredView } from '../../components/deferredView'

const WebsitesSettingsDialog = deferredView(() => import('./websiteEditors').then(m => m.WebsitesSettingsDialog))
const WebsitesCreateDialog = deferredView(() => import('./websiteEditors').then(m => m.WebsitesCreateDialog))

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
        反向代理通道不可用{detail ? `：${detail}` : ''}。静态站点运行状态未确认。当前无法核对域名路由或证书状态。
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
  const gateway = useGateway()
  const [dialog, setDialog] = useState<{ project?: WebsiteProject; task?: WebsiteDeploymentTask; retry?: boolean }>()
  const dismissed = useWebsiteDeploymentsStore(s => s.dismissed)
  const loadTasks = useWebsiteDeploymentsStore(s => s.load)
  const tasks = useWebsiteDeploymentsStore((s) => s.tasks)
  const taskError = useWebsiteDeploymentsStore((s) => s.errorMessage)
  const [operationError, setOperationError] = useState<string>()
  useFeedbackMessage(operationError)
  useFeedbackMessage(taskError)
  const [rollbackIds, setRollbackIds] = useState<readonly string[]>([])
  useEffect(() => { void loadTasks(gateway) }, [gateway, loadTasks])
  useSilentPolling(() => loadTasks(gateway), {
    intervalMs: 2000, enabled: tasks.some(deploymentCancellable), pauseOnHidden: false, scope: gateway,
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
  const rechecking = useDependencyProbeStore((s) => s.rechecking)
  const recheck = useDependencyProbeStore((s) => s.recheck)

  const syncingProjectIds = useWebsitesStore(s => s.syncingProjectIds)
  const { updates, temporary, history } = projectDeployments(projects, tasks, dismissed, syncingProjectIds)
  const filtered = filterWebsiteProjects(projects, { category, search })
  const pendingCards = category === 'all'
    ? temporary.filter(task => task.name.toLowerCase().includes(search.trim().toLowerCase()))
    : []
  const empty = !pendingCards.length && !filtered.length
  const noProjects = !projects.length && !temporary.length
  const isBusy = (id: string) => busyIds.includes(id) || rollbackIds.includes(id) || updates.has(id) || syncingProjectIds.includes(id)
  const openTask: OpenDeployment = (task, retry) => {
    const project = task.projectStatus === 'deleted' ? undefined : projects.find(row => row.id === task.projectId)
    useWebsitesStore.getState().closeDetail()
    if (createDialogOpen) useWebsitesStore.getState().closeCreate()
    setDialog({ project, task, retry })
  }

  async function rollbackProject(project: WebsiteProject) {
    const deployment = gateway.websites.deployment
    if (!deployment || isBusy(project.id)) return
    const auth = captureAuthGeneration()
    setOperationError(undefined)
    setRollbackIds((ids) => [...ids, project.id])
    try {
      const task = await deployment.rollback(project.id)
      if (auth !== captureAuthGeneration()) return
      useWebsiteDeploymentsStore.getState().put(task, gateway)
      if (useWebsitesStore.getState().detailTarget?.id === project.id) openTask(task)
      useMessageStore.getState().notify({ tone: 'info', message: `已提交项目 ${project.name} 的回滚任务` })
    } catch (error) {
      if (auth === captureAuthGeneration()) setOperationError(messageOf(error, '回滚提交失败'))
    } finally {
      if (auth === captureAuthGeneration()) setRollbackIds((ids) => ids.filter((id) => id !== project.id))
    }
  }

  // 空态上下等分留白。窄屏页头已占用 3rem，在底部留出对应空间。
  return (
    <div className={empty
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
              <RefreshButton onPress={() => { void Promise.all([load(gateway), loadTasks(gateway), recheck(gateway)]) }} busy={refreshing || rechecking} />
            </div>
            <Button variant="outline" type="button" onClick={openCreate}
              className={`mr-10 ml-auto shrink-0 whitespace-nowrap ${TOOL_BUTTON_CLASS}`}>
              添加项目
            </Button>
          </div>
        </ButtonPressFeedback>
        {refreshError ? <StaleDataBanner className="mb-3" error={refreshError} onRetry={() => void load(gateway)} /> : null}
        {taskError && <StaleDataBanner className="mb-3" error={taskError} onRetry={() => void loadTasks(gateway)} />}
        {projects.some((project) => project.deploymentTarget === 'static' || project.accessMode === 'domain') && (proxyStatus.state === 'unavailable' || proxyStatus.detail !== null) ? (
          <ProxyStatusBanner
            detail={proxyStatus.detail}
            unavailable={proxyStatus.state === 'unavailable'}
            reconciling={reconciling}
            onReconcile={() => void reconcileProxy(gateway)}
          />
        ) : null}
      </div>

      {empty ? (
        <EmptyState
          variant="page"
          title={noProjects ? '还没有网站项目' : '没有匹配的项目'}
          description={noProjects
            ? '点击右上角的「添加项目」，上传压缩包或从 Git 仓库导入代码。\n部署后，可在这里查看运行状态和日志。'
            : '试试其他关键词，或切换项目分类。'}
        />
      ) : (
        <ul aria-label="网站项目列表" className={CTL_CARD_GRID}>
          {pendingCards.map(task => (
            <li key={task.id} className="h-full min-w-0">
              <TemporaryProjectCard task={task} onOpen={openTask} />
            </li>
          ))}
          {filtered.map((project) => (
            <li key={project.id} className="h-full min-w-0">
              <WebsitesCard
                project={project}
                busy={isBusy(project.id)}
                update={updates.get(project.id)}
                onOpenTask={openTask}
                refreshing={refreshing}
                onOpenDetail={() => useWebsitesStore.getState().openDetail(gateway, project)}
                onToggleRunning={() =>
                  void useWebsitesStore
                    .getState()
                    .setRunning(gateway, project, project.runState !== 'running')
                }
                onOpenSettings={() => useWebsitesStore.getState().openSettings(project)}
                onOpenRemove={() => useWebsitesStore.getState().openRemove(project)}
              />
            </li>
          ))}
        </ul>
      )}

      {createDialogOpen && <WebsitesCreateDialog closeLoading={useWebsitesStore.getState().closeCreate} history={history} onOpenTask={openTask} />}
      {dialog && <WebsitesCreateDialog closeLoading={() => setDialog(undefined)} project={dialog.project} existingTask={dialog.task}
        retry={dialog.retry} onClose={() => setDialog(undefined)} />}
      {/* 设置弹窗的表单初始值取自 settingsTarget，必须条件挂载：
          常驻挂载时 useState 惰性初始化只跑一次（目标是 undefined），预填会永久失效。 */}
      {settingsTarget ? <WebsitesSettingsDialog closeLoading={useWebsitesStore.getState().closeSettings} key={settingsTarget.id} project={settingsTarget} /> : null}
      <WebsitesRemoveDialog />
      <WebsiteDetailSheet tasks={tasks} onOpenTask={openTask} isBusy={isBusy}
        onUpdate={project => {
          useWebsitesStore.getState().closeDetail()
          setDialog({ project })
        }}
        onRollback={project => void rollbackProject(project)} />
    </div>
  )
}
