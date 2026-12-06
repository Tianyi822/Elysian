import * as Tooltip from '@radix-ui/react-tooltip'
import { fireEvent, render, screen } from '@testing-library/react'
import { expect, it, vi } from 'vitest'
import { ChatSendButton } from './ChatEffects'

it('发送按钮的特效层不参与交互，操作交给独立按钮', () => {
  vi.stubGlobal('WebGL2RenderingContext', class {})
  const getContext = vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue(null)
  const onPress = vi.fn()
  try {
    const { container } = render(<Tooltip.Provider>
      <ChatSendButton label="发送消息" disabled={false} onPress={onPress} />
    </Tooltip.Provider>)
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
