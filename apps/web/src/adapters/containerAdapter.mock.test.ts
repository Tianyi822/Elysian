import { describe, expect, it, vi } from 'vitest'
import { createMockDataset } from './mock/dataset'
import { MockContainerAdapter } from './mock/mockAdapters'
import { runContainerAdapterContract } from './containerAdapterContract'


function makeAdapter() {
  // 单一数据集实例：create 之后的 list 必须读回写入，getter 每次新建数据集会丢。
  const dataset = createMockDataset()
  return new MockContainerAdapter(
    () => dataset,
    {
      onAction: vi.fn(),
      scheduleRestart: vi.fn(),
      onCreate: vi.fn(),
    },
  )
}

runContainerAdapterContract(makeAdapter)

describe('MockContainerAdapter', () => {
  it('requestAction 改写共享数据集并回调 onAction', async () => {
    const dataset = createMockDataset()
    const onAction = vi.fn()
    const scheduleRestart = vi.fn()
    const adapter = new MockContainerAdapter(() => dataset, { onAction, scheduleRestart, onCreate: vi.fn() })

    const stopped = await adapter.requestAction('ctr-backup-agent', 'start')
    expect(stopped.status).toBe('running')
    expect(dataset.containers.find((c) => c.id === 'ctr-backup-agent')?.status).toBe('running')
    expect(onAction).toHaveBeenCalledWith('ctr-backup-agent')

    const restarted = await adapter.requestAction('ctr-nginx-proxy', 'restart')
    expect(restarted.status).toBe('restarting')
    expect(scheduleRestart).toHaveBeenCalledWith('ctr-nginx-proxy')
  })

  it('sendTerminalInput 输出与数据集联动；容器不存在在连接时抛中文错误', async () => {
    const dataset = createMockDataset()
    const adapter = new MockContainerAdapter(() => dataset, {
      onAction: vi.fn(),
      scheduleRestart: vi.fn(),
      onCreate: vi.fn(),
    })

    const info = await adapter.connectTerminal('ctr-nginx-proxy', { onFrame: () => {}, onClose: () => {} })
    expect((await adapter.executeTerminalCommand(info.id, 'env')).lines).toEqual(['TZ=Asia/Shanghai'])
    await adapter.disconnectTerminal(info.id)
    await expect(adapter.executeTerminalCommand(info.id, 'env')).rejects.toThrow('终端会话不存在')

    await expect(adapter.connectTerminal('ctr-nope', { onFrame: () => {}, onClose: () => {} })).rejects.toThrow(
      '容器不存在',
    )
  })

  it('容器演示终端的会话跨断开保留：重新接管恢复命令求值与输入权申请，结束后不能再接管', async () => {
    const dataset = createMockDataset()
    const adapter = new MockContainerAdapter(() => dataset, {
      onAction: vi.fn(),
      scheduleRestart: vi.fn(),
      onCreate: vi.fn(),
    })
    const handlers = { onFrame: vi.fn(), onClose: vi.fn() }

    const info = await adapter.connectTerminal('ctr-nginx-proxy', handlers)
    expect(info).toEqual({ id: 'ctr-term-1', kind: 'container', containerId: 'ctr-nginx-proxy', user: 'demo', hostLabel: dataset.containers.find((c) => c.id === 'ctr-nginx-proxy')!.name, prompt: '$ ' })
    await adapter.disconnectTerminal(info.id)
    await expect(adapter.executeTerminalCommand(info.id, 'env')).rejects.toThrow('终端会话不存在')
    await expect(adapter.claimTerminalInput(info.id)).rejects.toThrow('终端会话不存在')

    const attach = await adapter.attachTerminal(info.id, 0, handlers)
    expect(attach).toEqual({
      id: info.id, kind: 'container', containerId: 'ctr-nginx-proxy', user: 'demo', hostLabel: info.hostLabel, prompt: '$ ',
      from: 0, end: 0, truncated: false, prefixBytes: 0, cols: 100, rows: 30, attached: 1, input: true, own: true,
    })
    await adapter.claimTerminalInput(info.id)
    expect((await adapter.executeTerminalCommand(info.id, 'env')).lines).toEqual(['TZ=Asia/Shanghai'])

    await adapter.endTerminal(info.id)
    await expect(adapter.executeTerminalCommand(info.id, 'env')).rejects.toThrow('终端会话不存在')
    await expect(adapter.attachTerminal(info.id, 0, handlers)).rejects.toThrow('终端会话已结束')
    await expect(adapter.endTerminal(info.id)).resolves.toBeUndefined()
    expect(handlers.onClose).not.toHaveBeenCalled()
  })

  it('attachTerminal 接管不存在的容器会话被拒绝', async () => {
    const dataset = createMockDataset()
    const adapter = new MockContainerAdapter(() => dataset, {
      onAction: vi.fn(),
      scheduleRestart: vi.fn(),
      onCreate: vi.fn(),
    })
    await expect(adapter.attachTerminal('ctr-term-missing', 0, { onFrame: () => {}, onClose: () => {} })).rejects.toThrow('终端会话已结束')
  })

  it('removeImage 落实数据集：未引用镜像移除，被引用与不存在抛中文错误', async () => {
    const dataset = createMockDataset()
    const adapter = new MockContainerAdapter(() => dataset, {
      onAction: vi.fn(),
      scheduleRestart: vi.fn(),
      onCreate: vi.fn(),
    })

    await expect(adapter.removeImage('img-grafana')).resolves.toBeUndefined()
    expect(dataset.images.map((image) => image.id)).not.toContain('img-grafana')

    await expect(adapter.removeImage('img-nginx')).rejects.toThrow('镜像仍被容器引用，删除失败')
    await expect(adapter.removeImage('img-missing')).rejects.toThrow('镜像不存在，删除失败')
  })
})
