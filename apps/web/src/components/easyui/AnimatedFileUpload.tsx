/**
 * EasyUI source component, adapted for Elysian.
 * Copyright (c) 2026 Suraj Maurya — MIT, see ./LICENSE.
 * Upstream: src/components/ui/AnimatedFileUpload.tsx
 * Revision: f7193ce6f96d38fb39734c0ed8be43567a7eee4a
 * Adaptations are recorded in ./upstream.json.
 */
import { useRef, useState } from 'react'
import { motion, useReducedMotion } from 'framer-motion'
import { formatBytes } from '../../utils/formatBytes'
import { Button } from '../Button'
import { IconButton } from '../IconButton'
import { FileArchive, Upload, X } from '../icons'
import { motionTransitions } from './motion-tokens'
import { cn } from './utils'

interface AnimatedFileUploadProps {
  id: string
  label: string
  accept: string
  dropTitle: string
  dropSubtitle: string
  file?: File
  error?: string
  disabled?: boolean
  onFilesSelected: (files: File[]) => void
}

/** 受控单文件选择区。调用方校验文件，用户确认后才上传。 */
export function AnimatedFileUpload({
  id, label, accept, dropTitle, dropSubtitle, file, error, disabled = false, onFilesSelected,
}: AnimatedFileUploadProps) {
  const inputRef = useRef<HTMLInputElement>(null)
  const triggerRef = useRef<HTMLButtonElement>(null)
  const [isDragOver, setIsDragOver] = useState(false)
  const reduced = useReducedMotion()
  const hovering = isDragOver && !disabled
  const transition = reduced ? { duration: 0 } : motionTransitions.springSnappy

  return (
    <div className="w-full min-w-0" data-easyui="animated-file-upload">
      <input
        ref={inputRef} id={id} type="file" className="hidden" aria-label={label}
        accept={accept} disabled={disabled}
        onChange={event => {
          const files = Array.from(event.currentTarget.files ?? [])
          event.currentTarget.value = ''
          if (files.length && !disabled) onFilesSelected(files)
        }}
      />
      <Button
        unstyled type="button" pressFeedback={false} ref={triggerRef} disabled={disabled}
        aria-describedby={error ? `${id}-error` : undefined}
        onClick={() => inputRef.current?.click()}
        onDragOver={event => {
          event.preventDefault()
          event.stopPropagation()
          if (!disabled && event.dataTransfer.types.includes('Files')) setIsDragOver(true)
        }}
        onDragLeave={() => setIsDragOver(false)}
        onDrop={event => {
          event.preventDefault()
          event.stopPropagation()
          setIsDragOver(false)
          if (!disabled && event.dataTransfer.files.length) onFilesSelected(Array.from(event.dataTransfer.files))
        }}
        animate={{ scale: hovering && !reduced ? 1.01 : 1 }}
        transition={transition}
        className={cn(
          'group relative flex min-h-[120px] w-full cursor-pointer flex-col items-center justify-center rounded-xl border border-dashed p-5 text-center transition-colors sm:p-6',
          'focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus disabled:cursor-not-allowed disabled:opacity-50 [&>*]:pointer-events-none',
          hovering ? 'border-fg bg-surface-raised' : 'border-control-line bg-surface-raised/40 enabled:hover:border-fg-muted enabled:hover:bg-surface-raised',
          error && !hovering && 'border-danger enabled:hover:border-danger',
        )}
      >
        <motion.span
          animate={{ y: hovering && !reduced ? -3 : 0, scale: hovering && !reduced ? 1.08 : 1 }}
          transition={transition}
          className="mb-3 flex size-10 items-center justify-center rounded-lg border border-line bg-surface-raised text-fg-muted group-hover:text-fg"
        >
          <Upload aria-hidden size={20} />
        </motion.span>
        <span className="text-sm font-medium text-fg">{hovering ? '松开放入文件' : dropTitle}</span>
        <span className="mt-1 text-xs text-fg-muted">{dropSubtitle}</span>
      </Button>
      {error && <p id={`${id}-error`} role="alert" className="mt-2 text-xs text-danger">{error}</p>}
      <div aria-live="polite" aria-atomic="true">
        {file && (
          <motion.div
            initial={reduced ? false : { opacity: 0, y: 8 }}
            animate={{ opacity: 1, y: 0 }}
            transition={motionTransitions.springGentle}
            className="mt-3 flex min-w-0 items-center gap-3 rounded-xl border border-line bg-surface p-3"
          >
            <span className="flex size-8 shrink-0 items-center justify-center rounded-lg border border-line bg-surface-raised text-fg-muted">
              <FileArchive aria-hidden size={16} />
            </span>
            <span className="min-w-0 flex-1 truncate text-sm font-medium text-fg" title={file.name}>{file.name}</span>
            <span className="shrink-0 text-xs text-fg-muted tabular-nums">{formatBytes(file.size)}</span>
            <IconButton variant="ghost" label="移除文件" disabled={disabled} onPress={() => {
              onFilesSelected([])
              triggerRef.current?.focus()
            }}>
              <X aria-hidden size={16} />
            </IconButton>
          </motion.div>
        )}
      </div>
    </div>
  )
}
