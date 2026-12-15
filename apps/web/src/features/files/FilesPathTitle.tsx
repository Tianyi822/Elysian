import { useLayoutEffect, useRef, useState } from 'react'
import { motion, useReducedMotion } from 'framer-motion'
import { Button } from '../../components/Button'
import { IconButton } from '../../components/IconButton'
import { FolderUp } from '../../components/icons'
import { motionTransitions } from '../../components/easyui/motion-tokens'
import { observeElementSize } from '../../utils/observeElementSize'
import { filesPathSegments, parentFilesPath, pickPathDropCount, shortenDirectoryName } from './filesPath'
import { useFilesNavigation } from './useFilesNavigation'

export function FilesPathTitle() {
  const { path, go } = useFilesNavigation()
  const reduce = useReducedMotion()
  const slotRef = useRef<HTMLDivElement>(null)
  const titleRef = useRef<HTMLHeadingElement>(null)
  const probeRef = useRef<HTMLSpanElement>(null)
  const [display, setDisplay] = useState({ prefix: '', name: '/' })

  useLayoutEffect(() => {
    const slot = slotRef.current
    const title = titleRef.current
    const probe = probeRef.current
    if (!slot || !title?.parentElement || !probe) return
    const capsule = title.parentElement
    // 只测末尾四级，多留一段供省略判定。
    const segments = filesPathSegments(path).slice(-5)
    const name = segments.at(-1) ?? ''
    const measure = (text: string) => {
      probe.textContent = text
      return probe.getBoundingClientRect().width
    }
    let lastAvailable: number | undefined
    const update = () => {
      // 标题起点已扣除按钮和分隔线，右边界取整个可用槽，避免省略后反过来缩小预算。
      const style = getComputedStyle(capsule)
      const inset = (parseFloat(style.paddingRight) || 0) + (parseFloat(style.borderRightWidth) || 0)
      const available = slot.clientWidth
        ? slot.getBoundingClientRect().right - title.getBoundingClientRect().left - inset
        : Infinity
      if (available === lastAvailable) return
      lastAvailable = available
      const widths = segments.map(segment => measure('/' + segment))
      const drop = pickPathDropCount(widths, measure('…'), available)
      const prefix = (drop ? '…' : '') + segments.slice(drop, -1).map(segment => '/' + segment).join('')
      const current = '/' + shortenDirectoryName(name, available - measure(prefix + '/'), measure)
      setDisplay({ prefix, name: current })
    }
    update()
    return observeElementSize([slot], update)
  }, [path])

  return (
    <motion.div
      ref={slotRef}
      layout={reduce ? false : 'position'}
      transition={reduce ? { duration: 0 } : motionTransitions.springSmooth}
      className="relative min-w-0 flex-1 font-mono text-sm font-medium leading-none"
    >
      <div aria-hidden className="invisible absolute inset-0 overflow-hidden whitespace-pre">
        <span ref={probeRef} />
      </div>
      <div role="group" aria-label="当前路径"
        className="flex h-[var(--message-button-size)] w-fit max-w-full items-center gap-3 rounded-full border border-panel-line bg-surface pr-3">
        <IconButton asChild label="上一级" tooltipSide="bottom">
          <Button unstyled pressFeedback={false} type="button" aria-label="上一级"
            disabled={path === '/'} onClick={() => go(parentFilesPath(path))}
            className="focus-ring flex h-full shrink-0 items-center rounded-l-full text-fg transition-colors enabled:cursor-pointer enabled:hover:bg-surface-raised disabled:cursor-not-allowed disabled:opacity-50">
            <span className="border-r border-line px-3">
              <FolderUp aria-hidden size={15} />
            </span>
          </Button>
        </IconButton>
        <h1 ref={titleRef} title={path} aria-label={path} className="truncate text-fg">
          <span className="text-fg-muted">{display.prefix}</span>{display.name}
        </h1>
      </div>
    </motion.div>
  )
}
