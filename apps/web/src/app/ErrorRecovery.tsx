import { Component } from 'react'
import type { ReactNode } from 'react'
import { Button } from '../components/Button'
import { ErrorState } from '../components/states/StateViews'

export function ReloadButton() {
  return <Button type="button" variant="outline" onClick={() => window.location.reload()}>重新加载页面</Button>
}

// 仅由用户触发整页重载，避免旧分块失效或离线时反复刷新。
export function ErrorRecovery({ page = false }: { page?: boolean }) {
  return (
    <div className={`app-canvas flex items-center justify-center p-4 md:p-6 ${page ? 'h-full' : 'h-dvh'}`}>
      <ErrorState notify={false} title={page ? '页面显示失败' : '工作台加载失败'}
        description="请检查网络连接后重新加载页面。如果面板正在更新，请稍后再试。"
        action={<ReloadButton />} />
    </div>
  )
}

export class AppErrorBoundary extends Component<{ children: ReactNode }> {
  override state = { failed: false }

  static getDerivedStateFromError() {
    return { failed: true }
  }

  override render() {
    return this.state.failed ? <ErrorRecovery /> : this.props.children
  }
}
