import { act, renderHook } from '@testing-library/react'
import { expect, it, vi } from 'vitest'
import { chatTestApi } from '../../test/agentChatFixtures'
import { useAgentChatStore } from '../../stores/agentChatStore'
import { useChatPolling } from './useChatPolling'

it('有效快照降低详情刷新频率，等待审批时立即恢复快速读取', async () => {
  const backend = chatTestApi()
  backend.hold()
  const run = await backend.api.createTask('server-session', { requestId: '1', content: '测试' })
  const store = useAgentChatStore
  await store.getState().newSession()
  store.setState({ run, session: { ...store.getState().session!, remote: { sessionId: backend.session.id } } })
  const refresh = vi.fn(async () => {})
  const chat = { ...store.getState(), refresh }
  vi.useFakeTimers()
  const view = renderHook(() => useChatPolling(backend.api, chat, run.id))
  try {
    await act(() => vi.advanceTimersByTimeAsync(59999))
    expect(refresh).toHaveBeenCalledTimes(40)
    refresh.mockClear()
    act(() => store.setState({ streamingRunId: run.id }))
    await act(() => vi.advanceTimersByTimeAsync(60000))
    expect(refresh).toHaveBeenCalledTimes(6)
    act(() => store.setState({ run: { ...run, status: 'waiting-approval' } }))
    await act(() => vi.advanceTimersByTimeAsync(0))
    expect(refresh).toHaveBeenCalledTimes(7)
    await act(() => vi.advanceTimersByTimeAsync(1500))
    expect(refresh).toHaveBeenCalledTimes(8)
  } finally {
    view.unmount()
    store.getState().clearDisplay()
    vi.useRealTimers()
  }
})
