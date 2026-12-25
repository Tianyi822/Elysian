import { useEffect, useState, type ComponentType } from 'react'
import * as Dialog from '@radix-ui/react-dialog'
import { Button } from './Button'
import { deferredModule } from './deferredModule'
import { LoadingState } from './states/StateViews'

/** 仅挂载局部加载界面。关闭后即使下载完成也不会打开旧表单。 */
export function deferredView<P extends object>(load: () => Promise<ComponentType<P>>) {
  const resource = deferredModule(load)
  return function DeferredView({ closeLoading, ...props }: P & { closeLoading?: () => void }) {
    const View = resource.useModule()
    // 先卸载占位窗口并归还焦点，再让业务弹窗记录原触发元素。
    const [handover, setHandover] = useState(() => !!closeLoading && !View)
    const [trigger] = useState(() => closeLoading && document.activeElement)
    useEffect(() => {
      if (!View || !handover) return
      if (trigger instanceof HTMLElement && trigger.isConnected) trigger.focus({ preventScroll: true })
      setHandover(false)
    }, [View, handover, trigger])
    if (View && handover) return null
    if (View) return <View {...props as P} />
    const feedback = View === null
      ? <div role="alert" className="flex items-center gap-3 p-4 text-sm">
        无法加载内容<Button variant="outline" onClick={() => void resource.preload()}>重试</Button>
      </div>
      : <LoadingState />
    if (!closeLoading) return feedback
    return <Dialog.Root open onOpenChange={open => { if (!open) closeLoading() }}>
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-40 bg-overlay" />
        <Dialog.Content aria-describedby={undefined} className="fixed left-1/2 top-1/2 z-50 w-80 max-w-[90vw] -translate-x-1/2 -translate-y-1/2 rounded-xl bg-surface p-4"
          onCloseAutoFocus={event => {
            event.preventDefault()
            if (document.activeElement === document.body && trigger instanceof HTMLElement && trigger.isConnected) trigger.focus()
          }}>
          <Dialog.Title className="sr-only">加载窗口</Dialog.Title>
          {feedback}
          <Dialog.Close asChild><Button variant="outline" className="mt-2">关闭</Button></Dialog.Close>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  }
}
