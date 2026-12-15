import { useEffect } from 'react'
import { panelTaskIsActive } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { PanelNetworkError, probeSameOriginHealth } from '../../adapters/http/panelHttpAdapter'
import { captureAuthGeneration } from '../../utils/authGeneration'
import { usePanelStore } from '../../stores/panelStore'
import { useSessionStore } from '../../stores/sessionStore'
import { useMessageStore } from '../../stores/messageStore'
import { panelAddress } from '../../utils/panelAddress'
import { openPanelAddress } from '../../utils/panelNavigation'
import { readPanelPending } from '../../stores/panelPending'
import { frontendCommit, readPanelReload } from '../../stores/panelReload'
import { PanelReloadCountdown } from './PanelReloadCountdown'
import { messageOf } from '../../utils/errorMessage'

const DISCONNECT_BUDGET_MS = 120_000

/** 登录后唯一的维护监控。业务路由和标签页可见性均不控制其生命周期。 */
export function PanelUpdateMonitor() {
  const gateway = useGateway()
  const phase = useSessionStore(s => s.phase)
  useEffect(() => {
    if (phase !== 'authed') return
    const auth = captureAuthGeneration(), abort = new AbortController()
    let stopped = false, busy = false, initialized = false
    let timer: ReturnType<typeof setTimeout> | undefined
    let disconnectedAt: number | undefined, recovering = false
    let discoverAt = 0
    let refreshedTerminal: string | undefined
    const current = () => !stopped && !abort.signal.aborted && auth === captureAuthGeneration()
    const store = () => usePanelStore.getState()
    const schedule = (delay: number) => {
      if (!current()) return
      clearTimeout(timer)
      timer = setTimeout(() => void tick(), delay)
    }
    const wake = () => {
      if (!current()) return
      if (!busy) schedule(0)
    }
    const rediscover = () => {
      discoverAt = 0
      wake()
    }
    const onVisible = () => {
      if (document.visibilityState === 'visible') rediscover()
    }
    const tick = async () => {
      if (!current() || busy) return
      busy = true
      let next = 15_000
      let loaded = false, failed = false
      try {
        if (!initialized) {
          initialized = true
          if (!store().pending) store().setPending(readPanelPending())
          await store().load(gateway, { signal: abort.signal })
          discoverAt = Date.now() + 15_000
          loaded = true
          if (!current()) return
        }
        const pending = store().pending
        if (pending) {
          next = 2000
          try {
            const found = await gateway.panel.taskByRequest(pending.requestId, abort.signal)
            if (!current()) return
            if (found && store().acceptPending(found, pending.requestId)) {
              useMessageStore.getState().notify({ tone: 'info', message: '面板维护任务已提交' })
            } else if (store().pending?.requestId === pending.requestId) usePanelStore.setState({ progressError: null })
          } catch (cause) {
            if (current() && store().pending?.requestId === pending.requestId) usePanelStore.setState({ progressError: messageOf(cause, '查询维护提交结果失败') })
          }
        }
        if (recovering) {
          next = 5000
          const health = await probeSameOriginHealth(abort.signal)
          if (!current()) return
          if (!health) return
          recovering = false; disconnectedAt = undefined
          usePanelStore.setState({ connectionError: null })
        }
        const task = store().task
        const polling = task && (panelTaskIsActive(task) || task.cliRegistration?.status === 'pending' || store().hasMore)
        if (polling) {
          next = 2000
          const nextUrl = new URL(panelAddress(task.newPorts.frontendPort))
          if ((panelTaskIsActive(task) || task.cliRegistration?.status === 'pending') && nextUrl.origin !== window.location.origin) {
            const probeAbort = new AbortController()
            const cancel = () => probeAbort.abort()
            abort.signal.addEventListener('abort', cancel, { once: true })
            const timeout = setTimeout(cancel, 3000)
            let ready = false
            try { ready = await gateway.panel.ready(nextUrl.origin, task.id, probeAbort.signal) } catch { /* 维护期间新入口可能暂不可达。 */ }
            finally { clearTimeout(timeout); abort.signal.removeEventListener('abort', cancel) }
            if (!current()) return
            if (ready) { nextUrl.searchParams.set('maintenanceTask', task.id); openPanelAddress(nextUrl.toString()); return }
          }
          const report = await store().poll(gateway, abort.signal)
          if (!current()) return
          if (report?.hasMore) next = 0
          disconnectedAt = undefined
          usePanelStore.setState({ connectionError: null, progressError: null })
        } else if (!pending && !loaded && Date.now() >= discoverAt) {
          await store().load(gateway, { signal: abort.signal })
          discoverAt = Date.now() + 15_000
          if (!current()) return
        }
        const finished = store().task
        if (!finished || panelTaskIsActive(finished)) return
        if (finished.kind === 'update' && finished.state === 'succeeded') {
          const saved = store().reload ?? readPanelReload()
          const built = frontendCommit()
          const savedForTask = saved?.taskId === finished.id && saved.targetCommit === finished.targetCommit ? saved : undefined
          const tracked = store().trackedTaskId === finished.id || savedForTask !== undefined
          // 外部安装可能已越过账本中的最后一次更新。历史任务只在当前服务报告同一目标时参与刷新。
          const currentTarget = built !== '' && store().info?.commit === finished.targetCommit
          if (built !== '' && built === finished.targetCommit) {
            usePanelStore.setState({ verifiedUpdate: finished.id, verificationError: null, needsManualReload: false })
          } else if ((tracked || currentTarget) && store().verifiedUpdate !== finished.id && !savedForTask?.executed) {
            next = Math.min(next, 5000)
            const health = await probeSameOriginHealth(abort.signal)
            if (!current() || store().task?.id !== finished.id) return
            if (health?.commit && health.commit === finished.targetCommit) {
              store().requestReload(finished, store().submittedUpdateId === finished.id ? 'countdown' : 'immediate')
            } else if (tracked) usePanelStore.setState({ needsManualReload: true, verificationError: health?.commit
              ? '面板已恢复，但运行版本与更新目标不一致。请查看维护进程日志或在服务器核实。'
              : '面板已恢复，但暂无法确认运行版本，未自动刷新页面；可手动重新加载后查看当前版本。' })
          }
        } else if (store().trackedTaskId === finished.id && refreshedTerminal !== finished.id) {
          refreshedTerminal = finished.id
          await store().load(gateway, { preserveTask: true, signal: abort.signal })
        }
      } catch (cause) {
        failed = true
        if (!current()) return
        next = 2000
        if (cause instanceof PanelNetworkError) {
          disconnectedAt ??= Date.now()
          usePanelStore.setState({ progressError: null })
          if (Date.now() - disconnectedAt >= DISCONNECT_BUDGET_MS) {
            recovering = true; next = 5000
            usePanelStore.setState({ connectionError: store().task?.kind === 'ports'
              ? '等待面板恢复连接超时。请打开下方新地址；如果已回滚，请使用原地址，并在服务器查看维护日志。'
              : '等待面板恢复连接超时。面板可能仍在重启或执行维护，恢复后会自动重连；也可手动重新加载面板；如长时间未恢复，请在服务器查看维护日志。' })
          }
        } else {
          disconnectedAt = undefined
          usePanelStore.setState({ connectionError: null, progressError: messageOf(cause, '读取维护任务失败') })
        }
      } finally {
        busy = false
        if (recovering) next = 5000
        else if (store().hasMore && !failed) next = 0
        else if (store().pending || (store().task && (panelTaskIsActive(store().task!) || store().task?.cliRegistration?.status === 'pending'))) next = Math.min(next, recovering ? 5000 : 2000)
        else next = Math.min(next, Math.max(0, discoverAt - Date.now()))
        schedule(next)
      }
    }
    const unsubscribe = usePanelStore.subscribe((state, previous) => {
      if (!busy && (state.task?.id !== previous.task?.id || state.task?.state !== previous.task?.state || state.pending?.requestId !== previous.pending?.requestId)) wake()
      if (previous.connectionError && !state.connectionError) { recovering = false; disconnectedAt = undefined; if (!busy) wake() }
    })
    const wakeEvents = ['focus', 'pageshow', 'online'] as const
    wakeEvents.forEach(event => window.addEventListener(event, rediscover))
    document.addEventListener('visibilitychange', onVisible)
    document.addEventListener('resume', rediscover)
    void tick()
    return () => {
      stopped = true; abort.abort(); clearTimeout(timer); unsubscribe()
      wakeEvents.forEach(event => window.removeEventListener(event, rediscover))
      document.removeEventListener('visibilitychange', onVisible)
      document.removeEventListener('resume', rediscover)
    }
  }, [gateway, phase])
  return <PanelReloadCountdown />
}
