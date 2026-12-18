import { useLayoutEffect, useRef, useState } from 'react'
import { DATABASE_TAB_ENGINES } from '@elysian/contracts'
import type { DatabaseEngine } from '@elysian/contracts'
import { HeaderTabs } from '../../app/layout/HeaderTabs'
import type { HeaderTabItem } from '../../app/layout/HeaderTabs'
import { useNarrowViewport } from '../../app/layout/narrowViewport'
import { GooeySelect } from '../../components/GooeySelect'
import { RefreshButton } from '../../components/RefreshState'
import { useDatabaseStore } from '../../stores/databaseStore'
import { observeElementSize } from '../../utils/observeElementSize'

const ENGINE_TABS: readonly HeaderTabItem<DatabaseEngine>[] = DATABASE_TAB_ENGINES.map((engine) => ({
  value: engine,
  label: engine,
}))

export function DatabaseEngineSwitch({ onRefresh, refreshing }: { onRefresh: () => void; refreshing: boolean }) {
  const engine = useDatabaseStore((s) => s.tab)
  const setTab = useDatabaseStore((s) => s.setTab)
  const groupRef = useRef<HTMLDivElement>(null)
  const tabsProbeRef = useRef<HTMLDivElement>(null)
  const refreshRef = useRef<HTMLDivElement>(null)
  const [fits, setFits] = useState(true)
  const narrow = useNarrowViewport()

  useLayoutEffect(() => {
    const group = groupRef.current
    const tabs = tabsProbeRef.current
    const refresh = refreshRef.current
    if (!group || !tabs || !refresh) return
    const measure = () => {
      const gap = Number.parseFloat(getComputedStyle(group).columnGap) || 0
      const requiredWidth = tabs.getBoundingClientRect().width + gap + refresh.getBoundingClientRect().width
      setFits(requiredWidth <= group.getBoundingClientRect().width)
    }
    measure()
    return observeElementSize([group, tabs, refresh], measure)
  }, [])

  const expanded = !narrow && fits
  return (
    <div ref={groupRef} className="relative flex min-w-0 flex-1 items-center gap-2">
      {/* 固有宽度探针不参与布局，页签收起后仍可测量。 */}
      <div
        aria-hidden
        className="pointer-events-none invisible absolute top-0 left-0 w-0 overflow-hidden"
      >
        <div ref={tabsProbeRef} className="flex w-max">
          <HeaderTabs items={ENGINE_TABS} value={engine} onSelect={setTab} groupLabel="数据库类型" />
        </div>
      </div>

      <div className={expanded ? 'flex' : 'hidden'}>
        <HeaderTabs items={ENGINE_TABS} value={engine} onSelect={setTab} groupLabel="数据库类型" />
      </div>

      <GooeySelect
        ariaLabel="数据库类型"
        items={ENGINE_TABS}
        value={engine}
        onSelect={setTab}
        active={!expanded}
        className={expanded ? 'hidden' : 'inline-flex'}
      />
      <div ref={refreshRef} className="flex shrink-0">
        <RefreshButton onPress={onRefresh} busy={refreshing} />
      </div>
    </div>
  )
}
