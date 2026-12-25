import { useEffect, useMemo, useRef, useState } from 'react'
import { useSearchParams } from 'react-router'
import { Database, Download } from '../../components/icons'
import { SearchInput } from '../../components/SearchInput'
import type { ContainerStatus, DatabaseContainerInstance } from '@elysian/contracts'
import { CONTAINER_STATUS_LABELS } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { isDockerRuntime } from '../../utils/isDockerRuntime'
import { EmptyState, ErrorState, LoadingState } from '../../components/states/StateViews'
import { StaleDataBanner } from '../../components/states/StaleDataBanner'
import { RefreshButton } from '../../components/RefreshState'
import { CTL_CARD_GRID, CTL_TOOLBAR } from '../../components/formControl'
import { Button } from '../../components/Button'
import { ConfirmDialog } from '../../components/ConfirmDialog'
import { useSilentPolling } from '../../components/useSilentPolling'
import { IconButton } from '../../components/IconButton'
import { ChipGroup } from '../../components/ChipGroup'
import { TableCreateButton } from '../../components/TableCreateButton'
import { DockerDependencyEntry } from './DockerDependencyEntry'
import { CONTAINER_LIVE_RECONNECT_MESSAGE } from '../../utils/containerCopy'
import { useContainersStore } from '../../stores/containersStore'
import { useDatabaseStore } from '../../stores/databaseStore'
import { useDependencyProbeStore } from '../../stores/dependencyProbeStore'
import { ContainerCard } from './ContainerCard'
import { ContainerDetailSheet } from '../../components/ContainerDetailSheet'
import { ImageTable } from './ImageTable'
import { TerminalWindow } from './TerminalWindow'
import './containerToolbar.css'
import { deferredView } from '../../components/deferredView'

const ContainerCreateDialog = deferredView(() => import('./ContainerCreateDialog').then(m => m.ContainerCreateDialog))
const RealDatabaseCreateDialog = deferredView(() => import('../database/RealDatabaseCreateDialog').then(m => m.RealDatabaseCreateDialog))
const ImagePullDialog = deferredView(() => import('./ImagePullDialog').then(m => m.ImagePullDialog))

const STATUS_FILTERS: ReadonlyArray<{ value: ContainerStatus | 'all'; label: string }> = [
  { value: 'all', label: '全部' },
  { value: 'running', label: CONTAINER_STATUS_LABELS.running },
  { value: 'stopped', label: CONTAINER_STATUS_LABELS.stopped },
  { value: 'restarting', label: CONTAINER_STATUS_LABELS.restarting },
  { value: 'paused', label: CONTAINER_STATUS_LABELS.paused },
]

function ImagePullButton({ onPress }: { onPress: () => void }) {
  const label = '拉取镜像'
  return <IconButton asChild label={label} tooltipSide="bottom">
    <Button type="button" onClick={onPress} aria-label={label}
      className="image-pull-button h-[var(--dt-control-height)] whitespace-nowrap text-xs"
      leftIcon={<Download aria-hidden size={14} />}>
      <span className="image-pull-label">{label}</span>
    </Button>
  </IconButton>
}

export function ContainerPage() {
  const gateway = useGateway()
  const [query] = useSearchParams()
  const selectedContainer = query.get('containerId')
  const requestedView = query.get('view')
  const requestedTab = selectedContainer !== null || requestedView === 'containers' ? 'grid'
    : requestedView === 'images' ? 'images' : undefined
  const openedContainer = useRef<string | null>(null)
  const status = useContainersStore((s) => s.status)
  const errorMessage = useContainersStore((s) => s.errorMessage)
  const containers = useContainersStore((s) => s.containers)
  const statusFilter = useContainersStore((s) => s.statusFilter)
  const search = useContainersStore((s) => s.search)
  const view = useContainersStore((s) => s.tab)
  const liveStatus = useContainersStore((s) => s.liveStatus)
  const images = useContainersStore((s) => s.images)
  const imageRefreshStatus = useContainersStore((s) => s.imageRefreshStatus)
  const refreshImages = useContainersStore((s) => s.refreshImages)
  const load = useContainersStore((s) => s.load)
  const check = useDependencyProbeStore((s) => s.check)
  const setStatusFilter = useContainersStore((s) => s.setStatusFilter)
  const setSearch = useContainersStore((s) => s.setSearch)
  const openCreate = useContainersStore((s) => s.openCreate)
  const databaseRows = useDatabaseStore(s => s.databases)
  const loadDatabases = useDatabaseStore(s => s.load)
  const openDatabaseCreate = useDatabaseStore(s => s.openCreate)
  const createOpen = useContainersStore(s => s.createOpen)
  const databaseCreateOpen = useDatabaseStore(s => s.createOpen && s.createKind === 'container')
  const removeDatabase = useDatabaseStore(s => s.removeContainer)
  const removingDatabaseIds = useDatabaseStore(s => s.removingContainerIds)
  const [cleanup, setCleanup] = useState<DatabaseContainerInstance>()
  const databaseById = useMemo(() => new Map(databaseRows.map(row => [row.containerId, row])), [databaseRows])
  const missingDatabases = databaseRows.filter(row => row.status === 'missing')
  const currentCleanup = missingDatabases.find(row => row.id === cleanup?.id)
  const cleanupChanged = !currentCleanup || currentCleanup.volumeName !== cleanup?.volumeName || currentCleanup.source !== cleanup?.source
  // 拉取弹窗只在镜像视图用，开关留在页面本地即可，不入全局 store。
  const [pullOpen, setPullOpen] = useState(false)

  useEffect(() => {
    void load(gateway)
    // 依赖检测幂等：切页重挂不重探，报告由探测层消费。
    void check(gateway)
  }, [gateway, load, check])

  useSilentPolling(() => loadDatabases(gateway, { kind: 'container', silent: true }), {
    intervalMs: 15_000, immediate: true, enabled: view === 'grid', scope: gateway,
  })
  useEffect(() => {
    if (requestedTab) useContainersStore.getState().setTab(requestedTab)
  }, [requestedTab, selectedContainer])
  useEffect(() => {
    if (!selectedContainer) { openedContainer.current = null; return }
    if (openedContainer.current === selectedContainer) return
    if (containers.some(row => row.id === selectedContainer)) {
      openedContainer.current = selectedContainer
      useContainersStore.getState().openDetail(selectedContainer)
    } else if (databaseById.get(selectedContainer)?.status === 'missing') {
      const target = document.getElementById(`database-cleanup-${selectedContainer}`)
      if (target) {
        openedContainer.current = selectedContainer
        target.scrollIntoView?.({ block: 'nearest' })
        target.focus()
      }
    }
  }, [containers, selectedContainer, databaseById])

  if (status !== 'ready') {
    return (
      <>
        <DockerDependencyEntry className="mb-4" onReady={() => load(gateway)} />
        {status === 'error' ? (
          <ErrorState
            title="容器数据加载失败"
            description={errorMessage}
            onRetry={() => void load(gateway)}
          />
        ) : (
          <LoadingState label="正在加载容器数据…" />
        )}
      </>
    )
  }

  const keyword = search.trim().toLowerCase()
  const filtered = containers.filter(
    (container) =>
      (statusFilter === 'all' || container.status === statusFilter) &&
      container.name.toLowerCase().includes(keyword),
  )

  return (
    <div className="mb-6">
      {errorMessage ? <StaleDataBanner className="mb-3" error={errorMessage} onRetry={() => void load(gateway)} /> : null}
      {liveStatus === 'connecting' ? (
        <p
          role="status"
          className="mb-4 rounded-xl border border-warning/40 bg-warning/10 px-4 py-2 text-xs text-warning"
        >
          {CONTAINER_LIVE_RECONNECT_MESSAGE}
        </p>
      ) : null}
      {view === 'grid' ? (
        <div className={`${CTL_TOOLBAR} rect-toolbar container-grid-toolbar mb-4 panel-surface px-3 py-3 sm:px-4`}>
          <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
            <ChipGroup ariaLabel="状态筛选" items={STATUS_FILTERS} value={statusFilter} onSelect={setStatusFilter}
              className="items-start" />
            <div className="container-grid-toolbar-actions">
              <SearchInput id="container-search" label="搜索容器名称" value={search} onChange={setSearch} />
              <div className="flex items-center gap-2">
                <TableCreateButton label="创建容器" onPress={openCreate} />
                <TableCreateButton label="创建数据库容器" icon={Database} variant="outline" onPress={() => openDatabaseCreate('container')} />
              </div>
            </div>
          </div>
          <DockerDependencyEntry className="mt-2" onReady={() => load(gateway)} />
        </div>
      ) : null}

      {view === 'images' ? (
        <>
          <DockerDependencyEntry className="mb-3" onReady={() => load(gateway)} />
          <ImageTable images={images} containers={containers} busy={imageRefreshStatus === 'loading'}
            searchAction={<RefreshButton onPress={() => void refreshImages(gateway)}
              busy={imageRefreshStatus === 'loading'} label="刷新镜像" className="dt-toolbar-control-icon" />}
            toolbar={<ImagePullButton onPress={() => setPullOpen(true)} />}
          />
        </>
      ) : filtered.length === 0 ? (
        <EmptyState
          title={containers.length === 0 ? '还没有容器' : '没有匹配的容器'}
          description={
            containers.length === 0
              ? isDockerRuntime()
                ? '这台机器上还没有容器。'
                : '当前演示数据集没有容器。可以刷新重试。'
              : '换个筛选条件或清空搜索词再试。'
          }
        />
      ) : (
        <ul aria-label="容器列表" className={CTL_CARD_GRID}>
          {filtered.map((container) => (
            <li key={container.id} aria-label={container.name} className="h-full">
              <ContainerCard container={container} database={databaseById.get(container.id)} />
            </li>
          ))}
        </ul>
      )}

      {view === 'grid' && missingDatabases.length > 0 && <section aria-label="待清理的数据库容器" className="mt-4 space-y-2">
        <h2 className="text-sm font-semibold">待清理的数据库容器</h2>
        <ul className="grid gap-2">
          {missingDatabases.map(row => <li key={row.id} id={`database-cleanup-${row.id}`} tabIndex={-1}
            className="flex flex-wrap items-center justify-between gap-3 panel-surface p-3 focus-visible:outline-2 focus-visible:outline-focus">
            <div className="min-w-0 space-y-1 text-sm wrap-anywhere">
              <p className="font-medium">{row.name}</p>
              <p className="text-xs text-fg-muted">{row.source === 'managed' && row.volumeName ? <code>{row.volumeName}</code> : '剩余面板登记'}</p>
            </div>
            <Button variant="destructive" type="button" isLoading={removingDatabaseIds.includes(row.id)} onClick={() => setCleanup(row)}>
              {row.source === 'managed' && row.volumeName ? '删除专属卷及登记' : '清理登记'}
            </Button>
          </li>)}
        </ul>
      </section>}
      {cleanup && <ConfirmDialog title={`清理「${cleanup.name}」？`} confirmLabel="确认清理" danger
        description={<p className="mt-2 text-xs text-fg-muted wrap-anywhere">容器 ID：{cleanup.containerId}。{cleanup.source === 'managed' && cleanup.volumeName
          ? `将删除专属卷 ${cleanup.volumeName} 中的全部数据及面板登记。此操作无法撤销。` : '将清理已不存在容器的面板登记。'}</p>}
        busy={cleanupChanged} onClose={() => setCleanup(undefined)} onConfirm={() => { setCleanup(undefined); void removeDatabase(gateway, cleanup.id) }}>
        {cleanupChanged && <p role="status" className="text-xs text-warning">登记已变化，请关闭后重新核对。</p>}
      </ConfirmDialog>}

      {createOpen && <ContainerCreateDialog closeLoading={useContainersStore.getState().closeCreate} />}
      {databaseCreateOpen && <RealDatabaseCreateDialog closeLoading={useDatabaseStore.getState().closeCreate} engine="MySQL" chooseEngine />}
      {pullOpen ? <ImagePullDialog closeLoading={() => setPullOpen(false)} onClose={() => setPullOpen(false)} /> : null}
      <ContainerDetailSheet />
      <TerminalWindow />
    </div>
  )
}
