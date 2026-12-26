import * as Tooltip from '@radix-ui/react-tooltip'
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { expect, it, vi } from 'vitest'
import { ChatSendButton } from './ChatEffects'

vi.mock('metal-fx', () => ({
  MetalFx: ({ className, paused, children, ...rest }: {
    className?: string
    paused?: boolean
    children?: React.ReactNode
    [key: string]: unknown
  }) => (
    <div
      className={className}
      data-paused={String(Boolean(paused))}
      aria-hidden={rest['aria-hidden'] as boolean | 'true' | 'false' | undefined}
      inert={Boolean(rest.inert)}
    >
      {children}
    </div>
  ),
}))

it('仅有 WebGL2 构造器但无法创建上下文时保留静态按钮', async () => {
  vi.stubGlobal('WebGL2RenderingContext', class {})
  const getContext = vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue(null)
  try {
    const { container } = render(<Tooltip.Provider>
      <ChatSendButton label="发送消息" disabled={false} onPress={vi.fn()} />
    </Tooltip.Provider>)
    await waitFor(() => expect(getContext).toHaveBeenCalledWith('webgl2'))
    expect(container.querySelector('.chat-send-metal')).toBeNull()
    expect(screen.getByRole('button', { name: '发送消息' })).toBeEnabled()
  } finally {
    getContext.mockRestore()
    vi.unstubAllGlobals()
  }
})

it('发送按钮的特效层不参与交互，操作交给独立按钮', async () => {
  vi.stubGlobal('WebGL2RenderingContext', class {})
  const getContext = vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue(null)
  getContext.mockReturnValueOnce({ getExtension: () => null } as unknown as WebGL2RenderingContext)
  const onPress = vi.fn()
  try {
    const { container } = render(<Tooltip.Provider>
      <ChatSendButton label="发送消息" disabled={false} onPress={onPress} />
    </Tooltip.Provider>)
    await waitFor(() => expect(container.querySelector('.chat-send-metal')).toBeInTheDocument())
    const effect = container.querySelector('.chat-send-metal')
    const button = screen.getByRole('button', { name: '发送消息' })
    expect(effect).toHaveAttribute('inert')
    expect(effect).toHaveAttribute('aria-hidden', 'true')
    expect(button.closest('[inert]')).toBeNull()
    fireEvent.click(button)
    expect(onPress).toHaveBeenCalledOnce()
  } finally {
    getContext.mockRestore()
    vi.unstubAllGlobals()
  }
})

it('编辑可发送状态持续运行金属动画，离屏暂停、禁用时卸载', async () => {
  vi.stubGlobal('WebGL2RenderingContext', class {})
  const getContext = vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue({ getExtension: () => null } as unknown as WebGL2RenderingContext)
  let hidden = false
  const originalHidden = Object.getOwnPropertyDescriptor(document, 'hidden')
  Object.defineProperty(document, 'hidden', { configurable: true, get: () => hidden })
  try {
    const { container, rerender } = render(<Tooltip.Provider>
      <ChatSendButton label="发送消息" disabled={false} onPress={vi.fn()} />
    </Tooltip.Provider>)
    await waitFor(() => expect(container.querySelector('.chat-send-metal')).toBeInTheDocument())
    expect(container.querySelector('.chat-send-metal')).toHaveAttribute('data-paused', 'false')

    vi.useFakeTimers()
    try {
      await act(async () => { await vi.advanceTimersByTimeAsync(10000) })
      expect(container.querySelector('.chat-send-metal')).toHaveAttribute('data-paused', 'false')

      hidden = true
      await act(async () => { document.dispatchEvent(new Event('visibilitychange')) })
      expect(container.querySelector('.chat-send-metal')).toHaveAttribute('data-paused', 'true')

      hidden = false
      await act(async () => { document.dispatchEvent(new Event('visibilitychange')) })
      expect(container.querySelector('.chat-send-metal')).toHaveAttribute('data-paused', 'false')

      rerender(<Tooltip.Provider>
        <ChatSendButton label="发送消息" disabled={true} onPress={vi.fn()} />
      </Tooltip.Provider>)
      expect(container.querySelector('.chat-send-metal')).toBeNull()
    } finally {
      vi.useRealTimers()
    }
  } finally {
    if (originalHidden) Object.defineProperty(document, 'hidden', originalHidden)
    else delete (document as { hidden?: boolean }).hidden
    getContext.mockRestore()
    vi.unstubAllGlobals()
  }
})
