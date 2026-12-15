/**
 * EasyUI AnimatedTabs, adapted for a controlled external panel.
 * Copyright (c) 2026 Suraj Maurya, MIT. See ./LICENSE and ./upstream.json.
 */
import { motion, useReducedMotion } from 'framer-motion'
import type { ReactNode } from 'react'
import { Button } from '../Button'
import { motionTransitions } from './motion-tokens'
import { cn } from './utils'

export function AnimatedTabs<T extends string>({ tabs, activeTab, onChange, ariaLabel, panelId }: {
  tabs: readonly { id: T; label: string; icon?: ReactNode }[]
  activeTab: T
  onChange: (id: T) => void
  ariaLabel: string
  panelId: string
}) {
  const reduced = useReducedMotion()
  const indicator = 'absolute inset-x-0 bottom-0 h-0.5 rounded-full bg-fg'
  return (
    <div
      role="tablist"
      aria-label={ariaLabel}
      data-easyui="animated-tabs"
      className="flex h-[var(--ctl-height,2rem)] min-w-0 max-w-full items-center gap-6 overflow-x-auto select-none [scrollbar-width:none]"
    >
      {tabs.map((tab, index) => {
        const isActive = activeTab === tab.id
        return (
          <Button unstyled
            key={tab.id}
            type="button"
            pressFeedback={false}
            id={`${panelId}-tab-${tab.id}`}
            role="tab"
            aria-selected={isActive}
            aria-controls={panelId}
            tabIndex={isActive ? 0 : -1}
            onClick={() => onChange(tab.id)}
            onKeyDown={event => {
              let nextIndex: number
              if (event.key === 'ArrowRight') nextIndex = (index + 1) % tabs.length
              else if (event.key === 'ArrowLeft') nextIndex = (index - 1 + tabs.length) % tabs.length
              else if (event.key === 'Home') nextIndex = 0
              else if (event.key === 'End') nextIndex = tabs.length - 1
              else return
              event.preventDefault()
              const next = tabs[nextIndex]
              if (next) {
                onChange(next.id)
                document.getElementById(`${panelId}-tab-${next.id}`)?.focus()
              }
            }}
            className={cn(
              'focus-ring relative flex h-full shrink-0 cursor-pointer items-center gap-1.5 pb-1 text-sm leading-none whitespace-nowrap transition-colors focus-visible:-outline-offset-2',
              isActive ? 'font-semibold text-fg' : 'font-medium text-fg-muted hover:text-fg'
            )}
          >
            {isActive && (reduced
              ? <span aria-hidden data-easyui-indicator className={indicator} />
              : <motion.span aria-hidden data-easyui-indicator layoutId={`active-tab-indicator-${panelId}`}
                  className={indicator} transition={motionTransitions.springMorph} />)}
            {tab.icon && <span aria-hidden data-tab-icon>{tab.icon}</span>}
            {tab.label}
          </Button>
        )
      })}
    </div>
  )
}
