import { Suspense } from 'react'
import { createBrowserRouter, createMemoryRouter, Navigate, useSearchParams } from 'react-router'
import type { RouteObject } from 'react-router'
import type { headerAccessories } from './headerAccessories'
import { LoginPage } from '../features/auth/LoginPage'
import {
  AgentChatPage,
  AppShell,
  ContainerPage,
  CronPage,
  DashboardPage,
  DatabasePage,
  FilesPage,
  LogsPage,
  SecurityPage,
  SettingsPage,
  TerminalPage,
  WebsitesPage,
} from './lazyRoutes'
import { ShellBootFallback } from './layout/ShellBootFallback'
import { NotFoundPage } from './NotFoundPage'
import { ErrorRecovery } from './ErrorRecovery'
import { RequireArea } from './RequireArea'
import { RequireSession } from './RequireSession'

/** 路由级外壳插槽：页面经 handle 向顶栏贡献控件与标题行为，外壳不硬编码具体页面。 */
export type RouteHandle = {
  headerAccessory?: keyof typeof headerAccessories
  /** 页头的局部布局与控件样式。 */
  headerClassName?: string
  /** 页面自带页签式标题时置 true：顶栏不再渲染可视标题，页签占据标题位。 */
  hideHeaderTitle?: boolean
  /** 全屏型页面（如终端）置 true：整条顶栏不渲染，页面吃掉顶栏以下全部高度。 */
  hideHeader?: boolean
  /** 主区去掉内边距并禁止外层滚动，让全屏页自己吃高度。 */
  flushMain?: boolean
}

/** 尚未设计的 Agent 子页仅保留访问门禁与空白内容。 */
function agentPage(title: string) {
  return (
    <RequireArea area="agent" title={title}>
      {null}
    </RequireArea>
  )
}

/** 旧模型配置地址继续转到系统设置。 */
function AgentCapabilitiesRoute() {
  const [params] = useSearchParams()
  return params.get('tab') === 'models'
    ? <Navigate to="/settings?tab=models" replace />
    : <Navigate to="/agent" replace />
}

/**
 * 路由表只有这一份。本阶段仪表盘为主界面，Docker 区承载容器与镜像两个视图，
 * 后续界面按同一模板回归时在这里加路由。/login 是顶层平级路由（不进 AppShell、
 * 不包 RequireArea）；其余全部子路由在会话闸门（RequireSession）之内。
 */
export const routes: RouteObject[] = [
  { path: '/login', element: <LoginPage />, errorElement: <ErrorRecovery /> },
  {
    path: '/',
    errorElement: <ErrorRecovery />,
    element: (
      <RequireSession>
        <Suspense fallback={<ShellBootFallback />}>
          <AppShell />
        </Suspense>
      </RequireSession>
    ),
    children: ([
      {
        index: true,
        handle: { hideHeader: true, flushMain: true } satisfies RouteHandle,
        element: (
          <RequireArea area="dashboard" title="仪表盘">
            <DashboardPage />
          </RequireArea>
        ),
      },
      {
        path: 'security',
        handle: {
          headerAccessory: 'security',
          headerClassName: 'aligned-header',
          hideHeaderTitle: true,
        } satisfies RouteHandle,
        element: (
          <RequireArea area="security" title="安全">
            <SecurityPage />
          </RequireArea>
        ),
      },
      {
        path: 'docker',
        handle: {
          headerAccessory: 'docker',
          headerClassName: 'aligned-header',
          hideHeaderTitle: true,
        } satisfies RouteHandle,
        element: (
          <RequireArea area="containers" title="Docker">
            <ContainerPage />
          </RequireArea>
        ),
      },
      {
        path: 'databases',
        handle: { hideHeader: true, flushMain: true } satisfies RouteHandle,
        element: (
          <RequireArea area="databases" title="数据库">
            <DatabasePage />
          </RequireArea>
        ),
      },
      {
        path: 'files/*',
        handle: { hideHeader: true, flushMain: true } satisfies RouteHandle,
        element: (
          <RequireArea area="files" title="文件管理">
            <FilesPage />
          </RequireArea>
        ),
      },
      {
        path: 'logs',
        handle: {
          headerAccessory: 'logs',
          headerClassName: 'aligned-header',
          hideHeaderTitle: true,
        } satisfies RouteHandle,
        element: (
          <RequireArea area="logs" title="平台日志">
            <LogsPage />
          </RequireArea>
        ),
      },
      {
        path: 'terminals',
        handle: {
          hideHeader: true,
          flushMain: true,
        } satisfies RouteHandle,
        element: (
          <RequireArea area="terminals" title="终端">
            <TerminalPage />
          </RequireArea>
        ),
      },
      {
        path: 'websites',
        element: (
          <RequireArea area="websites" title="网站">
            <WebsitesPage />
          </RequireArea>
        ),
      },
      {
        path: 'cron',
        handle: { hideHeader: true } satisfies RouteHandle,
        element: (
          <RequireArea area="cron" title="定时任务">
            <CronPage />
          </RequireArea>
        ),
      },
      {
        path: 'agent',
        handle: { hideHeader: true, flushMain: true } satisfies RouteHandle,
        element: <RequireArea area="agent" title="Ely 工作台"><AgentChatPage /></RequireArea>,
      },
      {
        path: 'agent/capabilities',
        element: <AgentCapabilitiesRoute />,
      },
      {
        path: 'agent/extensions',
        element: agentPage('技能与 MCP'),
      },
      {
        path: 'settings',
        handle: { headerAccessory: 'settings', headerClassName: 'aligned-header', hideHeaderTitle: true } satisfies RouteHandle,
        element: (
          <RequireArea area="settings" title="设置">
            <SettingsPage />
          </RequireArea>
        ),
      },
      { path: '*', element: <NotFoundPage /> },
    ] satisfies RouteObject[]).map(route => ({ ...route, errorElement: <ErrorRecovery page /> })),
  },
]

export const browserRouter = createBrowserRouter(routes)

/** 测试用内存路由，避免测试依赖浏览器地址栏。 */
export function createAppRouter(initialEntries: string[] = ['/']) {
  return createMemoryRouter(routes, { initialEntries })
}
