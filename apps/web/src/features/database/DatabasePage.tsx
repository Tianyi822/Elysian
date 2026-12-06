import { useEffect, useMemo } from 'react'
import { useGateway } from '../../adapters/GatewayProvider'
import { Button } from '../../components/Button'
import { ContainerDetailSheet } from '../../components/ContainerDetailSheet'
import { CTL_PRIMARY, CTL_TOOLBAR } from '../../components/formControl'
import { RefreshButton } from '../../components/RefreshState'
import { ErrorState, EmptyState, LoadingState } from '../../components/states/StateViews'
import { StaleDataBanner } from '../../components/states/StaleDataBanner'
import { useSilentPolling } from '../../components/useSilentPolling'
import { useContainersStore } from '../../stores/containersStore'
import { useDatabaseStore } from '../../stores/databaseStore'
import { useDependencyProbeStore } from '../../stores/dependencyProbeStore'
import { DatabaseContainerCard } from './DatabaseContainerCard'
import { DatabaseCreateDialog } from './DatabaseCreateDialog'
import { projectDatabaseCard } from './projectDatabaseCard'
import { SqliteFileCard } from './SqliteFileCard'

export function DatabasePage() {
  const gateway = useGateway()
  const engine = useDatabaseStore((state) => state.tab)
  const sqlite = engine === 'SQLite'
  const kind = sqlite ? 'file' : 'container'
  const status = useDatabaseStore((state) => sqlite ? state.sqliteStatus : state.status)
  const databases = useDatabaseStore((state) => state.databases)
  const sqliteFiles = useDatabaseStore((state) => state.sqliteFiles)
  const containers = useContainersStore((state) => state.containers)
  const openContainerDetail = useContainersStore((state) => state.openDetail)
  const errorMessage = useDatabaseStore((state) => sqlite ? state.sqliteErrorMessage : state.errorMessage)
  const refreshing = useDatabaseStore((state) => sqlite ? state.sqliteRefreshing : state.refreshing)
  const load = useDatabaseStore((state) => state.load)
  const openCreate = useDatabaseStore((state) => state.openCreate)
  const removingContainerIds = useDatabaseStore((state) => state.removingContainerIds)
  const removingSqliteIds = useDatabaseStore((state) => state.removingSqliteIds)
  const removeContainer = useDatabaseStore((state) => state.removeContainer)
  const removeSqliteFile = useDatabaseStore((state) => state.removeSqliteFile)
  const check = useDependencyProbeStore((state) => state.check)

  useEffect(() => {
    void load(gateway, { silent: true })
    // 依赖检测幂等：切页重挂不重探，报告由探测层消费。
    void check(gateway)
  }, [gateway, load, check])
  useSilentPolling(() => load(gateway, { silent: true }), { intervalMs: 15_000 })

  const containerById = useMemo(
    () => new Map(containers.map((container) => [container.id, container])),
    [containers],
  )

  const filtered = databases.filter((row) => row.engine === engine)
  const refresh = () => void load(gateway, { kind })

  return (
    <>
      <section aria-label={sqlite ? 'SQLite 文件' : '数据库实例'} className="mb-6">
        <div className={`${CTL_TOOLBAR} mb-4 flex flex-wrap items-center gap-2`}>
          <Button variant="primary" type="button" disabled={status !== 'ready'} onClick={() => openCreate(kind)} className={CTL_PRIMARY}>
            {sqlite ? '添加 SQLite 文件' : '添加数据库'}
          </Button>
          <RefreshButton onPress={refresh} busy={refreshing} />
        </div>
        {status === 'ready' && errorMessage ? <StaleDataBanner className="mb-3" error={errorMessage} onRetry={refresh} /> : null}
        {status === 'error' ? (
          <ErrorState title={sqlite ? 'SQLite 文件加载失败' : '数据库数据加载失败'} description={errorMessage} onRetry={refresh} />
        ) : status !== 'ready' ? (
          <LoadingState label={sqlite ? '正在加载 SQLite 文件…' : '正在加载数据库数据…'} />
        ) : sqlite ? (
          sqliteFiles.length === 0 ? (
            <EmptyState title="没有 SQLite 文件" description="新建空库或上传独立 SQLite 快照。" />
          ) : (
            <ul aria-label="SQLite 文件列表" className="grid grid-cols-[repeat(auto-fit,minmax(min(100%,18rem),1fr))] gap-4">
              {sqliteFiles.map((file) => (
                <li key={file.id} className="h-full">
                  <SqliteFileCard
                    file={file}
                    removing={removingSqliteIds.includes(file.id)}
                    onRemove={() => void removeSqliteFile(gateway, file.id)}
                  />
                </li>
              ))}
            </ul>
          )
        ) : filtered.length === 0 ? (
          <EmptyState
            title={`没有 ${engine} 数据库容器`}
            description="拉取镜像并创建新容器；本机已有数据库镜像的容器会自动出现在这里。"
          />
        ) : (
          /* 列数量内容区的实测宽度（容器查询）而非视口：侧边栏收展改变可用宽度，卡片随之增减，不会出现「空间变大卡片反而变小」的倒挂。 */
          <div className="@container">
            <ul
              aria-label={`${engine} 数据库容器列表`}
              className="grid grid-cols-[repeat(auto-fit,minmax(min(100%,20rem),1fr))] gap-4"
            >
              {filtered.map((row) => (
                <li key={row.id} className="h-full">
                  <DatabaseContainerCard
                    row={row}
                    view={projectDatabaseCard(row, containerById)}
                    removing={removingContainerIds.includes(row.id)}
                    refreshing={refreshing}
                    onJump={() => openContainerDetail(row.containerId)}
                    onRemove={() => void removeContainer(gateway, row.id)}
                  />
                </li>
              ))}
            </ul>
          </div>
        )}
      </section>
      <DatabaseCreateDialog />
      <ContainerDetailSheet />
    </>
  )
}
