import { Inbox, Lock, TriangleAlert } from '../icons'
import { LoadingOrb } from '../LoadingOrb'
import { CTL_SECONDARY } from '../formControl'
import type { ReactNode } from 'react'
import { useFeedbackMessage } from '../useFeedbackMessage'
import { Button } from '../Button'

/**
 * 四种页面级状态。每个页面都必须能展示这四种状态，所以它们统一在这里，
 * 不允许各页面自造一套。
 */

export function LoadingState({ label = '加载中…' }: { label?: string }) {
  return (
    <div
      role="status"
      aria-live="polite"
      className="flex items-center justify-center gap-2 panel-surface p-6 text-sm text-fg-muted"
    >
      <LoadingOrb size={24} />
      {label}
    </div>
  )
}

export function EmptyState({
  title,
  description,
  action,
  variant = 'panel',
}: {
  title: string
  description?: string
  action?: ReactNode
  variant?: 'panel' | 'plain' | 'page'
}) {
  const page = variant === 'page'
  return (
    <div className={`flex flex-col items-center text-center ${page ? 'gap-2' : 'gap-1.5'} ${variant === 'panel' ? 'panel-surface p-6' : 'py-6'}`}>
      <Inbox aria-hidden size={page ? 56 : 20} strokeWidth={page ? 1.4 : 2} className={page ? 'mb-2 text-fg-subtle' : 'text-fg-subtle'} />
      <p className={page ? 'text-lg font-semibold' : 'text-sm font-medium'}>{title}</p>
      {description ? (
        <p className={`max-w-prose text-fg-muted ${page ? 'text-sm leading-6 whitespace-pre-line text-balance' : 'text-xs'}`}>
          {description}
        </p>
      ) : null}
      {action}
    </div>
  )
}

export function ErrorState({
  title = '加载失败',
  description,
  onRetry,
  action,
  notify = true,
}: {
  title?: string
  description?: string
  onRetry?: () => void
  /** 自定义恢复动作，提供时取代默认的重试按钮——有些错误重试没有意义（如路径不存在）。 */
  action?: ReactNode
  /** 调用方已为同一错误发出通知时关闭重复播报。 */
  notify?: boolean
}) {
  useFeedbackMessage(notify ? description ? `${title}：${description}` : title : null)
  return (
    <div
      role="region"
      aria-label={title}
      className="flex flex-col items-center gap-1.5 panel-surface p-6 text-center"
    >
      <TriangleAlert aria-hidden size={20} className="text-danger" />
      <p className="text-sm font-medium">{title}</p>
      <p role="alert" className="max-w-prose text-xs text-fg-muted">{description ?? title}</p>
      {action
        ? action
        : onRetry
          ? (
              <Button variant="outline"
                type="button"
                onClick={onRetry}
                className={`${CTL_SECONDARY} mt-1 px-2`}
              >
                重试
              </Button>
            )
          : null}
    </div>
  )
}

export function NoPermissionState({
  title = '无访问权限',
  description = '当前账号没有查看这部分内容的权限。',
  notify = true,
}: {
  title?: string
  description?: string
  notify?: boolean
}) {
  useFeedbackMessage(notify ? `${title}：${description}` : null, 'warning')
  return (
    <div className="flex flex-col items-center gap-1.5 panel-surface p-6 text-center">
      <Lock aria-hidden size={20} className="text-fg-subtle" />
      <p className="text-sm font-medium">{title}</p>
      <p className="max-w-prose text-xs text-fg-muted">{description}</p>
    </div>
  )
}
