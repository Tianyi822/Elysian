/**
 * EasyUI source components, adapted for Elysian.
 * Copyright (c) 2026 Suraj Maurya — MIT, see ./LICENSE.
 * Upstream: src/components/ui/Form.tsx
 * Revision: f7193ce6f96d38fb39734c0ed8be43567a7eee4a
 * Adaptations are recorded in ./upstream.json.
 */
import { forwardRef, type ComponentPropsWithoutRef } from 'react'
import { motion, useReducedMotion } from 'framer-motion'
import { DIALOG_FORM_FIELD_CLASS } from '../formControl'
import { motionTransitions } from './motion-tokens'
import { cn } from './utils'

const field = cn(DIALOG_FORM_FIELD_CLASS,
  'focus-visible:border-fg-muted focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus disabled:cursor-not-allowed disabled:opacity-60')

export const Input = forwardRef<HTMLInputElement, ComponentPropsWithoutRef<'input'>>(
  function Input({ className, ...props }, ref) {
    return <input ref={ref} className={cn(field, 'h-10 px-3.5', className)} {...props} />
  },
)

export const Textarea = forwardRef<HTMLTextAreaElement, ComponentPropsWithoutRef<'textarea'>>(
  function Textarea({ className, ...props }, ref) {
    return <textarea ref={ref} className={cn(field, 'min-h-[90px] resize-y p-3 leading-relaxed', className)} {...props} />
  },
)

interface RadioGroupProps<T extends string> {
  name: string
  ariaLabel: string
  value: T
  options: readonly { value: T; label: string }[]
  onChange: (value: T) => void
  disabled?: boolean
}

export function RadioGroup<T extends string>({ name, ariaLabel, value, options, onChange, disabled }: RadioGroupProps<T>) {
  const reduced = useReducedMotion()
  return (
    <div role="radiogroup" aria-label={ariaLabel} data-easyui="radio-group" className="flex flex-wrap gap-x-6 gap-y-2">
      {options.map(option => {
        const checked = value === option.value
        return (
          <label key={option.value} className={cn('flex items-center gap-2.5 py-1 text-sm select-none',
            disabled ? 'cursor-not-allowed opacity-50' : 'cursor-pointer')}>
            <input className="peer sr-only" type="radio" name={name} value={option.value}
              checked={checked} disabled={disabled} onChange={() => onChange(option.value)} />
            <span aria-hidden className={cn(
              'flex size-4 shrink-0 items-center justify-center rounded-full border bg-surface-raised transition-colors',
              'peer-focus-visible:outline-2 peer-focus-visible:outline-offset-2 peer-focus-visible:outline-focus',
              checked ? 'border-fg' : 'border-control-line',
            )}>
              {checked && <motion.span className="size-2 rounded-full bg-fg"
                initial={reduced ? false : { scale: 0 }} animate={{ scale: 1 }} transition={motionTransitions.springSnappy} />}
            </span>
            <span className={checked ? 'font-medium text-fg' : 'text-fg-muted'}>{option.label}</span>
          </label>
        )
      })}
    </div>
  )
}
