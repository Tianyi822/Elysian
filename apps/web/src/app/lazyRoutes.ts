import { createElement, lazy, useState, type ComponentType } from 'react'

/**
 * 路由级代码分割的唯一 importer 出口。lazy 组件与登录后的 idle 预取共用同一
 * Promise，避免重复请求同一块。登录页、NotFound 保持静态，顶栏页签随 AppShell 同步装配。
 */
function sharedImport<T>(load: () => Promise<T>) {
  let request: Promise<T> | undefined
  let loaded: T | undefined
  const fetchModule = () => request ??= load().then(module => {
    loaded = module
    return module
  }, error => { request = undefined; throw error })
  // 首次渲染时已预取成功的模块直接使用，避免为已完成的 Promise 再显示占位。
  function page(select: (module: T) => ComponentType) {
    const Lazy = lazy(() => fetchModule().then(module => ({ default: select(module) })))
    return function RouteComponent() {
      const [component] = useState(() => loaded ? select(loaded) : Lazy)
      return createElement(component)
    }
  }
  return Object.assign(fetchModule, { page })
}

export const importers = {
  shell: sharedImport(() => import('./layout/AppShell')),
  dashboard: sharedImport(() => import('../features/dashboard/DashboardPage')),
  security: sharedImport(() => import('../features/security/SecurityPage')),
  container: sharedImport(() => import('../features/container/ContainerPage')),
  database: sharedImport(() => import('../features/database/DatabasePage')),
  files: sharedImport(() => import('../features/files/FilesPage')),
  logs: sharedImport(() => import('../features/logs/LogsPage')),
  terminal: sharedImport(() => import('../features/terminal/TerminalPage')),
  websites: sharedImport(() => import('../features/websites/WebsitesPage')),
  cron: sharedImport(() => import('../features/cron/CronPage')),
  agent: sharedImport(() => import('../features/agent/AgentChatPage')),
  settings: sharedImport(() => import('../features/settings/SettingsPage')),
} as const

export const AppShell = importers.shell.page(m => m.AppShell)
export const DashboardPage = importers.dashboard.page(m => m.DashboardPage)
export const SecurityPage = importers.security.page(m => m.SecurityPage)
export const ContainerPage = importers.container.page(m => m.ContainerPage)
export const DatabasePage = importers.database.page(m => m.DatabasePage)
export const FilesPage = importers.files.page(m => m.FilesPage)
export const LogsPage = importers.logs.page(m => m.LogsPage)
export const TerminalPage = importers.terminal.page(m => m.TerminalPage)
export const WebsitesPage = importers.websites.page(m => m.WebsitesPage)
export const CronPage = importers.cron.page(m => m.CronPage)
export const AgentChatPage = importers.agent.page(m => m.AgentChatPage)
export const SettingsPage = importers.settings.page(m => m.SettingsPage)
