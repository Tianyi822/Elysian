/**
 * EasyUI source component, adapted for Elysian.
 * Copyright (c) 2026 Suraj Maurya — MIT, see ./LICENSE.
 * Upstream: src/components/ui/InteractiveTimeline.tsx
 * Adaptations are recorded in ./upstream.json.
 */
import { AnimatePresence, motion, useReducedMotion } from 'framer-motion'
import { useId, useState, type ReactNode } from 'react'
import { Button } from '../Button'
import { ChevronDown } from '../icons'
import { motionTransitions } from './motion-tokens'
import { cn } from './utils'

interface TimelineItem {
  id: string
  title: string
  icon: ReactNode
  current?: boolean
  badge?: ReactNode
  timestamp?: ReactNode
  content: ReactNode
}

export function InteractiveTimeline({ items }: { items: readonly TimelineItem[] }) {
  return (
    <ol data-easyui="interactive-timeline">
      {items.map((item, index) => <TimelineEntry key={item.id} item={item} defaultExpanded={index === 0} />)}
    </ol>
  )
}

function TimelineEntry({ item, defaultExpanded }: { item: TimelineItem; defaultExpanded: boolean }) {
  const [expanded, setExpanded] = useState(defaultExpanded)
  const contentId = useId()
  const reduced = useReducedMotion()
  return (
    <li aria-current={item.current || undefined} className="group/entry relative pb-3 last:pb-0 sm:pb-4">
      <span aria-hidden className="absolute top-7 -bottom-7 left-[17px] hidden w-0.5 bg-line group-last/entry:hidden min-[480px]:block" />
      <div className={cn('relative rounded-2xl border border-line transition-colors motion-reduce:transition-none min-[480px]:ml-[50px]',
        expanded ? 'bg-surface-raised/60' : 'hover:bg-surface-raised/50')}>
        <h3>
          <Button
            unstyled type="button" aria-expanded={expanded} aria-controls={contentId}
            onClick={() => setExpanded(value => !value)}
            className="group relative flex w-full cursor-pointer items-center gap-2 rounded-2xl px-4 py-3.5 text-left focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus sm:px-5 sm:py-4"
          >
            <span aria-hidden className={cn(
              'absolute top-2.5 -left-[51px] hidden size-9 place-items-center rounded-full border transition-colors motion-reduce:transition-none min-[480px]:grid',
              expanded ? 'border-fg bg-fg text-surface' : 'border-line bg-surface text-fg-muted group-hover:bg-surface-raised group-hover:text-fg',
            )}>{item.icon}</span>
            <span className="flex min-w-0 flex-1 flex-wrap items-center gap-x-3 gap-y-1 sm:justify-between">
              <span className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
                <span className="wrap-anywhere text-base font-semibold leading-6 tabular-nums">{item.title}</span>
                {item.badge}
              </span>
              {item.timestamp && <span className="w-full text-xs leading-5 text-fg-muted tabular-nums sm:w-auto">{item.timestamp}</span>}
            </span>
            <motion.span aria-hidden animate={{ rotate: expanded ? 180 : 0 }} initial={false}
              transition={{ duration: reduced ? 0 : 0.2 }} className="shrink-0 text-fg-muted group-hover:text-fg">
              <ChevronDown size={16} />
            </motion.span>
          </Button>
        </h3>
        <div id={contentId} inert={!expanded}>
          <AnimatePresence initial={false}>
            {expanded && (
              <motion.div
                key="details" className="overflow-hidden"
                initial={reduced ? false : { opacity: 0, height: 0 }}
                animate={{ opacity: 1, height: 'auto' }}
                exit={{ opacity: 0, height: 0 }}
                transition={reduced ? { duration: 0 } : motionTransitions.springGentle}
              >
                <div className="mx-4 border-t border-line py-4 sm:mx-5 sm:pb-5">{item.content}</div>
              </motion.div>
            )}
          </AnimatePresence>
        </div>
      </div>
    </li>
  )
}
