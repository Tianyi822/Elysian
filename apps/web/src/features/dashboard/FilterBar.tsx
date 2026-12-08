import {
  TIME_RANGE_LABELS,
  TIME_RANGES,
  type TimeRange,
} from '../../contracts/resourceMetrics'
import { useNarrowViewport } from '../../app/layout/narrowViewport'
import { PillNavigation } from '../../components/easyui/PillNavigation'
import { GooeySelect } from '../../components/GooeySelect'
import { CTL_TOOLBAR } from '../../components/formControl'
import './dashboard.css'

const RANGES = TIME_RANGES

export function FilterBar({
  headingId,
  range,
  onRangeChange,
}: {
  headingId: string
  range: TimeRange
  onRangeChange: (range: TimeRange) => void
}) {
  // 窄屏（<768px）一律收进下拉，宽屏按内容宽度展开时间分段。
  const narrow = useNarrowViewport()
  // 侧栏展开后，按趋势区的可用宽度选择时间范围控件。
  const labelSlot = narrow ? 'hidden' : 'hidden @min-[45rem]:inline'
  const dropdownSlot = narrow ? 'block' : '@min-[45rem]:hidden'
  const flatSlot = narrow ? 'hidden' : 'hidden @min-[45rem]:flex'

  return (
    <section
      aria-label="筛选栏"
      className={`${CTL_TOOLBAR} dashboard-filters @container mb-3 flex flex-wrap items-center justify-between gap-2`}
    >
      <h2 id={headingId} className="shrink-0 text-base font-semibold">系统资源</h2>
      <div className="flex min-w-0 items-center gap-3">
        <span className={`shrink-0 text-sm text-fg-muted ${labelSlot}`}>时间范围</span>
        <div className={dropdownSlot}>
          <GooeySelect
            ariaLabel="时间范围"
            items={RANGES.map((value) => ({ value, label: TIME_RANGE_LABELS[value] }))}
            value={range}
            onSelect={onRangeChange}
          />
        </div>
        <PillNavigation
          ariaLabel="时间范围"
          items={RANGES.map((candidate) => ({ id: candidate, label: TIME_RANGE_LABELS[candidate] }))}
          value={range}
          onChange={(id) => { if (RANGES.includes(id as TimeRange)) onRangeChange(id as TimeRange) }}
          className={`max-w-full ${flatSlot}`}
        />

      </div>
    </section>
  )
}
