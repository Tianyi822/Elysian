import { useEffect, useRef, useState } from 'react'
import type { ReactNode } from 'react'
import { Check, Copy } from './icons'
import { useMessageStore } from '../stores/messageStore'
import { writeClipboardText } from '../utils/clipboardText'
import { Button } from './Button'
import { messageOf } from '../utils/errorMessage'

/** 复制成功后的反馈时长（毫秒）。 */
const FEEDBACK_MS = 1_500

function notifyCopyFailed(error: unknown): void {
  useMessageStore.getState().notify({
    tone: 'danger',
    message: `复制失败：浏览器拒绝了剪贴板访问（${messageOf(error, '未知原因')}）`,
  })
}

/**
 * 复制到剪贴板并给出反馈的共用逻辑：
 * - `copied` 是行内反馈窗口（按钮短暂显示「已复制」）；
 * - 默认记录全局通知，选择行内反馈时由调用方显示 error；
 * - 连点时清掉上一个定时器重新计时；卸载时清定时器。
 */
export function useClipboardCopy(options: { notify?: boolean } = {}): {
  copied: boolean
  error: string
  copy(value: string, label: string): Promise<void>
} {
  const shouldNotify = options.notify ?? true
  const [copied, setCopied] = useState(false)
  const [error, setError] = useState('')
  const timerRef = useRef<number | undefined>(undefined)

  useEffect(() => () => window.clearTimeout(timerRef.current), [])

  const copy = async (value: string, label: string) => {
    setError('')
    try {
      await writeClipboardText(value)
      window.clearTimeout(timerRef.current)
      setCopied(true)
      timerRef.current = window.setTimeout(() => setCopied(false), FEEDBACK_MS)
      if (shouldNotify) useMessageStore.getState().notify({ tone: 'success', message: `已复制${label}` })
    } catch (error) {
      setCopied(false)
      setError('浏览器拒绝了剪贴板访问，请选择文本手动复制。')
      if (shouldNotify) notifyCopyFailed(error)
    }
  }

  return { copied, copy, error }
}

/**
 * 复制按钮：把值写进剪贴板，成功后按钮文案短暂变成「已复制」。
 * 剪贴板被拒时默认发通知，关闭通知后在按钮旁显示错误。
 */
export function CopyButton({
  label,
  value,
  tooltip,
  icon,
  notify = true,
}: {
  label: string
  value: string
  tooltip: string
  icon?: ReactNode
  notify?: boolean
}) {
  const { copied, copy, error } = useClipboardCopy({ notify })

  return <>
    <Button variant="outline"
      type="button"
      onClick={() => void copy(value, label)}
      title={tooltip}
      className="action-button shrink-0 gap-1.5 border border-line px-2 py-1.5 text-xs text-fg-muted transition-colors hover:bg-surface-raised hover:text-fg"
    >
      {copied ? <Check aria-hidden size={13} /> : (icon ?? <Copy aria-hidden size={13} />)}
      {copied ? '已复制' : label}
    </Button>
    {!notify && error && <span role="alert" className="block text-xs text-danger">{error}</span>}
  </>
}
