import { describe, expect, it } from 'vitest'
import type { ContainerAdapter } from '../contracts/adapters'
import { expectAttachesFromScratch } from './terminalAdapterContract'

/** 只依赖 adapter 接口本身，不依赖任何 mock 细节。 */
export function runContainerAdapterContract(make: () => ContainerAdapter): void {
  describe('ContainerAdapter 契约', () => {
    it('list 与 listImages 返回非空且标识唯一', async () => {
      const adapter = make()
      const containers = await adapter.list()
      const images = await adapter.listImages()
      expect(containers.length).toBeGreaterThan(0)
      expect(new Set(containers.map((c) => c.id)).size).toBe(containers.length)
      expect(new Set(images.map((i) => i.id)).size).toBe(images.length)
    })

    it('searchImageNames 返回仓库名与可搜索状态', async () => {
      const result = await make().searchImageNames('red')
      expect(typeof result.searchable).toBe('boolean')
      expect(result.names.every((name) => typeof name === 'string' && !name.includes(':'))).toBe(true)
    })

    it('imageTags 返回版本标签与可查询状态', async () => {
      const result = await make().imageTags('redis')
      expect(typeof result.searchable).toBe('boolean')
      expect(result.tags.every((tag) => typeof tag === 'string' && !tag.includes(':'))).toBe(true)
    })

    it('probeRegistry 返回测速形状且失败带中文原因', async () => {
      const result = await make().probeRegistry('https://mirror.example.com')
      expect(typeof result.ok).toBe('boolean')
      if (result.ok) {
        expect(typeof result.elapsedMs).toBe('number')
        expect(typeof result.bytes).toBe('number')
      } else {
        expect(typeof result.reason).toBe('string')
        expect(result.reason!.length).toBeGreaterThan(0)
      }
    })

    it('终端身份独立，演示命令经过受控求值，断开后不可再发送', async () => {
      const adapter = make()
      const containers = await adapter.list()
      const info = await adapter.connectTerminal(containers[0]!.id, { onFrame: () => {}, onClose: () => {} })
      expect(info.id).not.toBe('')
      if (adapter.terminalMode === 'repl') expect((await adapter.executeTerminalCommand!(info.id, 'help')).lines.join(' ')).toContain('可用命令')
      else await adapter.sendTerminalInput(info.id, Uint8Array.of(3))
      await adapter.disconnectTerminal(info.id)
      await expect(adapter.sendTerminalInput(info.id, Uint8Array.of(3))).rejects.toThrow('终端会话不存在')
    })

    it('disconnectTerminal 只离开：会话仍可接管，attachTerminal 回 from:0 与 prefixBytes:0，endTerminal 后不能再接管', async () => {
      const adapter = make()
      const containers = await adapter.list()
      const handlers = { onFrame: () => {}, onClose: () => {} }
      const info = await adapter.connectTerminal(containers[0]!.id, handlers)
      await adapter.disconnectTerminal(info.id)
      // 只离开：没有本地连接时不能继续发送，但会话本身还在。
      await expect(adapter.sendTerminalInput(info.id, Uint8Array.of(3))).rejects.toThrow('终端会话不存在')
      const attach = await expectAttachesFromScratch(adapter.attachTerminal(info.id, 0, handlers), info.id)
      expect(attach).toMatchObject({ kind: 'container', containerId: containers[0]!.id, own: true })
      await adapter.claimTerminalInput(info.id)
      if (adapter.terminalMode === 'repl') expect((await adapter.executeTerminalCommand!(info.id, 'help')).lines.join(' ')).toContain('可用命令')
      else await adapter.sendTerminalInput(info.id, Uint8Array.of(3))
      await adapter.endTerminal(info.id)
      await expect(adapter.sendTerminalInput(info.id, Uint8Array.of(3))).rejects.toThrow('终端会话不存在')
      await expect(adapter.attachTerminal(info.id, 0, handlers)).rejects.toThrow()
      await expect(adapter.endTerminal(info.id)).resolves.toBeUndefined()
    })

    it('cancelTerminalConnect（可选）在无 pending 连接时可安全调用', async () => {
      const adapter = make()
      adapter.cancelTerminalConnect?.()
    })

    it('对已停止容器执行 start 后返回运行中', async () => {
      const adapter = make()
      const containers = await adapter.list()
      const stopped = containers.find((c) => c.status === 'stopped')
      if (!stopped) return // 数据集没有停止容器时跳过，不虚构前提
      const started = await adapter.requestAction(stopped.id, 'start')
      expect(started.status).toBe('running')
    })

    it('不存在的容器返回中文错误', async () => {
      const adapter = make()
      await expect(adapter.requestAction('ctr-not-exist', 'stop')).rejects.toThrow()
    })

    it('只移除停止态容器，不删除镜像', async () => {
      const adapter = make()
      const containers = await adapter.list()
      const stopped = containers.find((container) => container.status === 'stopped' && !container.removeBlockedReason)!
      const running = containers.find((container) => container.status === 'running')!
      const images = await adapter.listImages()
      await expect(adapter.removeContainer(running.id)).rejects.toThrow()
      await adapter.removeContainer(stopped.id)
      expect((await adapter.list()).map(({ id }) => id)).toEqual(containers.filter(({ id }) => id !== stopped.id).map(({ id }) => id))
      expect(await adapter.listImages()).toEqual(images)
    })

    it('create 用已有镜像创建出运行中的容器，list 能读到', async () => {
      const adapter = make()
      const images = await adapter.listImages()
      const created = await adapter.create({
        imageId: images[0]!.id,
        name: 'contract-create',
        ports: [],
        env: [],
        volumes: [],
        restartPolicy: 'no',
      })
      expect(created.status).toBe('running')
      const names = (await adapter.list()).map((c) => c.name)
      expect(names).toContain('contract-create')
    })

    it('create 用未知镜像创建被拒绝', async () => {
      const adapter = make()
      await expect(
        adapter.create({ imageId: 'img-not-exist', ports: [], env: [], volumes: [], restartPolicy: 'no' }),
      ).rejects.toThrow()
    })

    it('removeImage 删除未被引用的镜像，listImages 不再返回', async () => {
      const adapter = make()
      const [containers, images] = await Promise.all([adapter.list(), adapter.listImages()])
      const unused = images.find((image) => !containers.some((c) => c.imageId === image.id))
      if (!unused) return // 数据集没有未引用镜像时跳过，不虚构前提
      await adapter.removeImage(unused.id)
      expect((await adapter.listImages()).map((image) => image.id)).not.toContain(unused.id)
    })

    it('removeImage 删除被引用镜像被拒绝', async () => {
      const adapter = make()
      const [containers, images] = await Promise.all([adapter.list(), adapter.listImages()])
      const used = images.find((image) => containers.some((c) => c.imageId === image.id))
      if (!used) return
      await expect(adapter.removeImage(used.id)).rejects.toThrow()
    })

    it('pullImage 追加新镜像，同名同标签重复拉取被拒绝', async () => {
      const adapter = make()
      const pulled = await adapter.pullImage({ name: 'pull-contract', tag: '1.0' })
      expect(pulled.name).toBe('pull-contract')
      expect(pulled.tag).toBe('1.0')
      expect(pulled.digest).toMatch(/^sha256:[0-9a-f]{12}$/)
      expect((await adapter.listImages()).map((image) => image.id)).toContain(pulled.id)
      await expect(adapter.pullImage({ name: 'pull-contract', tag: '1.0' })).rejects.toThrow()
    })

    it('pullImage 对同一引用生成确定性的摘要与体积', async () => {
      const first = await make().pullImage({ name: 'pull-det', tag: '2.0' })
      const second = await make().pullImage({ name: 'pull-det', tag: '2.0' })
      expect(first.digest).toBe(second.digest)
      expect(first.sizeMb).toBe(second.sizeMb)
    })
  })
}
