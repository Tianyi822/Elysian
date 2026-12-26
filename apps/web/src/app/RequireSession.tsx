import { useEffect, useRef, useState } from 'react'
import type { ReactNode } from 'react'
import { Navigate, useLocation } from 'react-router'
import { GatewayProvider, useSessionGateway } from '../adapters/GatewayProvider'
import { ErrorState, LoadingState } from '../components/states/StateViews'
import { useSilentPolling } from '../components/useSilentPolling'
import { useSessionStore } from '../stores/sessionStore'
import type { ElysianGateway, GatewayEntry } from '../contracts/adapters'
import { captureAuthGeneration } from '../utils/authGeneration'
import { ReloadButton } from './ErrorRecovery'
import { Button } from '../components/Button'
import { ShellBootFallback } from './layout/ShellBootFallback'
import { importers } from './lazyRoutes'
import { preloadDashboard, preloadRoute } from './preloadRoutes'

/**
 * 会话闸门：包住 AppShell 路由，未登录（真实会话模式）一律重定向 /login 并记住
 * 来源路径，登录成功后回跳。演示模式（本地无后端）永不重定向；探测请求本身失败
 * 渲染错误态与重试，不让页面停在无限加载。
 */
export function RequireSession({ children }: { children: ReactNode }) {
  const gateway = useSessionGateway()
  const location = useLocation()
  const phase = useSessionStore((state) => state.phase)
  const mode = useSessionStore((state) => state.mode)
  const probe = useSessionStore((state) => state.probe)
  const revalidate = useSessionStore((state) => state.revalidate)

  useEffect(() => {
    void probe(gateway)
  }, [probe, gateway])

  const check = () => revalidate(gateway)
  useSilentPolling(check, {
    intervalMs: 15_000, enabled: phase === 'authed' && mode === 'real', scope: gateway,
    onFocus: check, refreshOnOnline: true,
  })

  const prefetched = useRef(false)
  useEffect(() => {
    if (prefetched.current || phase !== 'authed') return
    if (location.pathname === '/' || location.pathname === '') return
    if (document.visibilityState !== 'visible') return
    prefetched.current = true
    preloadDashboard()
  }, [phase, location.pathname])

  if (phase === 'unknown') {
    return <LoadingState label="正在检查登录状态…" />
  }

  if (phase === 'error') {
    return (
      <ErrorState
        title="登录状态检查失败"
        description="无法连接面板服务，请确认服务已启动。"
        notify={false}
        onRetry={() => void probe(gateway)}
      />
    )
  }

  if (phase === 'anonymous' && mode === 'real') {
    return <Navigate to="/login" replace state={{ from: location.pathname + location.search }} />
  }

  if ('loadGateway' in gateway) return <BusinessGateway key={captureAuthGeneration()} entry={gateway}>{children}</BusinessGateway>
  return <>{children}</>
}

function BusinessGateway({ entry, children }: { entry: Extract<GatewayEntry, { loadGateway: unknown }>; children: ReactNode }) {
  const { pathname } = useLocation()
  const [ready, setReady] = useState<ElysianGateway | null>()
  const [attempt, setAttempt] = useState(0)
  useEffect(() => {
    // 首次直达与刷新也并行下载当前页。页面挂载和数据读取仍受两层权限检查约束。
    if (ready === undefined) preloadRoute(pathname)
  }, [pathname, ready])
  useEffect(() => {
    const generation = captureAuthGeneration()
    let active = true
    const commit = (value: ElysianGateway | null) => {
      if (active && generation === captureAuthGeneration()) setReady(value)
    }
    void Promise.all([entry.loadGateway(), importers.shell()]).then(([full]) => commit(full), () => commit(null))
    return () => { active = false }
  }, [entry, attempt])
  if (ready === null) return <ErrorState notify={false} title="工作台加载失败" description="请检查网络后重试。"
    action={<div className="mt-2 flex flex-wrap justify-center gap-2">
      <Button type="button" onClick={() => { setReady(undefined); setAttempt(value => value + 1) }}>重试</Button>
      <ReloadButton />
    </div>} />
  if (!ready) return <ShellBootFallback />
  return <GatewayProvider gateway={ready}>{children}</GatewayProvider>
}
