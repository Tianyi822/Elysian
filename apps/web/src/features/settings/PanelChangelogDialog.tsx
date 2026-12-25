import * as Dialog from '@radix-ui/react-dialog'
import { useEffect, useState, type ReactElement } from 'react'
import { PANEL_UPDATE_SOURCE_LABELS, type PanelRelease, type PanelUpdateSource } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { Button } from '../../components/Button'
import { LoadingOrb } from '../../components/LoadingOrb'
import { ScrollArea } from '../../components/ScrollArea'
import { Alert, AlertDescription, AlertTitle } from '../../components/easyui/Alert'
import { Badge } from '../../components/easyui/Badge'
import { InteractiveTimeline } from '../../components/easyui/InteractiveTimeline'
import { SettleModal } from '../../components/easyui/SettleModal'
import { formatDateTimeWithYear } from '../../components/format'
import { History, Inbox, RefreshCw, Tag, TriangleAlert } from '../../components/icons'
import { useFeedbackMessage } from '../../components/useFeedbackMessage'
import { messageOf } from '../../utils/errorMessage'
import { deferredView } from '../../components/deferredView'

const PanelReleaseNotes = deferredView(() => import('./PanelReleaseNotes').then(m => m.PanelReleaseNotes))

type ReleaseState =
  | { status: 'loading' }
  | { status: 'error'; message: string }
  | { status: 'empty' }
  | { status: 'ready'; releases: readonly PanelRelease[] }

const emptyMessage = '上游仓库暂无正式发版或未返回版本记录。'

/** 只在打开窗口和主动重试时读取，关闭后丢弃本轮结果。 */
export function PanelChangelogDialog({
  source = 'github',
  currentReleaseTag,
  children,
}: {
  source?: PanelUpdateSource
  currentReleaseTag: string
  children: ReactElement
}) {
  const gateway = useGateway()
  const [open, setOpen] = useState(false)
  const [state, setState] = useState<ReleaseState>({ status: 'loading' })
  const [attempt, setAttempt] = useState(0)

  useEffect(() => {
    if (!open) return
    setState({ status: 'loading' })
    let cancelled = false
    void gateway.panel.releases(source).then(
      releases => {
        if (!cancelled) setState(releases.length ? { status: 'ready', releases } : { status: 'empty' })
      },
      (cause: unknown) => {
        if (!cancelled) setState({ status: 'error', message: messageOf(cause, '读取更新日志失败') })
      },
    )
    return () => { cancelled = true }
  }, [open, gateway, attempt, source])

  function retry() {
    setState({ status: 'loading' })
    setAttempt(value => value + 1)
  }

  return (
    <Dialog.Root open={open} onOpenChange={next => {
      setOpen(next)
      if (!next) setState({ status: 'loading' })
    }}>
      <Dialog.Trigger asChild>{children}</Dialog.Trigger>
      <SettleModal
        title="更新日志" closeLabel="关闭更新日志" icon={<History size={21} />}
        description={<>
          {PANEL_UPDATE_SOURCE_LABELS[source]} 正式发版记录
          {state.status === 'ready' && (
            <span className="whitespace-nowrap max-[360px]:hidden"> · {state.releases.length} 个版本</span>
          )}
        </>}
      >
        <ScrollArea label="更新日志内容">
          <div className="min-w-0 px-3.5 py-4 sm:px-6 sm:py-5">
            {state.status === 'ready' ? (
              <InteractiveTimeline items={state.releases.map(release => timelineEntry(release, currentReleaseTag))} />
            ) : (
              <ReleaseFeedback state={state} onRetry={retry} />
            )}
          </div>
        </ScrollArea>
      </SettleModal>
    </Dialog.Root>
  )
}

function timelineEntry(release: PanelRelease, currentReleaseTag: string) {
  const current = currentReleaseTag !== '' && release.tag === currentReleaseTag
  const time = formatDateTimeWithYear(release.time)
  return {
    id: release.tag,
    title: release.tag,
    icon: <Tag size={16} />,
    current,
    badge: current && <Badge tone="success" dot animateChanges={false}>当前版本</Badge>,
    timestamp: time && <time dateTime={release.time}>{time} 北京时间</time>,
    content: <PanelReleaseNotes release={release} />,
  }
}

function ReleaseFeedback({ state, onRetry }: { state: Exclude<ReleaseState, { status: 'ready' }>; onRetry(): void }) {
  const error = state.status === 'error'
  const message = error ? `更新日志读取失败：${state.message}` : state.status === 'empty' ? emptyMessage : null
  useFeedbackMessage(message, error ? 'danger' : 'info')

  if (state.status === 'loading') {
    return (
      <div role="status" className="flex min-h-40 flex-col items-center justify-center gap-3 text-sm text-fg-muted">
        <LoadingOrb size={36} />
        正在读取更新日志…
      </div>
    )
  }

  const title = error ? '更新日志读取失败' : '没有可展示的版本'
  return (
    <section aria-label={title}>
      <Alert tone={error ? 'danger' : 'neutral'} icon={false} className="border-0 bg-transparent px-2 py-6 text-center">
        <span aria-hidden className={`mx-auto mb-4 grid size-12 place-items-center rounded-full ${error ? 'bg-danger/10 text-danger' : 'bg-surface-raised text-fg-muted'}`}>
          {error ? <TriangleAlert size={23} /> : <Inbox size={23} />}
        </span>
        <AlertTitle className="text-base font-semibold">{title}</AlertTitle>
        <AlertDescription className="mx-auto mt-1.5 max-w-md wrap-anywhere leading-6">
          {error ? state.message : emptyMessage}
        </AlertDescription>
        {error && <Button type="button" onClick={onRetry} className="mt-5" leftIcon={<RefreshCw size={14} aria-hidden />}>重试</Button>}
      </Alert>
    </section>
  )
}
