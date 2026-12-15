/**
 * EasyUI SpringSelect, adapted for the shared Radix SelectDropdown.
 * Copyright (c) 2026 Suraj Maurya, MIT. See ./LICENSE and ./upstream.json.
 */
import type { ComponentProps } from 'react'
import * as DropdownMenu from '@radix-ui/react-dropdown-menu'
import { motion, useReducedMotion } from 'framer-motion'
import { ChevronDown } from 'lucide-react'
import { motionTransitions } from './motion-tokens'
import { cn } from './utils'

export const springSelectTrigger =
  'relative flex w-full items-center justify-between gap-2 rounded-full border border-line bg-surface-raised px-3 text-left text-[13px] text-fg transition-colors hover:border-control-line data-[state=open]:border-control-line'

export function SpringSelectArrow({ open }: { open: boolean }) {
  const reduced = useReducedMotion()
  return (
    <motion.span
      aria-hidden
      className="shrink-0 text-fg-muted"
      initial={false}
      animate={{ rotate: open ? 180 : 0 }}
      transition={reduced ? { duration: 0 } : motionTransitions.springSnappy}
    >
      <ChevronDown size={14} />
    </motion.span>
  )
}

/** Radix owns positioning, dismissal and focus. Animate only the menu surface. */
export function SpringSelectContent({ children, className, ...props }: ComponentProps<typeof DropdownMenu.Content>) {
  const reduced = useReducedMotion()
  return (
    <DropdownMenu.Content
      {...props}
      asChild
      className={cn(className, 'rounded-[20px]')}
    >
      <motion.div
        data-easyui="spring-select-menu"
        initial={reduced ? false : { opacity: 0, y: -6, scale: 0.98 }}
        animate={{ opacity: 1, y: 0, scale: 1 }}
        transition={motionTransitions.springSnappy}
        style={{ transformOrigin: 'var(--radix-dropdown-menu-content-transform-origin)' }}
      >
        {children}
      </motion.div>
    </DropdownMenu.Content>
  )
}
