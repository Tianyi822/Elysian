import { act, render, screen, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import * as Tooltip from '@radix-ui/react-tooltip'
import { afterEach, expect, it, vi } from 'vitest'
import { GatewayProvider } from '../../adapters/GatewayProvider'
import { createMockGateway } from '../../adapters/mock/gateway'
import { chatTestApi, chatTestModel } from '../../test/agentChatFixtures'
import { useAgentChatStore } from '../../stores/agentChatStore'
import { AgentChatPage } from './AgentChatPage'
import * as composer from './ChatComposer'
import * as usage from './ChatUsageIndicator'
import * as rows from './ChatSwitchNotice'
import * as timeline from './ChatRecovery'
import Markdown from 'react-markdown'

vi.mock('react-markdown', { spy: true })

afterEach(() => {
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
  useAgentChatStore.getState().clearDisplay()
})

it.each([30, 100])('%i 轮历史在 100 次输出中不重复排版、遍历或渲染输入区', async count => {
  vi.stubGlobal('matchMedia', (query: string) => ({
    matches: query === '(min-width: 1100px)', media: query, onchange: null,
    addListener: vi.fn(), removeListener: vi.fn(), addEventListener: vi.fn(), removeEventListener: vi.fn(), dispatchEvent: () => false,
  }))
  const backend = chatTestApi()
  for (let i = 0; i < count; i++) {
    await backend.api.createTask(backend.session.id, { requestId: String(i), content: String(i) })
  }
  backend.hold()
  const run = await backend.api.createTask(backend.session.id, { requestId: 'current', content: '继续' })
  const gateway = createMockGateway({ eventStream: 'memory' })
  gateway.agentConversation = backend.api
  vi.spyOn(gateway.modelSettings, 'listModelServices').mockResolvedValue([{
    id: 'service', revision: 1, name: '测试', provider: 'openai-compatible', apiFormat: 'chat-completions',
    baseUrl: chatTestModel.baseUrl, active: true, hasCredential: true, models: [{ ...chatTestModel, enabled: true }],
  }])
  const input = vi.spyOn(composer, 'ChatComposer')
  const indicator = vi.spyOn(usage, 'ChatUsageIndicator')
  const row = vi.spyOn(rows, 'chatSwitchNotice')
  const recovery = vi.spyOn(timeline, 'ChatRecovery')
  const view = render(<MemoryRouter initialEntries={['/agent?session=server-session']}>
    <Tooltip.Provider><GatewayProvider gateway={gateway}><AgentChatPage /></GatewayProvider></Tooltip.Provider>
  </MemoryRouter>)
  await waitFor(() => expect(screen.getAllByText('你好，我是 Ely。', { selector: 'p' })).toHaveLength(count))
  await waitFor(() => expect(useAgentChatStore.getState().refreshing).toBe(false))
  const output = backend.api.stream.mock.calls.at(-1)![1]
  const snapshot = await backend.api.timeline(run.id)
  const emit = (text: string) => output({ runId: run.id, responseId: 'current', content: text, reasoning: '', done: false,
    timeline: { ...snapshot, entries: [{ kind: 'content', id: 'current', modelRequestId: 'current', requestIndex: 0,
      startedAt: backend.session.createdAt, status: 'running', text, incomplete: false }] } })
  act(() => emit('首段'))
  expect(input).toHaveBeenCalled()
  expect(row).toHaveBeenCalled()
  expect(Markdown).toHaveBeenCalled()
  vi.clearAllMocks()
  for (let i = 1; i <= 100; i++) act(() => emit('首段' + '字'.repeat(i)))
  expect(recovery).toHaveBeenCalledTimes(100)
  expect(input).not.toHaveBeenCalled()
  expect(indicator).not.toHaveBeenCalled()
  expect(row).not.toHaveBeenCalled()
  expect(vi.mocked(Markdown).mock.calls.filter(([props]) => props.children === '你好，我是 Ely。')).toHaveLength(0)
  expect(recovery.mock.calls.filter(([props]) => props.timeline.runId !== run.id)).toHaveLength(0)
  view.unmount()
})
