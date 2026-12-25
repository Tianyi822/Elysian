import { useEffect, useState } from 'react'
import { useSearchParams } from 'react-router'
import { DATABASE_TAB_ENGINES, type DatabaseEngine } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { Button } from '../../components/Button'
import { CTL_CARD_GRID } from '../../components/formControl'
import { IconButton } from '../../components/IconButton'
import { Plus } from '../../components/icons'
import { ErrorState, EmptyState, LoadingState } from '../../components/states/StateViews'
import { StaleDataBanner } from '../../components/states/StaleDataBanner'
import { useSilentPolling } from '../../components/useSilentPolling'
import { useDatabaseStore } from '../../stores/databaseStore'
import { useDependencyProbeStore } from '../../stores/dependencyProbeStore'
import { DatabaseContainerCard } from './DatabaseContainerCard'
import { DatabaseContainerEmptyState } from './DatabaseContainerEmptyState'
import { DatabaseEngineSwitch } from './DatabaseEngineSwitch'
import { createTaskReader, DatabaseLogicalTasks } from './DatabaseLogicalTasks'
import { projectDatabaseCards } from './projectDatabaseCard'
import { SqliteFileCard } from './SqliteFileCard'
import { deferredView } from '../../components/deferredView'

const RealDatabaseCreateDialog = deferredView(() => import('./RealDatabaseCreateDialog').then(m => m.RealDatabaseCreateDialog))
const DatabaseCreateDialog = deferredView(() => import('./databaseEditors').then(m => m.DatabaseCreateDialog))
const DatabaseLogicalCreateDialog = deferredView(() => import('./databaseEditors').then(m => m.DatabaseLogicalCreateDialog))

export function DatabasePage() {
  const gateway = useGateway()
  const [query, setQuery] = useSearchParams()
  const storedEngine = useDatabaseStore((state) => state.tab)
  const requestedEngine = DATABASE_TAB_ENGINES.find(candidate => candidate === query.get('engine'))
  const engine = requestedEngine ?? storedEngine
  const sqlite = engine === 'SQLite'
  const sql = engine === 'MySQL' || engine === 'MariaDB'
  const kind = sqlite ? 'file' : 'container'
  const status = useDatabaseStore((state) => sqlite ? state.sqliteStatus : state.status)
  const databases = useDatabaseStore((state) => state.databases)
  const sqliteFiles = useDatabaseStore((state) => state.sqliteFiles)
  const errorMessage = useDatabaseStore((state) => sqlite ? state.sqliteErrorMessage : state.errorMessage)
  const refreshing = useDatabaseStore((state) => sqlite ? state.sqliteRefreshing : state.refreshing)
  const load = useDatabaseStore((state) => state.load)
  const openCreate = useDatabaseStore((state) => state.openCreate)
  const createOpen = useDatabaseStore((state) => state.createOpen)
  const createKind = useDatabaseStore((state) => state.createKind)
  const removingSqliteIds = useDatabaseStore((state) => state.removingSqliteIds)
  const removeSqliteFile = useDatabaseStore((state) => state.removeSqliteFile)
  const check = useDependencyProbeStore((state) => state.check)
  const [logicalEngine, setLogicalEngine] = useState<'MySQL' | 'MariaDB'>()
  const [readTasks] = useState(createTaskReader)
  const [taskRevision, setTaskRevision] = useState(0)

  useEffect(() => {
    if (!requestedEngine) return
    useDatabaseStore.getState().setTab(requestedEngine as DatabaseEngine)
    setQuery(current => {
      if (!current.has('engine')) return current
      const updated = new URLSearchParams(current)
      updated.delete('engine')
      return updated
    }, { replace: true })
  }, [requestedEngine, setQuery])
  useEffect(() => {
    void load(gateway, { silent: true, kind })
    // 依赖检测幂等：切页重挂不重探，报告由探测层消费。
    void check(gateway)
  }, [gateway, load, check, kind])
  useSilentPolling(() => load(gateway, { silent: true, kind }), { intervalMs: 15_000, scope: kind })

  const filtered = databases.filter((row) => row.engine === engine)
  const cards = projectDatabaseCards(filtered)
  const empty = status === 'ready' && (sqlite ? sqliteFiles.length === 0 : cards.length === 0)
  const refresh = () => { void load(gateway, { kind }); setTaskRevision(revision => revision + 1) }
  const addLabel = sqlite ? '添加 SQLite 文件' : '添加数据库'
  const addDatabase = () => {
    if (sql && filtered.some(row => row.status !== 'missing')) setLogicalEngine(engine)
    else openCreate(sqlite ? 'file' : 'container')
  }

  return (
    <>
      <section aria-label="数据库页头"
        className="flex h-[var(--shell-header-height)] shrink-0 items-center gap-2 pl-[52px] pr-[calc(var(--message-edge)+var(--message-button-size)+0.5rem)] md:pl-6">
        <DatabaseEngineSwitch onRefresh={refresh} refreshing={refreshing} />
        {(sqlite || sql) && (
          <IconButton asChild label={addLabel} tooltipSide="bottom">
            <Button variant="primary" type="button" aria-label={addLabel} disabled={status !== 'ready'}
              onClick={addDatabase}
              className="h-8 shrink-0 whitespace-nowrap max-md:size-8 max-md:rounded-full max-md:px-0">
              <Plus size={16} aria-hidden className="md:hidden" />
              <span className="hidden md:inline">{addLabel}</span>
            </Button>
          </IconButton>
        )}
      </section>
      <section aria-label={sqlite ? 'SQLite 文件' : sql ? '数据库' : '数据库实例'}
        className={`hover-scrollbar min-h-0 flex-1 overflow-y-auto px-4 md:px-6 ${empty ? 'flex flex-col' : 'pb-6'}`}>
        {status === 'ready' && errorMessage ? <StaleDataBanner className="mb-3" error={errorMessage} onRetry={refresh} /> : null}
        {status === 'ready' && !sqlite && filtered.filter(row => row.source).map(row => <DatabaseLogicalTasks read={readTasks} key={row.id} instance={row} revision={taskRevision} />)}
        {status === 'error' ? (
          <ErrorState title={sqlite ? 'SQLite 文件加载失败' : '数据库数据加载失败'} description={errorMessage} onRetry={refresh} />
        ) : status !== 'ready' ? (
          <LoadingState label={sqlite ? '正在加载 SQLite 文件…' : '正在加载数据库数据…'} />
        ) : empty ? (
          <div className="my-auto">
            {sqlite ? <EmptyState
              variant="plain"
              title="没有 SQLite 文件"
              description="新建空库或上传独立 SQLite 快照。"
            /> : <DatabaseContainerEmptyState key={engine} engine={engine} instances={filtered}
              onInstall={() => openCreate('container')} onCreateDatabase={addDatabase} />}
          </div>
        ) : sqlite ? (
          <ul aria-label="SQLite 文件列表" className={CTL_CARD_GRID}>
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
        ) : (
          <>
            <ul
              aria-label={sql ? `${engine} 数据库列表` : `${engine} 数据库容器列表`}
              className={CTL_CARD_GRID}
            >
              {cards.map(({ row, database, key }) => (
                <li key={key} className="h-full">
                  <DatabaseContainerCard
                    row={row}
                    database={database}
                    refreshing={refreshing}
                  />
                </li>
              ))}
            </ul>
          </>
        )}
      </section>
      {createOpen && createKind === 'file' && <DatabaseCreateDialog closeLoading={useDatabaseStore.getState().closeCreate} />}
      {!sqlite && createOpen && createKind === 'container' && <RealDatabaseCreateDialog closeLoading={useDatabaseStore.getState().closeCreate} key={engine} engine={engine} />}
      {logicalEngine === engine && <DatabaseLogicalCreateDialog closeLoading={() => setLogicalEngine(undefined)} instances={filtered} onClose={() => setLogicalEngine(undefined)}
        onAccepted={() => { setLogicalEngine(undefined); setTaskRevision(revision => revision + 1) }} />}
    </>
  )
}
