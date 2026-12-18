import { act, render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import type { DatabaseContainerInstance } from '@elysian/contracts'
import { GatewayProvider } from '../../adapters/GatewayProvider'
import { createMockGateway } from '../../adapters/mock/gateway'
import type { ElysianGateway } from '../../contracts/adapters'
import { useMessageStore } from '../../stores/messageStore'
import { DatabaseContainerCard } from './DatabaseContainerCard'
import { MemoryRouter } from 'react-router'
import { projectDatabaseCards } from './projectDatabaseCard'

/**
 * 数据库卡片的逻辑库区：Agent 在实例里建的库与专属用户在这里列出，
 * 密码不随列表下发，只在用户点击复制时按「库 + 用户」读取。
 */
const ROW: DatabaseContainerInstance = {
  id: 'ctr-mysql-primary',
  engine: 'MySQL',
  name: 'mysql-primary',
  version: '8.0.36',
  status: 'running',
  image: 'mysql:8.0',
  containerId: 'ctr-mysql-primary',
  source: 'managed',
  versionTag: '8.0',
  ports: [{ containerPort: 3306, hostPort: 13306, protocol: 'tcp', hostIp: '127.0.0.1' }],
  networks: ['elysian-db-local'],
  address: { host: '127.0.0.1', port: 13306 },
  credentialUsername: 'root',
  credentialsVerified: true,
  needsAttention: false,
  updatedAt: '2026-09-12T08:00:00.000Z',
  resourceTier: 'small',
  databases: [
    { id: 'logical-shop', kind: 'database', name: 'shop', users: ['shop_user'], state: 'active', createdAt: '2026-11-26T08:00:00.000Z' },
    { id: 'logical-orders', kind: 'database', name: 'orders', users: ['orders_user', 'reporter'], state: 'pending', createdAt: '2026-11-26T09:00:00.000Z' },
  ],
}

function renderCard(
  row: DatabaseContainerInstance,
  reveal: ElysianGateway['databases']['reveal'],
  actions: Partial<Pick<ElysianGateway['databases'], 'removeLogical' | 'resetPassword'>> = {},
) {
  const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
  const gateway: ElysianGateway = { ...base, databases: { ...base.databases, list: async () => [row], reveal, ...actions } }
  render(
    <GatewayProvider gateway={gateway}>
      <MemoryRouter>
        <ul>
          {projectDatabaseCards([row]).map(card => <li key={card.key}><DatabaseContainerCard row={card.row} database={card.database} /></li>)}
        </ul>
      </MemoryRouter>
    </GatewayProvider>,
  )
}

beforeEach(() => {
  useMessageStore.setState(useMessageStore.getInitialState(), true)
})

describe('数据库卡片的逻辑库区', () => {
  it('只展示业务逻辑库及其凭据动作，不显示系统占位卡或用户名', () => {
    renderCard(ROW, vi.fn())
    expect(screen.queryByRole('article', { name: 'MySQL 数据库 mysql · mysql-primary' })).not.toBeInTheDocument()
    expect(screen.getAllByRole('article')).toHaveLength(2)
    const shop = screen.getByRole('article', { name: 'MySQL 数据库 shop · mysql-primary' })
    expect(screen.queryByText('系统库')).not.toBeInTheDocument()
    expect(shop).not.toHaveTextContent('root')
    expect(shop).not.toHaveTextContent('shop_user')
    for (const label of ['复制用户名', '复制密码', '重设密码']) {
      expect(within(shop).getByRole('button', { name: label })).toBeEnabled()
    }
    expect(within(shop).getByRole('button', { name: '删除数据库' })).toBeEnabled()
    expect(within(shop).queryByText('待确认')).not.toBeInTheDocument()
    const orders = screen.getByRole('article', { name: 'MySQL 数据库 orders · mysql-primary' })
    expect(orders).not.toHaveTextContent(/orders_user|reporter/)
    expect(within(orders).getByText('待确认')).toBeInTheDocument()
    expect(orders.textContent).not.toMatch(/password|密码值/)
    expect(within(orders).getAllByRole('button', { name: /复制密码/ }).every(button => button.hasAttribute('disabled'))).toBe(true)
  })

  it('每张卡片提供带容器图标的查看入口，保留完整容器定位链接', () => {
    renderCard({ ...ROW, containerId: 'container/full id' }, vi.fn())
    for (const card of screen.getAllByRole('article')) {
      const link = within(card).getByRole('link', { name: '查看容器' })
      expect(link).toHaveTextContent('查看容器')
      expect(link).toHaveAttribute('href', '/docker?containerId=container%2Ffull%20id')
      expect(link.querySelector('svg')).toHaveAttribute('aria-hidden', 'true')
      expect(link).toHaveClass('h-8', 'border', 'border-control-line')
      expect(link).not.toHaveClass('ml-auto', 'text-accent-fg')
    }
  })

  it('直接重设密码，失败时继续禁止复制，重试核验成功才开放复制', async () => {
    const user = userEvent.setup()
    let rejectReset!: (error: Error) => void
    let finishReveal!: (result: { username: string; password: string }) => void
    const resetPassword = vi.fn<ElysianGateway['databases']['resetPassword']>()
      .mockImplementationOnce(() => new Promise((_, reject) => { rejectReset = reject }))
      .mockResolvedValueOnce(undefined)
    const reveal = vi.fn<ElysianGateway['databases']['reveal']>()
      .mockImplementationOnce(() => new Promise((resolve) => { finishReveal = resolve }))
      .mockResolvedValueOnce({ username: 'shop_user', password: 'new-password' })
    await navigator.clipboard.writeText('保留的文本')
    renderCard(ROW, reveal, { resetPassword })
    const shop = within(screen.getByRole('article', { name: 'MySQL 数据库 shop · mysql-primary' }))
    const copy = shop.getByRole('button', { name: '复制密码' })
    const reset = shop.getByRole('button', { name: '重设密码' })

    await user.click(copy)
    await user.click(reset)
    expect(resetPassword).toHaveBeenCalledExactlyOnceWith(ROW.id, 'logical-shop')
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
    expect(copy).toBeDisabled()
    await act(async () => { finishReveal({ username: 'shop_user', password: 'stale-password' }) })
    await expect(navigator.clipboard.readText()).resolves.toBe('保留的文本')
    await act(async () => { rejectReset(new Error('重设结果尚未核实')) })
    expect(shop.getByRole('alert')).toHaveTextContent('重设结果尚未核实')
    expect(copy).toBeDisabled()
    await user.click(copy)
    expect(reveal).toHaveBeenCalledOnce()

    await user.click(reset)
    await waitFor(() => expect(copy).toBeEnabled())
    await user.click(copy)
    await expect(navigator.clipboard.readText()).resolves.toBe('new-password')
  })

  it('恢复业务库待核实的重设状态，其他库仍可读取自己的凭据', () => {
    const active = { ...ROW, databases: ROW.databases!.map(database => ({ ...database, state: 'active' as const })) }
    renderCard({ ...active, sqlMaintenance: { action: 'reset-password', logicalId: 'logical-shop' } }, vi.fn())
    const shop = within(screen.getByRole('article', { name: 'MySQL 数据库 shop · mysql-primary' }))
    const orders = within(screen.getByRole('article', { name: 'MySQL 数据库 orders · mysql-primary' }))
    expect(shop.getByText(/密码重设尚未核实/)).toBeInTheDocument()
    expect(shop.getByRole('button', { name: '复制密码' })).toBeDisabled()
    expect(shop.getByRole('button', { name: '重设密码' })).toBeEnabled()
    expect(orders.getByRole('button', { name: '复制密码（账号 1）' })).toBeEnabled()
    expect(orders.getByRole('button', { name: '删除数据库' })).toBeDisabled()
  })

  it('只删除确认的业务库登记目标', async () => {
    const user = userEvent.setup()
    const removeLogical = vi.fn(async () => {})
    renderCard(ROW, vi.fn(), { removeLogical })
    const shop = within(screen.getByRole('article', { name: 'MySQL 数据库 shop · mysql-primary' }))
    const remove = shop.getByRole('button', { name: '删除数据库' })
    await user.click(remove)
    const dialog = screen.getByRole('dialog', { name: '删除数据库「shop」？' })
    expect(dialog).toHaveAccessibleDescription(/mysql-primary.*shop.*专属账号/)
    await user.click(within(dialog).getByRole('button', { name: '取消' }))
    expect(removeLogical).not.toHaveBeenCalled()
    await user.click(remove)
    await user.click(screen.getByRole('button', { name: '确认删除数据库' }))
    expect(removeLogical).toHaveBeenCalledExactlyOnceWith(ROW.id, 'logical-shop')
  })

  it('复制逻辑库用户的密码时按库与用户读取凭据，不读管理员凭据', async () => {
    const user = userEvent.setup()
    const reveal = vi.fn(async () => ({ username: 'shop_user', password: 'user-secret-value' }))
    renderCard(ROW, reveal)
    const shop = screen.getByRole('article', { name: 'MySQL 数据库 shop · mysql-primary' })
    await user.click(within(shop).getByRole('button', { name: '复制密码' }))
    await waitFor(() => expect(reveal).toHaveBeenCalledWith('ctr-mysql-primary', { database: 'shop', username: 'shop_user' }))
    expect(await navigator.clipboard.readText()).toBe('user-secret-value')
    // 密码只进剪贴板，不上屏。
    expect(screen.queryByText('user-secret-value')).not.toBeInTheDocument()
  })

  it('复制逻辑库用户的用户名', async () => {
    const user = userEvent.setup()
    const reveal = vi.fn(async () => ({ username: 'shop_user', password: 'x' }))
    renderCard(ROW, reveal)
    const orders = screen.getByRole('article', { name: 'MySQL 数据库 shop · mysql-primary' })
    const [usernameButton] = within(orders).getAllByRole('button', { name: '复制用户名' })
    if (!usernameButton) throw new Error('缺少复制用户名按钮')
    await user.click(usernameButton)
    await waitFor(() => expect(reveal).toHaveBeenCalledWith('ctr-mysql-primary', { database: 'shop', username: 'shop_user' }))
    expect(await navigator.clipboard.readText()).toBe('shop_user')
  })

  it('读取凭据失败时在卡片内说明原因，不写入剪贴板', async () => {
    const user = userEvent.setup()
    await navigator.clipboard.writeText('保留的文本')
    renderCard(ROW, vi.fn(async () => { throw new Error('数据库不存在') }))
    const shop = screen.getByRole('article', { name: 'MySQL 数据库 shop · mysql-primary' })
    await user.click(within(shop).getByRole('button', { name: '复制密码' }))
    await waitFor(() => {
      expect(useMessageStore.getState().messages.some((item) => item.message.includes('读取数据库用户凭据失败'))).toBe(true)
    })
    expect(await navigator.clipboard.readText()).toBe('保留的文本')
  })

  it('实例里没有登记的数据库时不显示该区', () => {
    const bare = { ...ROW, databases: undefined, resourceTier: undefined }
    renderCard(bare, vi.fn())
    expect(screen.queryByRole('article')).not.toBeInTheDocument()
    expect(screen.queryByRole('heading', { name: 'mysql' })).not.toBeInTheDocument()
  })
})
