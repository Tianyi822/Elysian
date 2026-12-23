import { useCallback, useEffect, useState } from 'react'
import { useGateway } from '../../adapters/GatewayProvider'
import { ConfirmCloseDialog, TerminalConnectionStatus } from '../../components/terminal/TerminalShell'
import {
  clampTerminalFontSize,
  TERMINAL_FONT_SIZE_DEFAULT,
} from '../../terminal/terminalFontSize'
import { RawTerminalViewport } from '../../components/terminal/RawTerminalViewport'
import { CommandTerminal } from '../../components/terminal/CommandTerminal'
import { EmptyState, LoadingState } from '../../components/states/StateViews'
import {
  foreignSessionCount,
  hostTerminalEmptyDescription,
  sessionTabLabel,
  useTerminalsStore,
} from '../../stores/terminalsStore'
import { TerminalTabBar } from './TerminalTabBar'
import { Button } from '../../components/Button'

/**
 * 本机多标签终端。会话归面板持有：进页先列出面板上全部仍在进行的会话并逐条接管，
 * 屏幕由服务端重放补全；登出、刷新不再丢失会话，关闭标签即结束会话。
 * 接管本身不抢占输入权：进页的默认选中是程序性的，点击、聚焦与「接管输入」才申请；
 * 非本次登录创建的会话一律只读接管，经确认后才能接管输入。
 * 字号是页面级视图偏好，按钮与 Ctrl/Cmd+滚轮共用一份。
 */
export function TerminalPage() {
  const gateway = useGateway()
  const sessions = useTerminalsStore((state) => state.sessions)
  const activeId = useTerminalsStore((state) => state.activeId)
  const opening = useTerminalsStore((state) => state.opening)
  const hasUserDismissed = useTerminalsStore((state) => state.hasUserDismissed)
  const seedGeneration = useTerminalsStore((state) => state.seedGeneration)
  const listError = useTerminalsStore((state) => state.listError)
  const loadSessions = useTerminalsStore((state) => state.loadSessions)
  const openSession = useTerminalsStore((state) => state.openSession)
  const selectAndClaim = useTerminalsStore((state) => state.selectAndClaim)
  const claimForeign = useTerminalsStore((state) => state.claimForeign)
  const retry = useTerminalsStore((state) => state.retry)
  const closeSession = useTerminalsStore((state) => state.closeSession)
  const endForeignSessions = useTerminalsStore((state) => state.endForeignSessions)
  const clearRedraw = useTerminalsStore((state) => state.clearRedraw)
  const [closingId, setClosingId] = useState<string | undefined>(undefined)
  const [claimConfirmId, setClaimConfirmId] = useState<string | undefined>(undefined)
  const [batchEndOpen, setBatchEndOpen] = useState(false)
  const [fontSize, setFontSize] = useState(TERMINAL_FONT_SIZE_DEFAULT)
  const zoomFont = useCallback(
    (deltaPx: number) =>
      setFontSize((prev) => clampTerminalFontSize(prev + deltaPx)),
    [],
  )

  // 进页列出并接管；窗口重新获得焦点或标签页重新可见时静默刷新（不做定时轮询）。
  useEffect(() => { void loadSessions(gateway) }, [gateway, loadSessions, seedGeneration])
  useEffect(() => {
    const onFocus = () => void loadSessions(gateway)
    const onVisible = () => { if (document.visibilityState === 'visible') void loadSessions(gateway) }
    window.addEventListener('focus', onFocus)
    document.addEventListener('visibilitychange', onVisible)
    return () => { window.removeEventListener('focus', onFocus); document.removeEventListener('visibilitychange', onVisible) }
  }, [gateway, loadSessions])

  const active = sessions.find((session) => session.id === activeId)
  const closing = sessions.find((session) => session.id === closingId)
  const claimTarget = sessions.find((session) => session.id === claimConfirmId)
  const foreignCount = foreignSessionCount(sessions)
  const isPty = gateway.terminals.mode === 'pty'

  const closeRequest = (id: string) => {
    const session = sessions.find((candidate) => candidate.id === id)
    // ended 标签点「关闭」直接移除，不再弹确认。
    if (!session || session.status === 'ended') void closeSession(gateway, id)
    else setClosingId(id)
  }

  if (sessions.length === 0) {
    if (listError) {
      return (
        <div className="flex h-full items-center justify-center p-4">
          <div role="status" className="flex flex-col items-center gap-2 panel-surface p-6 text-center">
            <p role="alert" className="text-sm font-medium">读取终端会话列表失败</p>
            <Button variant="outline" type="button" onClick={() => void loadSessions(gateway)}
              className="mt-1 rounded-lg border border-control-line bg-surface-raised px-2 py-1 text-xs text-fg">
              重试
            </Button>
          </div>
        </div>
      )
    }
    if (hasUserDismissed) {
      return (
        <div className="flex h-full items-center justify-center p-4">
          <EmptyState
            title="还没有终端会话"
            description={hostTerminalEmptyDescription()}
            action={
              <Button variant="outline"
                type="button"
                onClick={() => void openSession(gateway)}
                className="mt-1 rounded-lg border border-control-line bg-surface-raised px-2 py-1 text-xs text-fg"
              >
                新建终端
              </Button>
            }
          />
        </div>
      )
    }
    return <LoadingState label="正在连接本机终端…" />
  }

  return (
    <section aria-label="终端" className="flex h-full min-h-0 flex-col gap-3 px-3 pb-3 pt-[calc((var(--shell-header-height)_-_var(--message-button-size))/2)] md:px-4 md:pb-4">
      <TerminalTabBar
        sessions={sessions}
        activeId={activeId}
        opening={opening}
        fontSize={fontSize}
        onFontZoom={zoomFont}
        onSelect={id => selectAndClaim(gateway, id)}
        onClose={closeRequest}
        onCreate={() => void openSession(gateway)}
      />

      {foreignCount > 0 && (
        <div role="status" className="flex shrink-0 items-center gap-2 rounded-lg border border-warning/40 bg-warning/10 px-3 py-2 text-xs">
          <p className="min-w-0 flex-1 wrap-anywhere text-fg">
            {`有 ${foreignCount} 条终端会话不是本次登录创建的，仍在运行并占用名额。修改密码或在面板所在机器执行 ely resetpwd 会结束全部终端会话。`}
          </p>
          <Button variant="outline" type="button" onClick={() => setBatchEndOpen(true)}
            className="shrink-0 rounded-lg border border-danger/50 bg-danger/10 px-2 py-1 text-xs font-medium text-danger">
            结束这些会话
          </Button>
        </div>
      )}
      {listError && (
        <div role="alert" className="flex shrink-0 items-center gap-2 rounded-lg border border-danger/40 bg-danger/10 px-3 py-2 text-xs">
          <p className="min-w-0 flex-1 wrap-anywhere">{listError}</p>
          <Button variant="outline" type="button" onClick={() => void loadSessions(gateway)}
            className="shrink-0 rounded-lg border border-line bg-surface-raised px-2 py-1 text-xs text-fg">
            重试
          </Button>
        </div>
      )}

      {active?.status === 'connecting' ? (
        <div className="flex flex-1 items-center justify-center p-4">
          <LoadingState label="正在连接本机终端…" />
        </div>
      ) : null}

      {active && active.status !== 'connecting' ? (
        <div
          id={`terminal-panel-${active.id}`}
          role="tabpanel"
          aria-labelledby={`terminal-tab-${active.id}`}
          className="flex min-h-0 flex-1 flex-col overflow-hidden panel-surface"
        >
          {isPty && (active.needsRedraw || active.status === 'connected' && (!active.hasInput || active.attached > 1)) ? (
            <div className="flex shrink-0 flex-col gap-1 border-b border-line px-3 py-2 text-xs">
              {active.needsRedraw && (
                <div className="flex items-center gap-2">
                  <p className="min-w-0 flex-1 wrap-anywhere text-fg-muted">较早的输出已不在保留范围，全屏画面可能不完整</p>
                  <Button variant="outline" type="button" disabled={!active.hasInput}
                    onClick={() => void gateway.terminals.sendInput(active.id, Uint8Array.of(0x0c))}
                    className="shrink-0 rounded-lg border border-line bg-surface-raised px-2 py-1 text-xs text-fg">
                    重绘
                  </Button>
                  <Button variant="outline" type="button" onClick={() => clearRedraw(active.id)}
                    className="shrink-0 rounded-lg border border-line bg-surface-raised px-2 py-1 text-xs text-fg-muted">
                    不再提示
                  </Button>
                </div>
              )}
              {active.status === 'connected' && !active.hasInput && (
                <div className="flex items-center gap-2">
                  <p className="min-w-0 flex-1 wrap-anywhere text-fg-muted">
                    {active.own ? '这条会话正在另一个连接上接受输入，当前为只读。' : '这条会话不是本次登录创建的，屏幕内容来自上一次登录，当前为只读。'}
                  </p>
                  <Button variant="outline" type="button" disabled={active.claiming}
                    onClick={() => active.own ? selectAndClaim(gateway, active.id) : setClaimConfirmId(active.id)}
                    className="shrink-0 rounded-lg border border-line bg-surface-raised px-2 py-1 text-xs text-fg">
                    {active.claiming ? '正在接管输入…' : '接管输入'}
                  </Button>
                </div>
              )}
              {active.status === 'connected' && active.attached > 1 && (
                <p className="text-fg-muted">{`另有 ${active.attached - 1} 个连接正在查看这条会话`}</p>
              )}
            </div>
          ) : null}
          {import.meta.env.ELYSIAN_DOCKER === '1' || gateway.terminals.mode === 'pty' ? <RawTerminalViewport
            sessionKey={`host:${active.id}`} interactive={active.status === 'connected'}
            fontSize={fontSize} onFontZoom={zoomFont}
          /> : <CommandTerminal
            sessionKey={`host:${active.id}`} prompt={active.prompt ?? '$ '}
            interactive={active.status === 'connected'} fontSize={fontSize} onFontZoom={zoomFont}
            inputLabel="命令输入"
            execute={command => gateway.terminals.executeCommand!(active.id, command)}
            completions={input => gateway.terminals.completions?.(active.id, input) ?? []}
          />}
          {active.status === 'attaching' && <p role="status" className="flex shrink-0 items-baseline gap-2 px-3 pb-3 font-mono text-xs leading-5 text-fg-muted">正在恢复终端画面…</p>}
          {active.status === 'reconnecting' && <p role="status" className="flex shrink-0 items-baseline gap-2 px-3 pb-3 font-mono text-xs leading-5 text-fg-muted">连接已断开，正在重新接管…</p>}
          {active.status === 'disconnected' && !active.endError && <TerminalConnectionStatus
            message={active.errorMessage ?? '终端连接已断开'}
            onRetry={() => void retry(gateway, active.id)}
          />}
          {active.endError && <TerminalConnectionStatus
            message={active.endError}
            onRetry={() => void closeSession(gateway, active.id)}
          />}
          {active.status === 'ended' && <p role="status" className="flex shrink-0 items-baseline gap-2 px-3 pb-3 font-mono text-xs leading-5 text-fg-muted">{active.errorMessage ?? '终端会话已结束'}</p>}
        </div>
      ) : null}

      <ConfirmCloseDialog
        open={Boolean(closing)}
        title="结束这条终端会话？"
        description={`「${closing ? sessionTabLabel(closing, sessions) : ''}」里正在运行的命令会立即中断，这条会话将从所有设备上移除。`}
        cancelLabel="继续使用"
        acceptLabel="结束会话"
        onCancel={() => setClosingId(undefined)}
        onConfirm={() => {
          if (!closing) return
          const id = closing.id
          setClosingId(undefined)
          void closeSession(gateway, id)
        }}
      />

      <ConfirmCloseDialog
        open={Boolean(claimTarget)}
        title="接管输入"
        description="这条会话不是本次登录创建的。接管输入后，你输入的内容会交给其中正在运行的程序，请不要在其中输入密码。"
        cancelLabel="继续使用"
        acceptLabel="接管输入"
        onCancel={() => setClaimConfirmId(undefined)}
        onConfirm={() => {
          if (!claimTarget) return
          const id = claimTarget.id
          setClaimConfirmId(undefined)
          claimForeign(gateway, id)
        }}
      />

      <ConfirmCloseDialog
        open={batchEndOpen}
        title={`结束这 ${foreignCount} 条不是本次登录创建的会话？`}
        description="它们正在运行的命令会立即中断。"
        cancelLabel="继续使用"
        acceptLabel="全部结束"
        onCancel={() => setBatchEndOpen(false)}
        onConfirm={() => {
          setBatchEndOpen(false)
          void endForeignSessions(gateway)
        }}
      />
    </section>
  )
}
