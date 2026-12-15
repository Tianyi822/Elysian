import { useId, type ReactNode } from 'react'
import { Link } from 'react-router'
import { LoadingOrb } from '../../components/LoadingOrb'
import { DonutUsage } from '../../components/easyui/DonutChart'
import { StatCardSurface } from '../../components/easyui/StatCard'
import { Bot, ChevronRight, Container, Database, Gauge, Globe, ShieldCheck, type IconComponent } from '../../components/icons'
import { useDashboardOverviewStore } from '../../stores/dashboardOverviewStore'
import { formatBytes } from '../../utils/formatBytes'
import './dashboard.css'

const counts = new Intl.NumberFormat('zh-CN')
const percentFormat = new Intl.NumberFormat('zh-CN', { style: 'percent', maximumFractionDigits: 1 })
const engines = ['MySQL', 'MariaDB', 'Redis', 'SQLite'] as const
const valueClass = 'text-2xl leading-7 font-semibold tracking-tight text-fg tabular-nums'
type CountMetric = { value?: number }

// 容量与单位一同换行，避免窄屏末行只剩 GiB。
function diskCapacity(bytes: number) {
  return formatBytes(bytes).replace(' ', '\u00a0')
}

function Heading({ icon: Icon, children }: { icon: IconComponent; children: ReactNode }) {
  return <h3 className="flex items-center gap-2 text-sm font-medium">
    <Icon size={18} className="shrink-0 text-fg-muted" aria-hidden />
    {children}
  </h3>
}

function ReadingStatus({ label }: { label: string }) {
  return <span role="status" className="inline-flex min-h-7 items-center gap-1.5 text-sm text-fg-muted">
    <LoadingOrb size={14} /><span className="sr-only">{label} 正在读取</span>
  </span>
}

function Count({ id, value, unit, loading, label }: {
  id?: string
  value?: number
  unit?: string
  loading: boolean
  label: string
}) {
  return <span id={id} className="flex flex-wrap items-baseline gap-x-1.5 text-sm text-fg-muted">
    {loading ? <ReadingStatus label={label} /> : <>
      <span className={valueClass}>{value === undefined ? '—' : counts.format(value)}</span>
      {unit && value !== undefined && <span>{unit}</span>}
    </>}
  </span>
}

function Summary({ title, icon, href, metric, unit }: {
  title: string
  icon: IconComponent
  href?: string
  metric?: CountMetric
  unit: string
}) {
  const id = useId()
  return (
    <div className="relative flex flex-wrap items-center justify-between gap-2 px-4 py-3 @xl:flex-col @xl:items-start @xl:py-4">
      <Heading icon={icon}>
        {href ? <Link to={href} aria-describedby={id}
          className="flex items-center gap-1 rounded-sm underline-offset-4 outline-none after:absolute after:inset-0 hover:underline focus-visible:ring-2 focus-visible:ring-focus">
          {title}<ChevronRight size={14} className="text-fg-muted" aria-hidden />
        </Link> : title}
      </Heading>
      <Count id={id} label={title} value={metric?.value} loading={!metric} unit={unit} />
    </div>
  )
}

function LinkedReading({ label, href, metric, unit, loadingLabel = label }: {
  label: string
  href: string
  metric?: CountMetric
  unit?: string
  loadingLabel?: string
}) {
  const id = useId()
  return <Link to={href} aria-label={label} aria-describedby={id}
    className="group/reading flex flex-col items-start gap-1 rounded-md text-sm text-fg-muted outline-none hover:text-fg focus-visible:ring-2 focus-visible:ring-focus">
    <span className="flex items-center gap-1 underline-offset-4 group-hover/reading:underline">
      {label}<ChevronRight size={14} aria-hidden />
    </span>
    <Count id={id} label={loadingLabel} value={metric?.value} loading={!metric} unit={unit} />
  </Link>
}

export function DashboardOverview() {
  const headingId = useId()
  const metrics = useDashboardOverviewStore(state => state.metrics)
  const disk = metrics.disk?.value
  const diskRatio = disk ? disk.usedBytes / disk.totalBytes : undefined

  return (
    <section aria-labelledby={headingId} className="@container mt-4 md:mt-6">
      <h2 id={headingId} className="mb-3 text-base font-semibold">运行概览</h2>
      <div className="grid gap-3 @4xl:grid-cols-4 @4xl:gap-4">
        <StatCardSurface className="@4xl:col-span-3 @min-[88rem]:flex-row">
          <div className="grid divide-y divide-line @xl:grid-cols-3 @xl:divide-x @xl:divide-y-0 @min-[88rem]:flex-3 @min-[88rem]:grid-cols-[1fr_1.25fr_0.9fr]">
            <Summary title="Ely 会话" icon={Bot} href="/agent" metric={metrics.agent} unit="个进行中" />
            <Summary title="防火墙端口" icon={ShieldCheck} href="/security?tab=firewall" metric={metrics.ports} unit="个已配置" />
            <Summary title="网站" icon={Globe} href="/websites" metric={metrics.websites} unit="个项目" />
          </div>

          <div className="grid flex-1 divide-y divide-line border-t border-line @xl:grid-cols-3 @xl:divide-x @xl:divide-y-0 @min-[88rem]:flex-4 @min-[88rem]:border-t-0 @min-[88rem]:border-l">
            <div className="px-4 py-3 @xl:py-4">
              <Heading icon={Container}>Docker</Heading>
              <div className="mt-2 grid grid-cols-2 gap-4">
                <LinkedReading label="容器" href="/docker?view=containers" metric={metrics.containers} />
                <LinkedReading label="镜像" href="/docker?view=images" metric={metrics.images} />
              </div>
            </div>
            <div className="px-4 py-3 @xl:col-span-2 @xl:py-4">
              <Heading icon={Database}>数据库</Heading>
              <div className="mt-2 grid grid-cols-2 gap-x-4 gap-y-3 text-sm text-fg-muted @xl:grid-cols-4">
                {engines.map(engine => {
                  const file = engine === 'SQLite'
                  const metric = file
                    ? metrics.sqlite
                    : metrics.databases ? { value: metrics.databases.value?.[engine] } : undefined
                  return <LinkedReading key={engine} label={engine}
                    href={`/databases?engine=${encodeURIComponent(engine)}`}
                    metric={metric} unit={file ? '文件' : '实例'}
                    loadingLabel={file ? 'SQLite 文件' : engine} />
                })}
              </div>
            </div>
          </div>
        </StatCardSurface>

        <StatCardSurface>
          <div className="overview-disk grid flex-1 items-center gap-x-2 gap-y-1 p-4">
            <Heading icon={Gauge}>根磁盘 /</Heading>
            <div className="overview-gauge relative justify-self-center">
              <DonutUsage className="w-full" percent={diskRatio === undefined ? undefined : diskRatio * 100} />
              <div className="absolute inset-x-0 bottom-1 flex justify-center @min-[88rem]:bottom-0">
                {metrics.disk
                  ? <span className={valueClass}>{diskRatio === undefined ? '—' : percentFormat.format(diskRatio)}</span>
                  : <ReadingStatus label="根磁盘" />}
              </div>
            </div>
            {disk && <p className="text-sm text-balance text-fg-muted tabular-nums">
              已用 {diskCapacity(disk.usedBytes)} / {diskCapacity(disk.totalBytes)}
            </p>}
          </div>
        </StatCardSurface>
      </div>
    </section>
  )
}
