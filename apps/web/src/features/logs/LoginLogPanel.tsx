import { useCallback, useState } from 'react'
import { LOG_ENTRY_FETCH_LIMIT, LOGIN_LOG_STATUS_LABELS } from '@elysian/contracts'
import type { LoginLogEntry } from '@elysian/contracts'
import { isDockerRuntime } from '../../utils/isDockerRuntime'
import { useGateway } from '../../adapters/GatewayProvider'
import { formatLoginTime } from '../../components/format'
import { DataTable } from '../../components/DataTable'
import { Button } from '../../components/Button'
import { ChipGroup } from '../../components/ChipGroup'
import { ConfirmDialog } from '../../components/ConfirmDialog'
import { ToggleSwitch } from '../../components/ToggleSwitch'
import { RefreshButton } from '../../components/RefreshState'
import { StatusTag } from '../../components/StatusTag'
import type { StatusTone } from '../../components/StatusTag'
import { ErrorState, LoadingState } from '../../components/states/StateViews'
import { StaleDataBanner } from '../../components/states/StaleDataBanner'
import { DemoBadge } from '../../components/DemoBadge'
import { useLoginLogStore } from '../../stores/loginLogStore'
import type { LoginLogStatusFilter } from '../../stores/loginLogStore'
import { useLogReportNotifications } from './useLogReportNotifications'
import { useDebouncedSearch } from './useDebouncedSearch'
import { LogLoadOlder } from './LogLoadOlder'
import './logFilters.css'

/** 登录状态 → 状态标签色调：成功绿、失败红，文字标签同时常驻。 */
const STATUS_TONES: Record<LoginLogEntry['status'], StatusTone> = {
  success: 'success',
  failure: 'danger',
}

/** 状态筛选按钮表：全部 + 契约标签表里的两种结果。 */
const STATUS_FILTERS: readonly { value: LoginLogStatusFilter; label: string }[] = [
  { value: 'all', label: '全部' },
  { value: 'success', label: LOGIN_LOG_STATUS_LABELS.success },
  { value: 'failure', label: LOGIN_LOG_STATUS_LABELS.failure },
]

/**
 * 平台登录日志面板：表格上方是状态筛选与关键字搜索，下方为服务端筛选结果。
 * IP 与归属地拆成两列；用户代理整串截断展示，完整内容放悬停提示；
 * 每列都给显式宽度，只有用户代理列吃掉剩余空间，行高不随内容跳动。
 */
export function LoginLogPanel() {
  const gateway = useGateway()
  const [confirmLocation, setConfirmLocation] = useState(false)
  const onlineLocation = useLoginLogStore((s) => s.onlineLocationEnabled)
  const savingLocation = useLoginLogStore((s) => s.savingLocation)
  const fetchingLocations = useLoginLogStore((s) => s.fetchingLocations)
  const refreshLoginLocations = useLoginLogStore((s) => s.refreshLoginLocations)
  const locationError = useLoginLogStore((s) => s.locationError)
  const setOnlineLocation = useLoginLogStore((s) => s.setOnlineLocation)
  const status = useLoginLogStore((s) => s.status)
  const errorMessage = useLoginLogStore((s) => s.errorMessage)
  const entries = useLoginLogStore((s) => s.entries)
  const truncated = useLoginLogStore((s) => s.truncated)
  const skippedLines = useLoginLogStore((s) => s.skippedLines)
  const skippedFiles = useLoginLogStore((s) => s.skippedFiles)
  const statusFilter = useLoginLogStore((s) => s.statusFilter)
  const search = useLoginLogStore((s) => s.search)
  const refreshing = useLoginLogStore((s) => s.refreshing)
  const loadingOlder = useLoginLogStore((s) => s.loadingOlder)
  const olderError = useLoginLogStore((s) => s.olderError)
  const load = useLoginLogStore((s) => s.load)
  const loadOlder = useLoginLogStore((s) => s.loadOlder)
  const setStatusFilter = useLoginLogStore((s) => s.setStatusFilter)
  const setSearch = useLoginLogStore((s) => s.setSearch)

  useLogReportNotifications('登录日志', { ready: status === 'ready', truncated, skippedLines, skippedFiles, olderError })

  const reloadSearch = useCallback(() => void load(gateway), [gateway, load])
  const trimmedSearch = useDebouncedSearch(search, reloadSearch, statusFilter)

  if (status === 'loading' || status === 'idle') {
    return <LoadingState label="正在加载登录日志…" />
  }

  if (status === 'error') {
    return <ErrorState title="登录日志加载失败" description={errorMessage} onRetry={() => void load(gateway)} />
  }


  const notices: string[] = []
  if (truncated) notices.push(`仅显示最近 ${LOG_ENTRY_FETCH_LIMIT} 条`)
  if (skippedLines > 0) notices.push(`有 ${skippedLines} 行无法解析，已跳过`)
  if (skippedFiles > 0) notices.push(`有 ${skippedFiles} 个日志文件读取失败，已跳过`)

  const querying = refreshing && !loadingOlder

  return (
    <div>
      {errorMessage ? <StaleDataBanner error={errorMessage} onRetry={() => void load(gateway)} /> : null}
      {locationError && <p className="mb-3 text-xs text-danger" role="alert">{locationError}</p>}
      {isDockerRuntime() ? null : <DemoBadge as="p" className="mb-3 text-sm text-fg-muted" />}
      {notices.length > 0 ? (
        <p role="status" className="mb-3 text-xs text-fg-muted">
          {notices.join('；')}
        </p>
      ) : null}

      <DataTable ariaLabel="登录日志表" rows={entries} query={search} onQueryChange={setSearch} showRowCount={false}
        className="log-filter-table login-log-table"
        searchAction={<div className="flex items-center gap-2">
          <Button type="button" variant="outline" className="h-[var(--dt-control-height)] whitespace-nowrap"
            aria-label="获取归属地" title="将全部登录日志中的公网 IP 去重后提交给 IP 数据云，统一更新归属地"
            isLoading={fetchingLocations} loadingText="获取中" disabled={savingLocation}
            onClick={() => void refreshLoginLocations(gateway)}>
            获取归属地
          </Button>
          <RefreshButton className="dt-toolbar-control-icon" label="刷新日志" busy={refreshing}
            disabled={loadingOlder || savingLocation || fetchingLocations} onPress={() => void load(gateway)} />
        </div>}
        toolbar={<>
          <ChipGroup ariaLabel="登录状态筛选" items={STATUS_FILTERS} value={statusFilter} onSelect={setStatusFilter} className="login-log-filter" />
          <label className="flex shrink-0 items-center gap-1 text-xs text-fg-muted">
            在线归属地
            <ToggleSwitch compact label="在线归属地" checked={onlineLocation} busy={savingLocation} disabled={fetchingLocations}
              onCheckedChange={enabled => enabled ? setConfirmLocation(true) : void setOnlineLocation(gateway, false)} />
          </label>
        </>}
        filterMode="external" emptyState={entries.length === 0 && !trimmedSearch && statusFilter === 'all' ? <><p className="font-medium">还没有登录日志</p><p className="text-sm text-fg-muted">登录成功或失败后，记录会出现在这里。</p></> : undefined} searchPlaceholder="搜索登录日志" selectionKey={statusFilter} busy={querying}
        columns={[
          { key: 'ip', header: 'IP 地址', primary: true, width: '160px', accessor: entry => entry.ip, cell: entry => <span className="tabular-nums">{entry.ip}</span> },
          { key: 'location', header: '归属地', width: 'minmax(140px,1fr)', accessor: entry => entry.location },
          { key: 'userAgent', header: '用户代理', width: 'minmax(180px,2fr)', accessor: entry => entry.userAgent, cell: entry => <span className="block truncate" title={entry.userAgent}>{entry.userAgent}</span> },
          { key: 'status', header: '登录状态', width: '110px', accessor: entry => LOGIN_LOG_STATUS_LABELS[entry.status], cell: entry => <StatusTag label={LOGIN_LOG_STATUS_LABELS[entry.status]} tone={STATUS_TONES[entry.status]} /> },
          { key: 'time', header: '时间', width: '176px', accessor: entry => new Date(entry.time), cell: entry => <span className="tabular-nums text-fg-muted">{formatLoginTime(entry.time)}</span> },
        ]} />

      <LogLoadOlder className="mt-3" hasMore={truncated} busy={loadingOlder} error={olderError} onLoad={() => void loadOlder(gateway)} />
      {confirmLocation && (
        <ConfirmDialog
          title="开启在线归属地？" describe confirmLabel="确认开启"
          description={<div className="mt-2 space-y-2 text-sm text-fg-muted">
            <p>面板会将新登录和历史记录中归属地未知的公网 IP 发送给 IP 数据云，查询地区和运营商。登录成功和失败的记录都会处理。</p>
            <p>后台会逐步补全记录，刷新日志即可查看。关闭后停止自动查询，仍可手动获取归属地。</p>
            {!isDockerRuntime() && <p>演示环境仅模拟开关，不会发送 IP。</p>}
          </div>}
          surface={{ className: 'w-[min(26rem,calc(100vw-2rem))] p-5 shadow-xl' }}
          onClose={() => setConfirmLocation(false)}
          onConfirm={() => { setConfirmLocation(false); void setOnlineLocation(gateway, true) }}
        />
      )}
    </div>
  )
}
