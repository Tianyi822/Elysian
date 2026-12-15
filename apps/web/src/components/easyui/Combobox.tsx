/**
 * EasyUI Combobox option panel, adapted to Radix radio items.
 * Copyright (c) 2026 Suraj Maurya, MIT. See ./LICENSE and ./upstream.json.
 */
import { useState, type ComponentProps } from 'react'
import * as DropdownMenu from '@radix-ui/react-dropdown-menu'
import { motion, useReducedMotion } from 'framer-motion'

const spring = { type: 'spring', stiffness: 520, damping: 40, mass: 0.6 } as const

export const comboboxOptionClass =
  'relative flex min-h-11 cursor-pointer items-center justify-between gap-2.5 rounded-[14px] px-3 py-2 text-left leading-5 text-fg-muted outline-none transition-colors motion-reduce:transition-none data-[highlighted]:text-fg data-[state=checked]:font-medium data-[state=checked]:text-fg'

/** Radix moves focus for both pointer and keyboard navigation. Measure in
 * group coordinates so the highlight scrolls together with its row. */
export function ComboboxOptions({ children, ...props }: ComponentProps<typeof DropdownMenu.RadioGroup>) {
  const reduced = useReducedMotion()
  const [box, setBox] = useState<{ y: number; height: number } | null>(null)
  return (
    <DropdownMenu.RadioGroup
      {...props}
      data-easyui="combobox-options"
      className="group/options relative"
      onFocus={event => {
        const item = event.target.closest<HTMLElement>('[role="menuitemradio"]')
        if (item) setBox({ y: item.offsetTop, height: item.offsetHeight })
      }}
    >
      {/* Radix briefly focuses the menu between rows. Keep the same spring alive. */}
      {box && (
        <motion.div
          aria-hidden
          initial={false}
          animate={box}
          transition={reduced ? { duration: 0 } : spring}
          className="pointer-events-none absolute inset-x-0 top-0 py-0.5 opacity-0 transition-opacity duration-100 group-focus-within/options:opacity-100 motion-reduce:transition-none"
        >
          <div className="h-full rounded-[14px] bg-nav-selected" />
        </motion.div>
      )}
      {children}
    </DropdownMenu.RadioGroup>
  )
}
