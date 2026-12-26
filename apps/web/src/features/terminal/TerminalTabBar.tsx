import { useId, useLayoutEffect, useRef, useState } from 'react'
import { motion, useReducedMotion } from 'framer-motion'
import { observeElementSize } from '../../utils/observeElementSize'
import { isDockerRuntime } from '../../utils/isDockerRuntime'
import { useIntrinsicWidth } from '../../app/layout/headerAccessoryWidth'
import { IconButton } from '../../components/IconButton'
import { CTL_PRIMARY } from '../../components/formControl'
import { GooeySelect } from '../../components/GooeySelect'
import { AArrowDown, AArrowUp, Plus, Terminal, X } from '../../components/icons'
import { motionTransitions } from '../../components/easyui/motion-tokens'
import {
  TERMINAL_FONT_SIZE_MAX,
  TERMINAL_FONT_SIZE_MIN,
  TERMINAL_FONT_SIZE_STEP,
} from '../../terminal/terminalFontSize'
import { hostTerminalBanner, sessionTabLabel, type HostTerminalSession } from '../../stores/terminalsStore'
import { Button } from '../../components/Button'

/** 标签状态文字（9.4）：已连接不显示；服务端会话尚未就绪时显示「启动中」。 */
const STATUS_TEXT: Record<HostTerminalSession['status'], string | undefined> = {
  connecting: '连接中',
  attaching: '接管中',
  connected: undefined,
  reconnecting: '重连中',
  disconnected: '已断开',
  ended: '已结束',
}
const STATUS_DANGER: ReadonlySet<HostTerminalSession['status']> = new Set(['disconnected', 'ended'])

const TAB_CLOSE_SIZE = 'size-6 shrink-0 rounded-full'
const FONT_BUTTON_SIZE = 'size-7 px-0 sm:size-[var(--message-button-size)]'

/**
 * 终端页的标签栏：不再套外层胶囊壳，控件直接浮在画布上；所有成员高度统一跟随
 * 通知按钮尺寸（--message-button-size）。
 * 窄屏左侧空出 48px 给浮动「打开主导航」触发器——让位由工具条整体外移完成。
 *
 * 形态按标签栏留给平铺项的宽度决定：摆得下就摊开，摆不下就只显当前项、其余收进浮层菜单。
 * 不用视口断点——同一视口下会话数量、演示标识显隐都会改变可用宽度。摊开所需宽度由隐藏探针量出，
 * 探针与可见形态共用同一段渲染。
 *
 * 两种形态都常驻 DOM、只切显示，测量与查询因此都不受当前形态影响。
 * 收起后的菜单复用 EasyUI GooeySelect，不用原生 select。
 */
export function TerminalTabBar({
  sessions,
  activeId,
  opening,
  fontSize,
  onFontZoom,
  onSelect,
  onClose,
  onCreate,
}: {
  sessions: readonly HostTerminalSession[]
  activeId?: string
  opening: boolean
  /** 终端字号（px）：触到边界即禁用对应方向的按钮，缩放幅度由本栏决定。 */
  fontSize: number
  onFontZoom: (deltaPx: number) => void
  onSelect: (id: string) => void
  onClose: (id: string) => void
  onCreate: () => void
}) {
  const rowRef = useRef<HTMLDivElement>(null)
  const trailingRef = useRef<HTMLDivElement>(null)
  const probeRef = useRef<HTMLDivElement>(null)
  const indicatorId = useId()
  const [availableWidth, setAvailableWidth] = useState(Number.POSITIVE_INFINITY)
  const flatWidth = useIntrinsicWidth(probeRef)

  useLayoutEffect(() => {
    const row = rowRef.current
    const trailing = trailingRef.current
    if (!row || !trailing) return

    const measure = () => {
      const style = getComputedStyle(row)
      const content =
        row.clientWidth -
        (Number.parseFloat(style.paddingLeft) || 0) -
        (Number.parseFloat(style.paddingRight) || 0)
      const gap = Number.parseFloat(style.columnGap) || 0
      setAvailableWidth(content - trailing.getBoundingClientRect().width - gap)
    }

    measure()
    return observeElementSize([row, trailing], measure)
  }, [])

  // 摊开宽度一时量不出来（首帧、测试环境）按 0 算，先摊开，量到后再收。
  const expanded = flatWidth <= availableWidth
  const active = sessions.find((session) => session.id === activeId)

  return (
    <div
      ref={rowRef}
      className="shell-terminal-header relative ml-12 flex shrink-0 items-center gap-2 md:ml-0 [--ctl-height:var(--message-button-size)]"
    >
      {/* 固有宽度探针：脱离布局，量出全部标签摊开需要多宽。 */}
      <div
        aria-hidden
        className="pointer-events-none invisible absolute top-0 left-0 overflow-hidden"
      >
        <div ref={probeRef} className="flex w-max items-center gap-1">
          <TabItems sessions={sessions} activeId={activeId} />
        </div>
      </div>

      <div className={expanded ? 'flex min-w-0 flex-1 items-center' : 'hidden'}>
        <div
          role="tablist"
          aria-label="终端会话"
          className="flex min-w-0 flex-1 items-center gap-1"
        >
          <TabItems
            sessions={sessions}
            activeId={activeId}
            onSelect={onSelect}
            onClose={onClose}
            indicatorId={indicatorId}
          />
        </div>
      </div>

      <div
        className={`${
          expanded ? 'hidden' : 'flex'
        } min-w-0 flex-1 items-center gap-1`}
      >
        <GooeySelect
          ariaLabel="终端会话"
          items={sessions.map((session) => ({ value: session.id, label: sessionTabLabel(session, sessions) }))}
          value={active ? activeId : undefined}
          onSelect={onSelect}
          fallbackLabel="终端会话"
          disabled={!sessions.length}
          active={!expanded}
          className="min-w-0 max-w-full"
          triggerClassName="max-sm:gap-1.5 max-sm:px-2"
        />
        {active ? (
          <span hidden={expanded} className="shrink-0">
            <IconButton
              label={`关闭 ${sessionTabLabel(active, sessions)}`}
              variant="ghost"
              tone="danger-hover"
              className={TAB_CLOSE_SIZE}
              tooltipSide="bottom"
              onPress={() => onClose(active.id)}
            >
              <X aria-hidden size={14} />
            </IconButton>
          </span>
        ) : null}
      </div>

      <div ref={trailingRef} className="flex shrink-0 items-center gap-2">
        {isDockerRuntime() ? null : (
          <span className="hidden rounded bg-warning/15 px-1.5 py-0.5 text-xs font-medium text-warning sm:inline">
            {hostTerminalBanner()}
          </span>
        )}
        <div role="group" aria-label="终端字号" className="flex shrink-0 items-center gap-1">
          <IconButton asChild label="缩小终端字体" tooltipSide="bottom">
            <Button type="button" variant="outline" size="sm" className={FONT_BUTTON_SIZE}
              aria-label="缩小终端字体" disabled={fontSize <= TERMINAL_FONT_SIZE_MIN}
              onClick={() => onFontZoom(-TERMINAL_FONT_SIZE_STEP)}>
              <AArrowDown aria-hidden size={16} />
            </Button>
          </IconButton>
          <IconButton asChild label="放大终端字体" tooltipSide="bottom">
            <Button type="button" variant="outline" size="sm" className={FONT_BUTTON_SIZE}
              aria-label="放大终端字体" disabled={fontSize >= TERMINAL_FONT_SIZE_MAX}
              onClick={() => onFontZoom(TERMINAL_FONT_SIZE_STEP)}>
              <AArrowUp aria-hidden size={16} />
            </Button>
          </IconButton>
        </div>
        <IconButton asChild label="新建终端" tooltipSide="bottom">
          <Button variant="primary" type="button" onClick={onCreate} disabled={opening}
            className={`${CTL_PRIMARY} max-[359px]:w-[var(--message-button-size)] max-[359px]:px-0`}>
            <Plus aria-hidden size={16} className="hidden max-[359px]:block" />
            <span className="max-[359px]:sr-only">新建终端</span>
          </Button>
        </IconButton>
      </div>
    </div>
  )
}

function TabItems({
  sessions,
  activeId,
  onSelect,
  onClose,
  indicatorId,
}: {
  sessions: readonly HostTerminalSession[]
  activeId?: string
  onSelect?: (id: string) => void
  onClose?: (id: string) => void
  indicatorId?: string
}) {
  const reducedMotion = useReducedMotion()
  return sessions.map((session) => {
    const label = sessionTabLabel(session, sessions)
    const selected = session.id === activeId
    const status = session.status === 'connected' && session.starting ? '启动中' : STATUS_TEXT[session.status]
    const danger = STATUS_DANGER.has(session.status)
    return (
      <div
        key={session.id}
        className={`relative isolate flex h-[var(--message-button-size)] shrink-0 items-center rounded-full pr-1.5 motion-safe:transition-colors ${selected ? '' : 'hover:bg-nav-hover'}`}
      >
        {/* EasyUI Animated Tabs 的共享选中底板只用于页签，外形与收起后的 GooeySelect 胶囊一致。 */}
        {selected && indicatorId && (
          <motion.span
            aria-hidden="true"
            layoutId={reducedMotion ? undefined : indicatorId}
            transition={motionTransitions.springMorph}
            className="pointer-events-none absolute inset-0 -z-10 rounded-full bg-[var(--t-gooey-bg)]"
          />
        )}
        <Button unstyled
          pressFeedback={false}
          type="button"
          role={indicatorId ? 'tab' : undefined}
          aria-selected={indicatorId ? selected : undefined}
          id={indicatorId ? `terminal-tab-${session.id}` : undefined}
          aria-controls={indicatorId && selected ? `terminal-panel-${session.id}` : undefined}
          title={indicatorId ? label : undefined}
          onClick={() => onSelect?.(session.id)}
          className={`focus-ring flex h-full max-w-[19rem] items-center gap-2 rounded-full pl-3 pr-1.5 text-sm font-medium ${
            selected ? 'text-[var(--t-gooey-fg)]' : 'text-fg-muted hover:text-fg'
          }`}
        >
          <Terminal aria-hidden size={15} className="shrink-0" />
          <span className="truncate">{label}</span>
          {status ? (
            <span
              className={[
                'shrink-0 text-xs font-medium',
                danger ? 'text-danger' : 'text-fg-muted',
              ].join(' ')}
            >
              {` ${status}`}
            </span>
          ) : null}
        </Button>
        <IconButton
          label={`关闭 ${label}`}
          variant="ghost"
          tone="danger-hover"
          className={TAB_CLOSE_SIZE}
          tooltip={Boolean(indicatorId)}
          tooltipSide="bottom"
          onPress={() => onClose?.(session.id)}
        >
          <X aria-hidden size={14} />
        </IconButton>
      </div>
    )
  })
}
