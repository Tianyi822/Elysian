import type { ComponentProps } from 'react'
import * as Dialog from '@radix-ui/react-dialog'
import { Button } from './Button'
import { IconButton } from './IconButton'
import { X } from './icons'

const layers = {
  standard: ['z-[60]', 'z-[61]'],
  lower: ['z-50', 'z-[55]'],
  nested: ['z-[62]', 'z-[63]'],
} as const

export interface DialogSurfaceProps extends ComponentProps<typeof Dialog.Content> {
  layer?: keyof typeof layers
  preventOutsideDismiss?: boolean
}

/** 点击和 Escape 共用 Dialog.Root 的关闭逻辑。 */
export function DialogCloseButton({
  label = '关闭弹窗', disabled = false, tooltip = true,
}: { label?: string; disabled?: boolean; tooltip?: boolean }) {
  return (
    <IconButton asChild label={label} tooltip={tooltip}>
      <Dialog.Close asChild>
        <Button size="icon" variant="outline" aria-label={label} disabled={disabled}
          className="size-8 shrink-0 rounded-full focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus">
          <X aria-hidden size={16} />
        </Button>
      </Dialog.Close>
    </IconButton>
  )
}

/** 仅提供 Portal 与表面层。Radix 根节点与打开状态由调用方持有。 */
export function DialogSurface({
  layer = 'standard', preventOutsideDismiss = false,
  className = 'w-[min(24rem,calc(100vw-2rem))] p-4 shadow-xl', ...content
}: DialogSurfaceProps) {
  const [overlayLayer, contentLayer] = layers[layer]
  return (
    <Dialog.Portal>
      <Dialog.Overlay className={`fixed inset-0 ${overlayLayer} bg-overlay`} />
      <Dialog.Content
        className={`fixed left-1/2 top-1/2 ${contentLayer} -translate-x-1/2 -translate-y-1/2 panel-surface ${className}`}
        onPointerDownOutside={preventOutsideDismiss ? (event) => event.preventDefault() : undefined}
        onInteractOutside={preventOutsideDismiss ? (event) => event.preventDefault() : undefined}
        {...content}
      />
    </Dialog.Portal>
  )
}
