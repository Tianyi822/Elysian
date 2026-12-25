import { act, renderHook } from '@testing-library/react'
import { expect, it, vi } from 'vitest'
import { chatTestApi, chatTestUserInput } from '../../test/agentChatFixtures'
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

it.each(['queued', 'waiting-task', 'waiting-resource', 'waiting-recovery', 'waiting-approval', 'preparing-runtime'] as const)(
  '%s 持续快速核对，审批不订阅输出，终态完成后停止', async status => {
    const backend = chatTestApi()
    backend.hold()
    const run = await backend.api.createTask('server-session', { requestId: '1', content: '进行中' })
    const store = useAgentChatStore
    await store.getState().newSession()
    store.setState({ run: status === 'preparing-runtime' ? { ...run, phase: status } : { ...run, status },
      remoteSession: backend.session, session: { ...store.getState().session!, remote: { sessionId: backend.session.id } } })
    const refresh = vi.fn(async () => {})
    const chat = { ...store.getState(), refresh }
    vi.useFakeTimers()
    const view = renderHook((active: boolean) => useChatPolling(backend.api, chat, active ? run.id : undefined), { initialProps: true })
    try {
      await act(() => vi.advanceTimersByTimeAsync(59_999))
      expect(refresh).toHaveBeenCalledTimes(40)
      expect(backend.api.stream).toHaveBeenCalledTimes(status === 'waiting-approval' ? 0 : 1)
      act(() => store.setState({ run: { ...run, status: 'succeeded' }, remoteSession: { ...backend.session, activeRunId: undefined } }))
      view.rerender(false)
      await act(() => vi.advanceTimersByTimeAsync(60_000))
      expect(refresh).toHaveBeenCalledTimes(41)
      if (status !== 'waiting-approval') expect(backend.api.stream.mock.lastCall![2].aborted).toBe(true)
    } finally {
      view.unmount()
      store.getState().clearDisplay()
      vi.useRealTimers()
    }
  })

it('等待输入时仅对当前轮已核实的问题降频，恢复焦点立即读取', async () => {
  const backend = chatTestApi()
  backend.hold()
  const run = await backend.api.createTask('server-session', { requestId: '1', content: '等待输入' })
  const store = useAgentChatStore
  await store.getState().newSession()
  store.setState({ run: { ...run, status: 'waiting-input' }, remoteSession: backend.session,
    session: { ...store.getState().session!, remote: { sessionId: backend.session.id } } })
  const refresh = vi.fn(async () => {})
  const chat = { ...store.getState(), refresh }
  vi.useFakeTimers()
  const view = renderHook(() => useChatPolling(backend.api, chat, run.id))
  try {
    await act(() => vi.advanceTimersByTimeAsync(1500))
    expect(refresh).toHaveBeenCalledTimes(2)
    act(() => store.setState({ timelines: { [run.id]: { runId: run.id, status: 'waiting-input', done: false,
      entries: [{ id: 'q', kind: 'user-input', modelRequestId: 'm1', requestIndex: 1, startedAt: '',
        userInput: { ...chatTestUserInput, runId: run.id } }] } } }))
    refresh.mockClear()
    await act(() => vi.advanceTimersByTimeAsync(60_000))
    expect(refresh).toHaveBeenCalledTimes(12)
    await act(async () => { window.dispatchEvent(new Event('focus')) })
    expect(refresh).toHaveBeenCalledTimes(13)
    expect(backend.api.stream).not.toHaveBeenCalled()
    act(() => store.setState({ syncErrorMessage: '读取失败' }))
    await act(() => vi.advanceTimersByTimeAsync(1500))
    expect(refresh).toHaveBeenCalledTimes(15)
  } finally {
    view.unmount()
    store.getState().clearDisplay()
    vi.useRealTimers()
  }
})

it.each(['recovery-required', 'waiting-model', 'waiting-storage'] as const)('%s 核实后关闭输出流，五秒核对，恢复后重连', async status => {
  const backend = chatTestApi()
  backend.hold()
  const run = await backend.api.createTask('server-session', { requestId: '1', content: '等待' })
  const store = useAgentChatStore
  await store.getState().newSession()
  store.setState({ run: { ...run, status }, remoteSession: backend.session, session: { ...store.getState().session!, remote: { sessionId: backend.session.id } } })
  const refresh = vi.fn(async () => {})
  const chat = { ...store.getState(), refresh }
  vi.useFakeTimers()
  const nextAt = new Date(Date.now() + 2200).toISOString()
  const view = renderHook(() => useChatPolling(backend.api, chat, run.id))
  try {
    await act(() => vi.advanceTimersByTimeAsync(0))
    const signal = backend.api.stream.mock.lastCall![2]
    expect(signal.aborted).toBe(false)
    act(() => store.setState({ timelines: { [run.id]: { runId: run.id, status, entries: [], done: false,
      wait: status === 'recovery-required' ? undefined : { kind: status, attempts: 1, nextAt } } } }))
    expect(signal.aborted).toBe(true)
    refresh.mockClear()
    await act(() => vi.advanceTimersByTimeAsync(4999))
    expect(refresh).toHaveBeenCalledTimes(status === 'recovery-required' ? 0 : 1)
    refresh.mockClear()
    await act(() => vi.advanceTimersByTimeAsync(60_000))
    expect(refresh).toHaveBeenCalledTimes(12)
    act(() => store.setState({ run }))
    await act(() => vi.advanceTimersByTimeAsync(0))
    expect(backend.api.stream.mock.lastCall![2].aborted).toBe(false)
    expect(refresh).toHaveBeenCalledTimes(13)
  } finally {
    view.unmount()
    store.getState().clearDisplay()
    vi.useRealTimers()
  }
})
