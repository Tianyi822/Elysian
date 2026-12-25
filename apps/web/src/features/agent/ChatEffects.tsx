import { useEffect, useRef, useState, useSyncExternalStore, type ReactElement } from 'react'
import { deferredModule } from '../../components/deferredModule'
import { useReducedMotion } from 'framer-motion'
import { IconButton } from '../../components/IconButton'
import { ArrowUp, Paperclip } from '../../components/icons'

const beamModule = deferredModule(() => import('border-beam'))
const liquidModule = deferredModule(() => import('liquid-gooey'))
const metalModule = deferredModule(async () => {
  // 驱动禁用时浏览器仍可能公开构造器。仅在首次启用时探测并释放临时上下文。
  const context = document.createElement('canvas').getContext('webgl2')
  if (!context) throw new Error('WebGL2 不可用')
  context.getExtension('WEBGL_lose_context')?.loseContext()
  return import('metal-fx')
})
const EDITOR_RADIUS = 20

function observeTheme(update: () => void) {
  const observer = new MutationObserver(update)
  observer.observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme'] })
  return () => observer.disconnect()
}

function readTheme(): 'light' | 'dark' {
  return document.documentElement.dataset.theme === 'light' ? 'light' : 'dark'
}

function observeVisibility(update: () => void) {
  document.addEventListener('visibilitychange', update)
  return () => document.removeEventListener('visibilitychange', update)
}

function pageVisible() {
  return !document.hidden
}

export function ChatEditorFrame({ inline = false, children }: { inline?: boolean; children: ReactElement }) {
  const theme = useSyncExternalStore(observeTheme, readTheme)
  const visible = useSyncExternalStore(observeVisibility, pageVisible)
  const reducedMotion = useReducedMotion()
  const [focused, setFocused] = useState(false)
  const [dragging, setDragging] = useState(false)
  const dragDepth = useRef(0)
  const highlighted = focused || dragging
  const active = highlighted && visible && !reducedMotion && typeof window.matchMedia === 'function'
  const BorderBeam = beamModule.useModule(active)?.BorderBeam

  return <div className={`chat-editor-frame${inline ? ' chat-editor-frame-inline' : ''}`}
    style={{ borderRadius: EDITOR_RADIUS }}
    data-chat-highlighted={highlighted || undefined} data-chat-static={reducedMotion || !BorderBeam || undefined}
    onFocusCapture={event => { if (event.target instanceof HTMLTextAreaElement) setFocused(true) }}
    onBlurCapture={event => { if (event.target instanceof HTMLTextAreaElement) setFocused(false) }}
    onDragEnterCapture={event => {
      if (!event.dataTransfer || !Array.from(event.dataTransfer.types).includes('Files')) return
      dragDepth.current += 1
      setDragging(true)
    }}
    onDragLeaveCapture={() => {
      dragDepth.current = Math.max(0, dragDepth.current - 1)
      if (!dragDepth.current) setDragging(false)
    }}
    onDropCapture={() => { dragDepth.current = 0; setDragging(false) }}>
    {children}
    {active && BorderBeam && <BorderBeam inert aria-hidden="true" theme={theme} active size="md"
      strength={0.7} borderRadius={EDITOR_RADIUS} colorVariant="colorful"
      style={{ position: 'absolute', inset: 0, pointerEvents: 'none' }}>
      <div style={{ width: '100%', height: '100%' }} />
    </BorderBeam>}
  </div>
}

export function ChatSendButton({ label, disabled, onPress }: { label: string; disabled: boolean; onPress(): void }) {
  const theme = useSyncExternalStore(observeTheme, readTheme)
  const visible = useSyncExternalStore(observeVisibility, pageVisible)
  const reducedMotion = useReducedMotion()
  const supported = !disabled && !reducedMotion && typeof WebGL2RenderingContext !== 'undefined'
  const MetalFx = metalModule.useModule(supported && visible)?.MetalFx
  const [hovered, setHovered] = useState(false)
  const [focused, setFocused] = useState(false)
  const [idle, setIdle] = useState(false)
  const engaged = hovered || focused
  useEffect(() => {
    if (!supported) { setHovered(false); setFocused(false); setIdle(false); return }
    if (!MetalFx || !visible || engaged || idle) return
    const timer = setTimeout(() => setIdle(true), 2000)
    return () => clearTimeout(timer)
  }, [supported, MetalFx, visible, engaged, idle])
  return <div className="chat-send-slot"
    onPointerEnter={event => { if (event.pointerType !== 'touch') setHovered(true) }}
    onPointerLeave={() => { setHovered(false); setIdle(false) }} onPointerCancel={() => { setHovered(false); setIdle(false) }}
    onFocus={() => setFocused(true)} onBlur={() => { setFocused(false); setIdle(false) }}
    onPointerDown={() => setIdle(false)}>
    {/* MetalFx 的内容层会重新启用指针事件，整棵装饰层应跳过点击命中。 */}
    {supported && MetalFx && (
      <MetalFx className="chat-send-metal" inert aria-hidden="true" variant="circle" preset="chromatic"
        theme={theme} strength={1} glowGain={0.55} innerShadow normalizeHostStyles={false}
        style={{ background: 'transparent' }} paused={!visible || (idle && !engaged)}>
        <span className="chat-send-silhouette" />
      </MetalFx>
    )}
    <IconButton label={label} onPress={onPress} disabled={disabled} className="chat-send chat-send-action">
      <ArrowUp size={19} aria-hidden />
    </IconButton>
  </div>
}

export function ChatAttachButton({ disabled, onPress }: { disabled: boolean; onPress(): void }) {
  const [hovered, setHovered] = useState(false)
  const [focused, setFocused] = useState(false)
  const visible = useSyncExternalStore(observeVisibility, pageVisible)
  const reducedMotion = useReducedMotion()
  const engaged = !disabled && (hovered || focused)
  const active = engaged && visible && !reducedMotion
  const Liquid = liquidModule.useModule(active)?.Liquid
  const [expanded, setExpanded] = useState(false)
  useEffect(() => {
    if (!Liquid) return
    if (active) {
      const frame = requestAnimationFrame(() => setExpanded(true))
      return () => cancelAnimationFrame(frame)
    }
    const timer = setTimeout(() => setExpanded(false), 160)
    return () => clearTimeout(timer)
  }, [active, Liquid])
  const offset = active && expanded
  return <div className="chat-attach-slot" data-engaged={offset || undefined}
    onPointerEnter={() => setHovered(true)} onPointerLeave={() => setHovered(false)}
    onFocus={() => setFocused(true)} onBlur={() => setFocused(false)}>
    {(engaged || expanded) && visible && !reducedMotion && Liquid && <Liquid className="chat-attach-liquid" style={{ position: 'absolute', inset: 0 }}
      aria-hidden="true" fill="var(--t-surface-raised)" blur={4}>
      <Liquid.Item radius={12}><span className="chat-attach-disc" /></Liquid.Item>
      <Liquid.Item x={offset ? 10 : 0} y={offset ? -8 : 0} transition={{ duration: 160, ease: 'ease-out' }} radius={5}>
        <span className="chat-attach-drop" />
      </Liquid.Item>
    </Liquid>}
    <IconButton label="添加文件" tooltipSide="top" variant="ghost" onPress={onPress} disabled={disabled} className="chat-add-file">
      <Paperclip size={18} aria-hidden />
    </IconButton>
  </div>
}
