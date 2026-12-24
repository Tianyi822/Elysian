/**
 * EasyUI source component, adapted for Elysian.
 * Copyright (c) 2026 Suraj Maurya — MIT, see ./LICENSE.
 * Upstream: src/components/ui/SettleModal.tsx
 * Adaptations are recorded in ./upstream.json.
 */
import * as Dialog from '@radix-ui/react-dialog'
import { motion, useReducedMotion } from 'framer-motion'
import type { ReactNode } from 'react'
import { DialogCloseButton } from '../DialogSurface'
import { motionTransitions } from './motion-tokens'

interface SettleModalProps {
  title: string
  description: ReactNode
  icon: ReactNode
  closeLabel: string
  children: ReactNode
}

/** Radix 管理弹层和焦点，正文可以在固定标题下独立滚动。 */
export function SettleModal({ title, description, icon, closeLabel, children }: SettleModalProps) {
  const reduced = useReducedMotion()
  return (
    <Dialog.Portal>
      <Dialog.Overlay asChild>
        <motion.div
          className="fixed inset-0 z-[60] bg-overlay backdrop-blur-[3px]"
          initial={reduced ? false : { opacity: 0 }}
          animate={{ opacity: 1 }}
          transition={motionTransitions.easeSoft}
        />
      </Dialog.Overlay>
      <Dialog.Content asChild>
        <motion.div
          data-easyui="settle-modal"
          className="fixed top-1/2 left-1/2 z-[61] flex max-h-[min(44rem,calc(100dvh-2rem))] w-[min(42rem,calc(100vw-1.5rem))] -translate-x-1/2 -translate-y-1/2 flex-col overflow-hidden rounded-[20px] border border-line bg-surface text-fg shadow-2xl outline-none"
          initial={reduced ? false : { opacity: 0, scale: 0.94, y: 8 }}
          animate={{ opacity: 1, scale: reduced ? 1 : [0.94, 1.02, 1], y: 0 }}
          transition={{ duration: reduced ? 0 : 0.42, ease: [0.16, 1, 0.3, 1] }}
        >
          <motion.div
            className="flex min-h-0 flex-col"
            initial={reduced ? false : { opacity: 0, scale: 0.98, y: 4 }}
            animate={{ opacity: 1, scale: 1, y: 0 }}
            transition={reduced ? { duration: 0 } : { duration: 0.4, ease: [0.16, 1, 0.3, 1], delay: 0.05 }}
          >
            <header className="flex shrink-0 items-center gap-3 border-b border-line px-4 py-4 sm:px-6 sm:py-5">
              <span aria-hidden className="grid size-10 shrink-0 place-items-center rounded-xl border border-line bg-surface-raised">
                {icon}
              </span>
              <div className="min-w-0 flex-1">
                <Dialog.Title className="text-lg font-semibold leading-6 tracking-tight sm:text-xl">{title}</Dialog.Title>
                <Dialog.Description className="mt-1 text-xs leading-4 text-fg-muted">{description}</Dialog.Description>
              </div>
              <DialogCloseButton label={closeLabel} tooltip={false} />
            </header>
            {children}
          </motion.div>
        </motion.div>
      </Dialog.Content>
    </Dialog.Portal>
  )
}
