import { useCallback, useEffect, useLayoutEffect, useRef, useState, type HTMLAttributes } from 'react'
import './sidebarResize.css'

const STEP = 8

type Options = {
  enabled: boolean
  width: number
  min: number
  max: number
  onWidthChange(width: number): void
}

export function useSidebarResize({ enabled, width, min, max, onWidthChange }: Options) {
  const [previewWidth, setPreviewWidth] = useState<number | null>(null)
  const drag = useRef<{ handle: HTMLDivElement; pointerId: number; startX: number; startWidth: number } | null>(null)
  const currentWidth = previewWidth ?? width
  const clampWidth = useCallback((next: number) => Math.min(max, Math.max(min, Math.round(next))), [min, max])

  const endResize = useCallback(() => {
    const session = drag.current
    if (!session) return
    drag.current = null
    if (session.handle.hasPointerCapture(session.pointerId)) session.handle.releasePointerCapture(session.pointerId)
    setPreviewWidth(null)
  }, [])

  useLayoutEffect(() => { if (!enabled) endResize() }, [enabled, endResize])
  useEffect(() => {
    if (!enabled) return
    const move = (event: PointerEvent) => {
      const session = drag.current
      if (session?.pointerId !== event.pointerId) return
      setPreviewWidth(clampWidth(session.startWidth + event.clientX - session.startX))
    }
    const commit = (event: PointerEvent) => {
      const session = drag.current
      if (session?.pointerId !== event.pointerId) return
      if (event.clientX !== session.startX) {
        onWidthChange(clampWidth(session.startWidth + event.clientX - session.startX))
      }
      endResize()
    }
    const cancel = (event: PointerEvent) => { if (drag.current?.pointerId === event.pointerId) endResize() }
    window.addEventListener('pointermove', move, true)
    window.addEventListener('pointerup', commit, true)
    window.addEventListener('pointercancel', cancel, true)
    window.addEventListener('blur', endResize)
    return () => {
      window.removeEventListener('pointermove', move, true)
      window.removeEventListener('pointerup', commit, true)
      window.removeEventListener('pointercancel', cancel, true)
      window.removeEventListener('blur', endResize)
    }
  }, [enabled, clampWidth, endResize, onWidthChange])

  const handleProps = {
    role: 'separator',
    className: 'sidebar-resize-handle',
    tabIndex: 0,
    'aria-orientation': 'vertical',
    'aria-valuemin': min,
    'aria-valuemax': max,
    'aria-valuenow': currentWidth,
    'aria-valuetext': `${currentWidth} 像素`,
    'data-dragging': previewWidth !== null || undefined,
    onPointerDown(event) {
      if (!event.isPrimary || event.button !== 0 || drag.current) return
      event.preventDefault()
      const handle = event.currentTarget
      handle.focus({ preventScroll: true })
      drag.current = { handle, pointerId: event.pointerId, startX: event.clientX, startWidth: handle.parentElement?.getBoundingClientRect().width || width }
      try { handle.setPointerCapture(event.pointerId) }
      catch { /* 窗口监听仍可接续拖动。 */ }
    },
    onLostPointerCapture(event) {
      if (drag.current?.pointerId === event.pointerId) endResize()
    },
    onKeyDown(event) {
      let next: number
      switch (event.key) {
        case 'ArrowLeft': next = width - STEP; break
        case 'ArrowRight': next = width + STEP; break
        case 'Home': next = min; break
        case 'End': next = max; break
        default: return
      }
      event.preventDefault()
      if (!drag.current) onWidthChange(clampWidth(next))
    },
  } satisfies HTMLAttributes<HTMLDivElement> & { 'data-dragging': boolean | undefined }

  return { currentWidth, resizing: previewWidth !== null, handleProps }
}
