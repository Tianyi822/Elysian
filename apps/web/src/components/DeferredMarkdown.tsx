import { memo, useLayoutEffect, useRef } from 'react'
import { Button } from './Button'
import { deferredModule } from './deferredModule'

const renderer = deferredModule(() => import('./ChatMarkdown'))
export const preloadMarkdown = renderer.preload

export const DeferredMarkdown = memo(function DeferredMarkdown({ text, onReady }: { text: string; onReady?: () => void }) {
  const module = renderer.useModule()
  const waiting = useRef(!module)
  useLayoutEffect(() => {
    if (module && waiting.current) {
      waiting.current = false
      onReady?.()
    }
  }, [module, onReady])
  return module ? <module.ChatMarkdown text={text} /> : <div className="chat-markdown whitespace-pre-wrap break-words">
    {text}
    {module === null && <Button variant="ghost" onClick={() => void preloadMarkdown()}>重试加载排版</Button>}
  </div>
})
