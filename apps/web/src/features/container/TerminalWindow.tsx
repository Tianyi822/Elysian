import { useCallback, useState } from 'react'
import { useGateway } from '../../adapters/GatewayProvider'
import { ConfirmCloseDialog, TerminalConnectionStatus, TerminalShell } from '../../components/terminal/TerminalShell'
import { CommandTerminal } from '../../components/terminal/CommandTerminal'
import { RawTerminalViewport } from '../../components/terminal/RawTerminalViewport'
import { clampTerminalFontSize, TERMINAL_FONT_SIZE_DEFAULT } from '../../terminal/terminalFontSize'
import { useContainersStore } from '../../stores/containersStore'
import { Button } from '../../components/Button'

/**
 * 容器终端窗口。会话归面板持有：容器页的「终端」按钮先刷新会话列表，
 * 该容器恰有一条会话就接管（本次登录创建的会话在 attached 之后立即申请输入权，
 * 非本次登录创建的只读接管），否则新建；标题栏可「另开一条」。
 * 「关闭」只离开（会话保留，不弹确认），「结束会话」走与终端页相同的确认。
 */
export function TerminalWindow() {
  const gateway = useGateway()
  const terminal = useContainersStore(state => state.terminal)
  const container = useContainersStore(state => state.containers.find(candidate => candidate.id === state.terminal?.containerId))
  const closeTerminal = useContainersStore(state => state.closeTerminal)
  const openAnotherTerminal = useContainersStore(state => state.openAnotherTerminal)
  const endTerminal = useContainersStore(state => state.endTerminal)
  const retryTerminal = useContainersStore(state => state.retryTerminal)
  const requestClaim = useContainersStore(state => state.requestClaim)
  const claimForeign = useContainersStore(state => state.claimForeign)
  const [fontSize, setFontSize] = useState(TERMINAL_FONT_SIZE_DEFAULT)
  const [endConfirmOpen, setEndConfirmOpen] = useState(false)
  const [claimConfirmOpen, setClaimConfirmOpen] = useState(false)
  const zoom = useCallback((delta: number) => setFontSize(size => clampTerminalFontSize(size + delta)), [])
  if (!terminal || !container) return null
  const real = gateway.containers.terminalMode === 'pty'
  const foreign = !terminal.own
  return <>
    <TerminalShell
      title={`${container.name} 终端`}
      banner={real ? '容器终端' : '演示终端 · 待接入真实执行'}
      subject={container.name}
      onClose={() => void closeTerminal(gateway)}
      interactive={terminal.status === 'connected'}
      confirmClose={false}
      headerActions={<>
        <Button variant="outline" type="button" onClick={() => void openAnotherTerminal(gateway, container.id)}
          className="rounded-lg border border-line px-2 py-1 text-xs text-fg-muted transition-colors hover:text-fg">
          另开一条
        </Button>
        <Button variant="outline" type="button" onClick={() => setEndConfirmOpen(true)}
          className="rounded-lg border border-danger/50 bg-danger/10 px-2 py-1 text-xs font-medium text-danger transition-colors hover:bg-danger/20">
          结束会话
        </Button>
      </>}
      labels={{ close: '关闭终端', confirmTitle: '确认关闭终端？', confirmDescription: '会话历史将不再保留。', confirmCancel: '继续使用', confirmAccept: '确认关闭' }}
    >
      {terminal.status === 'connected' && !terminal.hasInput && (
        <div className="flex shrink-0 flex-col gap-1 border-b border-line px-4 py-2 text-xs">
          <div className="flex items-center gap-2">
            <p className="min-w-0 flex-1 wrap-anywhere text-fg-muted">
              {foreign ? '这条会话不是本次登录创建的，屏幕内容来自上一次登录，当前为只读。' : '这条会话正在另一个连接上接受输入，当前为只读。'}
            </p>
            <Button variant="outline" type="button" disabled={terminal.claiming}
              onClick={() => foreign ? setClaimConfirmOpen(true) : requestClaim(gateway)}
              className="shrink-0 rounded-lg border border-line bg-surface-raised px-2 py-1 text-xs text-fg">
              {terminal.claiming ? '正在接管输入…' : '接管输入'}
            </Button>
          </div>
          {terminal.attached > 1 && <p className="text-fg-muted">{`另有 ${terminal.attached - 1} 个连接正在查看这条会话`}</p>}
        </div>
      )}
      {terminal.status === 'connecting' && <p role="status" className="p-4 text-sm text-fg-muted">正在连接容器终端…</p>}
      {terminal.status === 'attaching' && <p role="status" className="p-4 text-sm text-fg-muted">正在恢复终端画面…</p>}
      {terminal.status === 'reconnecting' && <p role="status" className="px-4 py-2 text-sm text-fg-muted">连接已断开，正在重新接管…</p>}
      {terminal.status !== 'connecting' && terminal.status !== 'attaching' && (import.meta.env.ELYSIAN_DOCKER === '1' || real
        ? <RawTerminalViewport sessionKey={`container:${terminal.sessionId}`} interactive={terminal.status === 'connected'} fontSize={fontSize} onFontZoom={zoom} />
        : <CommandTerminal sessionKey={`container:${terminal.sessionId}`} prompt={terminal.prompt ?? '$ '} interactive={terminal.status === 'connected'} fontSize={fontSize} onFontZoom={zoom} inputLabel="命令输入" execute={command => gateway.containers.executeTerminalCommand!(terminal.sessionId, command)} completions={input => gateway.containers.terminalCompletions?.(terminal.sessionId, input) ?? []} />)}
      {terminal.status === 'disconnected' && !terminal.endError && <TerminalConnectionStatus
        message={terminal.errorMessage ?? '连接容器终端失败'}
        onRetry={() => void retryTerminal(gateway)}
      />}
      {terminal.endError && <TerminalConnectionStatus
        message={terminal.endError}
        onRetry={() => void endTerminal(gateway)}
      />}
      {terminal.status === 'ended' && <p role="status" className="px-4 pb-3 text-xs text-fg-muted">{terminal.errorMessage ?? '终端会话已结束'}</p>}
    </TerminalShell>
    {/* 确认框与外壳同级：Radix 会把打开对话框之外的内容标成 aria-hidden，嵌套会让确认框对辅助技术不可见。 */}
    <ConfirmCloseDialog
      open={endConfirmOpen}
      title="结束这条终端会话？"
      description={`「${container.name}」里正在运行的命令会立即中断，这条会话将从所有设备上移除。`}
      cancelLabel="继续使用"
      acceptLabel="结束会话"
      onCancel={() => setEndConfirmOpen(false)}
      onConfirm={() => { setEndConfirmOpen(false); void endTerminal(gateway) }}
    />
    <ConfirmCloseDialog
      open={claimConfirmOpen}
      title="接管输入"
      description="这条会话不是本次登录创建的。接管输入后，你输入的内容会交给其中正在运行的程序，请不要在其中输入密码。"
      cancelLabel="继续使用"
      acceptLabel="接管输入"
      onCancel={() => setClaimConfirmOpen(false)}
      onConfirm={() => { setClaimConfirmOpen(false); claimForeign(gateway) }}
    />
  </>
}
