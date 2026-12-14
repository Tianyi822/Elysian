import { useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import { IconButton } from '../../components/IconButton'
import { Search, X } from '../../components/icons'
import { useFilesStore } from '../../stores/filesStore'
import { observeElementSize } from '../../utils/observeElementSize'
import { FilesPathTitle } from './FilesPathTitle'
import './filesToolbar.css'

export function FilesToolbar({ children, selectionActive, refreshButton }: {
  children?: ReactNode
  selectionActive: boolean
  refreshButton: ReactNode
}) {
  const row = useRef<HTMLDivElement>(null)
  const [width, setWidth] = useState(Infinity)
  const [open, setOpen] = useState(false)
  const keyword = useFilesStore((state) => state.searchKeyword)
  const clearSearch = useFilesStore((state) => state.clearSearch)
  // 搜索框 240px、刷新 32px、两个 8px 间距，余下至少 180px 给路径。
  const compact = width < 468
  const expanded = compact && !selectionActive && !!children && (open || !!keyword)

  useLayoutEffect(() => {
    const element = row.current
    if (!element) return
    const measure = () => {
      if (element.clientWidth) setWidth(element.clientWidth)
    }
    measure()
    return observeElementSize([element], measure)
  }, [])

  const focusAfterToggle = useRef(false)
  useLayoutEffect(() => {
    if (!focusAfterToggle.current) return
    focusAfterToggle.current = false
    row.current?.querySelector<HTMLElement>(expanded ? 'input[type="search"]' : '.files-search-toggle')?.focus()
  }, [expanded])

  const toggleSearch = () => {
    focusAfterToggle.current = true
    if (expanded) clearSearch()
    setOpen(!expanded)
  }

  return (
    <div ref={row} role="group" aria-label="文件工具栏"
      className="files-toolbar flex shrink-0 items-center gap-2"
      data-compact={compact || undefined}
      data-expanded={expanded || undefined}
      data-selecting={selectionActive || undefined}
      onKeyDown={(event) => {
        if (expanded && event.key === 'Escape' && !event.nativeEvent.isComposing) {
          event.preventDefault()
          toggleSearch()
        }
      }}
    >
      {compact && !selectionActive && !expanded && (
        <IconButton label="搜索文件或目录" className="files-search-toggle" disabled={!children}
          tooltipSide="bottom" onPress={toggleSearch}>
          <Search aria-hidden size={16} />
        </IconButton>
      )}
      {children ?? <div className="dt-toolbar" aria-hidden />}
      {expanded && (
        <IconButton label="关闭搜索" className="files-search-toggle" tooltipSide="bottom" onPress={toggleSearch}>
          <X aria-hidden size={16} />
        </IconButton>
      )}
      {!expanded && !(compact && selectionActive) && <FilesPathTitle />}
      {!selectionActive && refreshButton}
    </div>
  )
}
