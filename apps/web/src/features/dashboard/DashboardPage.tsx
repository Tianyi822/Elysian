import { useEventStreamStore } from '../../stores/eventStreamStore'
import { useEffect, useId, useState } from 'react'
import { useGateway } from '../../adapters/GatewayProvider'
import { DemoBadge } from '../../components/DemoBadge'
import { RefreshButton } from '../../components/RefreshState'
import { ErrorState, EmptyState, LoadingState } from '../../components/states/StateViews'
import { useFeedbackMessage } from '../../components/useFeedbackMessage'
import { useSilentPolling } from '../../components/useSilentPolling'
import { LIVE_OVERVIEW_KEYS, useDashboardOverviewStore } from '../../stores/dashboardOverviewStore'
import { useDashboardStore } from '../../stores/dashboardStore'
import { isDockerRuntime } from '../../utils/isDockerRuntime'
import { DashboardOverview } from './DashboardOverview'
import { FilterBar } from './FilterBar'
import { ResourceStatsSection } from './ResourceStatsSection'

export function DashboardPage() {
  const gateway = useGateway()
  const paused = useEventStreamStore(state => isDockerRuntime() && state.status === 'degraded')
  const resourcesHeadingId = useId()
  const status = useDashboardStore((state) => state.status)
  const resources = useDashboardStore((state) => state.resources)
  const range = useDashboardStore((state) => state.range)
  const resourcesRange = useDashboardStore((state) => state.resourcesRange)
  const refreshing = useDashboardStore((state) => state.refreshing)
  const errorMessage = useDashboardStore((state) => state.errorMessage)
  const load = useDashboardStore((state) => state.load)
  const setRange = useDashboardStore((state) => state.setRange)
  const loadOverview = useDashboardOverviewStore(state => state.load)
  const [refreshingOverview, setRefreshingOverview] = useState(false)

  useFeedbackMessage(resources ? errorMessage : undefined)

  useEffect(() => {
    void load(gateway, { silent: true })
    void loadOverview(gateway)
  }, [gateway, load, loadOverview])
  useSilentPolling(() => loadOverview(gateway, LIVE_OVERVIEW_KEYS), { intervalMs: 30_000, scope: gateway })

  const refresh = () => {
    setRefreshingOverview(true)
    void loadOverview(gateway).finally(() => setRefreshingOverview(false))
    void load(gateway)
  }

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <section aria-label="仪表盘页头"
        className="dashboard-filters shell-own-header flex min-h-[var(--shell-header-height)] shrink-0 items-center justify-between gap-2 pl-[52px] md:pl-6">
        <span aria-hidden="true" className="min-w-0 truncate text-base font-semibold">仪表盘</span>
        <div className="flex shrink-0 items-center gap-2">
          {!isDockerRuntime() && <DemoBadge className="demo-data-label text-xs text-fg-muted" />}
          <RefreshButton onPress={refresh} busy={refreshing || refreshingOverview} />
        </div>
      </section>
      <div className="min-h-0 flex-1 overflow-y-auto px-4 pb-4 md:px-6 md:pb-6">
        <section aria-labelledby={resourcesHeadingId}>
          <FilterBar headingId={resourcesHeadingId} range={range} onRangeChange={setRange} />
          {paused && <p role="status" className="mb-2 text-xs text-warning">实时连接中断，资源读数暂停更新，正在重新连接。</p>}
          {resources ? resources.length > 0 ? (
            <ResourceStatsSection resources={resources} refreshing={refreshing} range={resourcesRange ?? range} />
          ) : (
            <EmptyState title="暂无资源数据" description="当前时间范围没有可展示的采样。可以切换时间范围或刷新重试。" />
          ) : status === 'error' ? (
            <ErrorState title="仪表盘加载失败" description={errorMessage} onRetry={() => void load(gateway, { silent: true })} />
          ) : <LoadingState label="正在加载仪表盘…" />}
        </section>
        <DashboardOverview />
      </div>
    </div>
  )
}
