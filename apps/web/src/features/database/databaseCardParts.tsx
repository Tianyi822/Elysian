import type { ReactNode } from 'react'
import type { DatabaseEngine } from '@elysian/contracts'
import { formatDateTime } from '../../components/format'
import { Database, MariaDBLogo, MySQLLogo } from '../../components/icons'

/** 引擎标：MariaDB 与 MySQL 有官方 Logo，其余引擎（Redis、SQLite 等）回退通用数据库图标加中性配色。 */
function DatabaseMark({ engine }: { engine: DatabaseEngine }) {
  const mark =
    engine === 'MariaDB'
      ? {
          logo: <MariaDBLogo aria-hidden size={23} />,
          frame: 'border-warning/40 bg-warning/10 text-warning',
        }
      : engine === 'MySQL'
        ? {
            logo: <MySQLLogo aria-hidden size={23} />,
            frame: 'border-info/40 bg-info/10 text-info',
          }
        : {
            logo: <Database aria-hidden size={18} />,
            frame: 'border-control-line bg-surface-raised text-fg-muted',
          }

  return (
    <span
      aria-label={`${engine} 图标`}
      className={`inline-flex size-10 shrink-0 items-center justify-center rounded-lg border text-xs font-bold ${mark.frame}`}
    >
      {mark.logo}
    </span>
  )
}

export function DatabaseCardHeader({ engine, name, version, updatedAt, status }: {
  engine: DatabaseEngine
  name: string
  version: string
  updatedAt?: string
  status: ReactNode
}) {
  return (
    <div className="grid grid-cols-[auto_minmax(0,1fr)_auto] items-start gap-x-2 gap-y-0.5">
      <div className="row-span-2"><DatabaseMark engine={engine} /></div>
      <h3 className="pt-0.5 text-sm font-semibold wrap-anywhere">{name}</h3>
      {status}
      <div className="col-span-2 flex flex-wrap justify-between gap-x-2 text-xs text-fg-muted">
        <p className="wrap-anywhere">{engine} · {version}</p>
        {updatedAt && <time dateTime={updatedAt} className="tabular-nums text-fg-subtle">更新于 {formatDateTime(updatedAt)}</time>}
      </div>
    </div>
  )
}

export function FileStat({ icon, label, value }: { icon: ReactNode; label: string; value: string }) {
  return (
    <div className="tile">
      <div className="flex items-center gap-1.5">
        {icon}
        <span>{label}</span>
      </div>
      <p className="mt-1 font-medium tabular-nums text-fg wrap-anywhere">{value}</p>
    </div>
  )
}
