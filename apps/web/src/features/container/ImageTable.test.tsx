import { render, screen, within } from '@testing-library/react'
import * as Tooltip from '@radix-ui/react-tooltip'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import type { ContainerImage } from '@elysian/contracts'
import { GatewayProvider } from '../../adapters/GatewayProvider'
import { createMockGateway } from '../../adapters/mock/gateway'
import { ImageTable } from './ImageTable'
import { useContainersStore } from '../../stores/containersStore'

vi.mock('../../utils/isDockerRuntime', () => ({
  isDockerRuntime: vi.fn(() => false),
}))

import { isDockerRuntime } from '../../utils/isDockerRuntime'

const SAMPLE_IMAGE: ContainerImage = {
  id: 'img-sample',
  name: 'myapp',
  tag: '1.0',
  digest: 'sha256:sample',
  sizeMb: 12,
  pulledAt: '2026-09-12T08:00:00.000Z',
  otherTags: ['myapp:latest', 'repo/myapp:1.0'],
}

beforeEach(() => {
  vi.mocked(isDockerRuntime).mockReturnValue(false)
  useContainersStore.setState({ pullingImage: undefined, imagePullError: undefined })
})

function renderTable(images: ContainerImage[] = []) {
  return render(<Tooltip.Provider delayDuration={0}>
    <GatewayProvider gateway={createMockGateway({ eventStream: 'memory' })}>
      <ImageTable images={images} containers={[]} />
    </GatewayProvider>
  </Tooltip.Provider>)
}

describe('ImageTable 引用与拉取状态', () => {

  it('名称隐藏仓库域名，聚焦可查看完整组织引用并用 Escape 关闭', async () => {
    const user = userEvent.setup()
    renderTable([{ ...SAMPLE_IMAGE, name: 'dockerproxy.net/team/app' }])
    const label = screen.getByRole('button', { name: '查看镜像引用 team/app:1.0' })
    expect(label).toHaveTextContent('team/app:1.0')
    expect(label).not.toHaveTextContent('dockerproxy.net')
    for (let i = 0; i < 15 && document.activeElement !== label; i++) await user.tab()
    const detail = await screen.findByRole('dialog', { name: '完整镜像引用' })
    expect(detail).toHaveTextContent('dockerproxy.net/team/app:1.0')
    await user.keyboard('{Escape}')
    expect(screen.queryByRole('dialog', { name: '完整镜像引用' })).not.toBeInTheDocument()
  })

  it('进度与停止按钮不随表格滚走，触屏轻点可查看所选源', async () => {
    const user = userEvent.setup()
    useContainersStore.setState({ pullingImage: {
      name: 'redis', tag: 'latest', registry: 'https://dockerproxy.net',
      progress: { phase: 'preparing', message: '正在等待 Docker 返回镜像拉取进度' },
    } })
    renderTable()
    const table = screen.getByRole('table', { name: '镜像列表' })
    const stop = screen.getByRole('button', { name: '停止拉取' })
    expect(table).not.toContainElement(stop)
    expect(screen.getByText('正在等待 Docker 返回镜像拉取进度')).toBeInTheDocument()
    const label = screen.getByRole('button', { name: '查看镜像引用 redis:latest' })
    await user.pointer([{ keys: '[TouchA>]', target: label }, { keys: '[/TouchA]' }])
    const detail = await screen.findByRole('dialog', { name: '完整镜像引用' })
    expect(detail).toHaveTextContent('dockerproxy.net/library/redis:latest')
    expect(detail).toHaveTextContent('https://dockerproxy.net')
  })

  it('失败后保留真实原因，镜像名称保持简短', () => {
    useContainersStore.setState({ imagePullError: {
      name: 'redis', tag: 'latest', registry: 'https://dockerproxy.net', message: '仓库拒绝访问',
    } })
    renderTable()
    const alert = screen.getByRole('alert')
    expect(alert).toHaveTextContent('仓库拒绝访问')
    expect(alert).not.toHaveTextContent('dockerproxy.net')
  })
})

describe('ImageTable 删除确认', () => {
  it('表体最小宽度与表头、行共用操作列轨道，图标有具体镜像名称', async () => {
    const user = userEvent.setup()
    renderTable([SAMPLE_IMAGE])
    const table = screen.getByRole('table', { name: '镜像列表' })
    const [header, row] = within(table).getAllByRole('row')
    const tracks = '44px minmax(240px,2fr) 110px 130px 120px var(--image-table-action-track)'
    expect(table.style.minWidth).toBe('calc(644px + var(--image-table-action-track))')
    expect(header?.style.gridTemplateColumns).toBe(tracks)
    expect(row?.style.gridTemplateColumns).toBe(tracks)

    const button = within(table).getByRole('button', { name: '删除 myapp:1.0' })
    expect(button.querySelector('svg')).toHaveAttribute('aria-hidden', 'true')
    await user.hover(button)
    expect(await screen.findByRole('tooltip')).toHaveTextContent('删除 myapp:1.0')
  })

  it('Docker 运行时说明真实后果并列出全部标签', async () => {
    vi.mocked(isDockerRuntime).mockReturnValue(true)
    const user = userEvent.setup()
    renderTable([SAMPLE_IMAGE])
    await user.click(screen.getByRole('button', { name: '删除 myapp:1.0' }))
    const dialog = await screen.findByRole('dialog', { name: /确认删除镜像/ })
    expect(dialog.textContent).toContain('将移除该镜像的全部标签')
    expect(dialog.textContent).toContain('正在使用它的容器会阻止删除')
    expect(within(dialog).getByText('myapp:1.0')).toBeInTheDocument()
    expect(within(dialog).getByText('myapp:latest')).toBeInTheDocument()
    expect(within(dialog).getByText('repo/myapp:1.0')).toBeInTheDocument()
  })

  it('长镜像名称与标签在删除确认中允许任意位置换行，不超出弹窗', async () => {
    vi.mocked(isDockerRuntime).mockReturnValue(true)
    const user = userEvent.setup()
    const name = `bash@sha256:${'a'.repeat(64)}`
    renderTable([{ ...SAMPLE_IMAGE, name, tag: 'latest', otherTags: [`${name}:${'b'.repeat(64)}`] }])
    await user.click(screen.getByRole('button', { name: `删除 ${name}:latest` }))
    const dialog = await screen.findByRole('dialog', { name: /确认删除镜像/ })
    expect(within(dialog).getByRole('heading', { name: new RegExp(name) })).toHaveClass('wrap-anywhere')
    expect(within(dialog).getByText(`${name}:${'b'.repeat(64)}`)).toBeInTheDocument()
    expect(dialog.querySelector('ul')).toHaveClass('wrap-anywhere')
  })

  it('mock 运行时保留演示数据集说明', async () => {
    const user = userEvent.setup()
    renderTable([SAMPLE_IMAGE])
    await user.click(screen.getByRole('button', { name: '删除 myapp:1.0' }))
    const dialog = await screen.findByRole('dialog', { name: /确认删除镜像/ })
    expect(dialog.textContent).toContain('演示数据集')
    expect(dialog.textContent).not.toContain('将移除该镜像的全部标签')
  })
})
