import { useState, type ReactNode } from 'react'
import { useNavigate } from 'react-router'
import type { DatabaseContainerEngine, DatabaseContainerInstance } from '@elysian/contracts'
import { Button } from '../../components/Button'
import { EmptyState } from '../../components/states/StateViews'
import { deferredView } from '../../components/deferredView'
import { canCreateLogicalDatabase } from './projectDatabaseCard'

const DatabaseAdoptDialog = deferredView(() => import('./databaseEditors').then(m => m.DatabaseAdoptDialog))

export function DatabaseContainerEmptyState({ engine, instances, onInstall, onCreateDatabase }: {
  engine: DatabaseContainerEngine
  instances: readonly DatabaseContainerInstance[]
  onInstall(): void
  onCreateDatabase(): void
}) {
  const navigate = useNavigate()
  const [adopting, setAdopting] = useState<DatabaseContainerInstance>()
  const existing = instances.filter(row => row.status !== 'missing')
  const running = existing.filter(row => row.status === 'running')
  const ready = running.find(canCreateLogicalDatabase)
  const adoptable = running.find(row => !row.source && !row.credentialsVerified && !row.needsAttention)
  const target = ready ?? adoptable ?? running[0] ?? existing[0]
  const containerLink = target ? `/docker?containerId=${encodeURIComponent(target.containerId)}` : '/docker?view=containers'

  let title: string
  let description: string
  let action: ReactNode
  if (existing.length === 0) {
    title = `尚未安装 ${engine}`
    description = instances.length > 0
      ? `原 ${engine} 容器已不存在，仅保留实例登记。请安装新实例，旧卷与登记可在 Docker 页核对处理。`
      : `未发现 ${engine} 容器。安装实例后${engine === 'Redis' ? '即可使用。' : '即可创建业务数据库。'}`
    action = <Button type="button" size="sm" onClick={onInstall}>安装 {engine}</Button>
  } else if (running.length === 0) {
    title = `${engine} 容器未启动`
    description = `已发现 ${existing.length} 个 ${engine} 容器，当前均已停止。请先在 Docker 页启动实例。`
    action = <Button type="button" size="sm" onClick={() => navigate(containerLink)}>前往启动容器</Button>
  } else if (ready) {
    title = `没有 ${engine} 业务数据库`
    description = `已有 ${running.length} 个运行中的 ${engine} 容器。可在现有实例中创建业务数据库，系统库和管理员账号不会显示在列表中。`
    action = <Button type="button" size="sm" onClick={onCreateDatabase}>创建业务数据库</Button>
  } else if (adoptable) {
    title = `${engine} 实例尚未接管`
    description = `已发现运行中的 ${engine} 容器。核验管理员凭据并接管实例后，即可在面板创建业务数据库。`
    action = <Button type="button" size="sm" onClick={() => setAdopting(adoptable)}>接管实例</Button>
  } else {
    title = `${engine} 实例需要处理`
    description = `已有运行中的 ${engine} 容器，但凭据尚未核验或实例存在待处理事项。请先查看容器和实例状态。`
    action = <Button type="button" size="sm" onClick={() => navigate(containerLink)}>查看容器</Button>
  }

  return <>
    <EmptyState variant="plain" title={title} description={description}
      action={<div className="mt-3 flex max-w-full flex-wrap items-center justify-center gap-2">
        {action}
        {existing.length > 0 && (ready || adoptable) && <Button type="button" variant="outline" size="sm" onClick={() => navigate(containerLink)}>查看容器</Button>}
        {existing.length === 0 && instances.length > 0 && <Button type="button" variant="outline" size="sm" onClick={() => navigate('/docker?view=containers')}>查看残留登记</Button>}
      </div>} />
    {adopting && <DatabaseAdoptDialog closeLoading={() => setAdopting(undefined)} containerId={adopting.id} name={adopting.name} engine={adopting.engine} onClose={() => setAdopting(undefined)} />}
  </>
}
