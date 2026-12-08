import { useId, type ReactNode } from 'react'
import { Link } from 'react-router'
import { LoadingOrb } from '../../components/LoadingOrb'
import { Badge } from '../../components/easyui/Badge'
import { DonutUsage } from '../../components/easyui/DonutChart'
import { StatCardSurface, statCardHeadingClass, statCardValueClass } from '../../components/easyui/StatCard'
import { Bot, ChevronRight, Container, Database, Gauge, Globe, ShieldCheck, type IconComponent } from '../../components/icons'
import { useDashboardOverviewStore } from '../../stores/dashboardOverviewStore'
import { formatBytes } from '../../utils/formatBytes'

const counts = new Intl.NumberFormat('zh-CN')
const percentFormat = new Intl.NumberFormat('zh-CN', { style: 'percent', maximumFractionDigits: 1 })
const engines = ['MySQL', 'MariaDB', 'Redis', 'SQLite'] as const

function OverviewCard({ title, icon: Icon, href, describedBy, centerBody = false, children }: {
  title: string
  icon: IconComponent
  href?: string
  describedBy?: string
  centerBody?: boolean
  children: ReactNode
}) {
  return (
    <StatCardSurface className="min-h-32 gap-3 p-4">
      <div className="flex items-center gap-2.5">
        <span className="grid size-8 shrink-0 place-items-center rounded-lg bg-surface-raised text-fg-muted">
          <Icon size={17} aria-hidden />
        </span>
        <h3 className={`min-w-0 flex-1 ${statCardHeadingClass}`}>
          {href ? <Link to={href} aria-describedby={describedBy} className="flex items-center justify-between gap-2 after:absolute after:inset-0 after:rounded-2xl hover:text-fg hover:after:ring-1 hover:after:ring-control-line focus-visible:outline-none focus-visible:after:ring-2 focus-visible:after:ring-focus">
            {title}<ChevronRight size={16} aria-hidden />
          </Link> : title}
        </h3>
      </div>
      {centerBody ? <div className="flex flex-1 flex-col justify-center gap-3">{children}</div> : children}
    </StatCardSurface>
  )
}

function ReadingStatus({ label }: { label?: string }) {
  const prefix = label ? `${label} ` : ''
  return <span role="status" className="inline-flex items-center gap-1.5 text-xs text-fg-subtle">
    <LoadingOrb size={12} />{prefix}正在读取
  </span>
}

function Count({ id, value, unit, className = '' }: {
  id?: string
  value?: number
  unit?: string
  className?: string
}) {
  return <span id={id} className={`flex flex-wrap items-baseline gap-x-1.5 ${className}`}>
    <span className={statCardValueClass}>
      {value === undefined ? '—' : counts.format(value)}
    </span>
    {unit && value !== undefined && <span className="text-xs text-fg-subtle">{unit}</span>}
  </span>
}

function CountBadge({ id, value, unit }: { id?: string; value?: number; unit?: string }) {
  return (
    <Badge id={id} animateChanges={false} className="gap-1 px-1.5 text-sm text-fg tabular-nums">
      <span>{value === undefined ? '—' : counts.format(value)}</span>
      {unit && value !== undefined && <span className="font-normal text-fg-muted">{unit}</span>}
    </Badge>
  )
}

function DockerReading({ label, href, value, loading }: {
  label: string
  href: string
  value?: number
  loading: boolean
}) {
  const countId = useId()
  return <div className="min-w-0">
    <Link to={href} aria-label={label} aria-describedby={countId}
      className="group/reading flex min-h-8 flex-wrap content-center items-center gap-x-1.5 gap-y-1 rounded-lg text-sm text-fg-muted outline-none hover:text-fg focus-visible:ring-2 focus-visible:ring-focus">
      <span className="whitespace-nowrap underline-offset-4 group-hover/reading:underline">
        {label}
      </span>
      <CountBadge id={countId} value={value} />
      <ChevronRight size={14} className="shrink-0" aria-hidden />
    </Link>
    {loading && <ReadingStatus />}
  </div>
}

export function DashboardOverview() {
  const headingId = useId()
  const agentCountId = useId()
  const metrics = useDashboardOverviewStore(state => state.metrics)
  const disk = metrics.disk?.value
  const diskRatio = disk ? disk.usedBytes / disk.totalBytes : undefined

  return (
    <section aria-labelledby={headingId} className="@container mt-4 md:mt-6">
      <h2 id={headingId} className="mb-3 text-base font-semibold">运行概览</h2>
      <div className="grid grid-cols-1 gap-3 @min-[31rem]:grid-cols-2 @min-[52rem]:grid-cols-3 md:gap-4">
        <OverviewCard title="Ely 会话" icon={Bot} href="/agent" describedBy={agentCountId} centerBody>
          <Count id={agentCountId} value={metrics.agent?.value} unit="个进行中" className="translate-y-1" />
          {!metrics.agent && <ReadingStatus />}
        </OverviewCard>

        <OverviewCard title="Docker" icon={Container} centerBody>
          <div className="grid translate-y-1.5 grid-cols-2 gap-x-4">
            <DockerReading label="容器" href="/docker?view=containers" value={metrics.containers?.value} loading={!metrics.containers} />
            <DockerReading label="镜像" href="/docker?view=images" value={metrics.images?.value} loading={!metrics.images} />
          </div>
        </OverviewCard>

        <OverviewCard title="根磁盘 /" icon={Gauge}>
          <div className="flex flex-wrap items-end justify-between gap-2">
            <div className="space-y-1.5">
              <p className={statCardValueClass}>{diskRatio === undefined ? '—' : percentFormat.format(diskRatio)}</p>
              {disk && <p className="text-xs text-fg-subtle">已用 {formatBytes(disk.usedBytes)} / {formatBytes(disk.totalBytes)}</p>}
            </div>
            <DonutUsage className="w-[min(31%,7.5rem)]" percent={diskRatio === undefined ? undefined : diskRatio * 100} />
          </div>
          {!metrics.disk && <ReadingStatus />}
        </OverviewCard>

        <OverviewCard title="数据库" icon={Database}>
          <dl className="grid grid-cols-2 gap-x-4 gap-y-2 text-sm">
            {engines.map(engine => <div key={engine} className="flex flex-wrap items-center gap-x-1.5 gap-y-1">
              <dt className="text-fg-muted">{engine}</dt>
              <dd><CountBadge value={engine === 'SQLite' ? metrics.sqlite?.value : metrics.databases?.value?.[engine]}
                unit={engine === 'SQLite' ? '文件' : '实例'} /></dd>
            </div>)}
          </dl>
          {(!metrics.databases || !metrics.sqlite) && (
            <div className="flex flex-wrap gap-x-3 gap-y-1">
              {!metrics.databases && <ReadingStatus label="容器实例" />}
              {!metrics.sqlite && <ReadingStatus label="SQLite 文件" />}
            </div>
          )}
        </OverviewCard>

        <OverviewCard title="防火墙端口" icon={ShieldCheck} centerBody>
          <Count value={metrics.ports?.value} unit="个已配置" className="mt-1" />
          {!metrics.ports && <ReadingStatus />}
        </OverviewCard>

        <OverviewCard title="网站" icon={Globe} centerBody>
          <Count value={metrics.websites?.value} unit="个项目" className="mt-1" />
          {!metrics.websites && <ReadingStatus />}
        </OverviewCard>
      </div>
    </section>
  )
}
