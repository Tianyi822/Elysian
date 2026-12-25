import * as Tooltip from '@radix-ui/react-tooltip'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { expect, it, vi } from 'vitest'
import { ChatSendButton } from './ChatEffects'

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
