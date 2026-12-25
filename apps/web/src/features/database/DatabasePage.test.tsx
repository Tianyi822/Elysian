import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import type { DatabaseContainerInstance, DatabaseInstance } from '@elysian/contracts'
import type { ElysianGateway } from '../../contracts/adapters'
import { createMockGateway } from '../../adapters/mock/gateway'
import { useContainersStore } from '../../stores/containersStore'
import { useDatabaseStore } from '../../stores/databaseStore'
import { useMessageStore } from '../../stores/messageStore'
import { useSessionStore } from '../../stores/sessionStore'
import { advancePoll } from '../../test/agentTestUtils'
import { createTaskReader } from './DatabaseLogicalTasks'
import { renderApp } from '../../test/renderApp'

/**
 * 数据库页在容器引擎与 SQLite 文件之间切换。
 * 服务端列表响应的内联基准行：容器行主键是容器 ID，凭据只给状态与用户名，明文只在 reveal 时读取。
 */
const MARIADB_ROW: DatabaseContainerInstance = {
  id: 'ctr-mariadb-primary',
  engine: 'MariaDB',
  name: 'mariadb-primary',
  version: '10.11.8',
  status: 'running',
  image: 'mariadb:10.11.8',
  containerId: 'ctr-mariadb-primary',
  source: 'managed',
  versionTag: '10.11.8',
  ports: [{ containerPort: 3306, hostPort: 13306, protocol: 'tcp', hostIp: '127.0.0.1' }],
  networks: ['elysian-db-local'],
  volumeName: 'elysian-db-0f0e0d0c0b0a09080706050403020100',
  address: { host: '127.0.0.1', port: 13306 },
  credentialUsername: 'root',
  credentialsVerified: true,
  memory: { usedGb: 1.5, totalGb: 4 },
  needsAttention: false,
  updatedAt: '2026-09-12T08:00:00.000Z',
  databases: [{ id: 'logical-inventory', kind: 'database', name: 'inventory', users: ['inventory_user'], state: 'active', createdAt: '' }],
}

const MYSQL_ROW: DatabaseContainerInstance = {
  id: 'ctr-mysql-orders',
  engine: 'MySQL',
  name: 'mysql-orders',
  version: '8.4.2',
  status: 'stopped',
  image: 'mysql:8.4.2',
  containerId: 'ctr-mysql-orders',
  source: 'adopted',
  versionTag: '8.4.2',
  ports: [{ containerPort: 3306, hostPort: 13307, protocol: 'tcp', hostIp: '0.0.0.0' }],
  networks: ['elysian-db-shared'],
  credentialUsername: 'root',
  credentialsVerified: true,
  needsAttention: false,
  updatedAt: '2026-09-12T08:00:00.000Z',
  databases: [{ id: 'logical-orders', kind: 'database', name: 'orders', users: ['orders_user'], state: 'active', createdAt: '' }],
}

const REDIS_ROW: DatabaseContainerInstance = {
  // 外部容器（如 Agent 容器工具创建）：未登记，凭据状态恒为未核验，不摆复制与删除入口。
  id: 'ctr-redis-agent',
  engine: 'Redis',
  name: 'redis-agent',
  version: '7.4',
  status: 'running',
  image: 'redis:7.4',
  containerId: 'ctr-redis-agent',
  ports: [{ containerPort: 6379, protocol: 'tcp' }],
  networks: ['bridge'],
  credentialsVerified: false,
  needsAttention: false,
  updatedAt: '2026-09-12T08:00:00.000Z',
}

const ATTENTION_ROW: DatabaseContainerInstance = {
  id: 'ctr-mariadb-broken',
  engine: 'MariaDB',
  name: 'mariadb-broken',
  version: '10.11.8',
  status: 'stopped',
  image: 'mariadb:10.11.8',
  containerId: 'ctr-mariadb-broken',
  source: 'managed',
  versionTag: '10.11.8',
  ports: [],
  networks: ['elysian-db-local'],
  volumeName: 'elysian-db-11112222333344445555666677778888',
  credentialsVerified: true,
  needsAttention: true,
  updatedAt: '2026-09-12T08:00:00.000Z',
}

const NOTES_FILE: DatabaseInstance = {
  id: 'sqlite-notes',
  engine: 'SQLite',
  name: 'elysian-notes',
  version: '3.46.1',
  status: 'running',
  source: 'managed',
  filePath: '/root/.Elysian/data/sqlite/elysian-notes.db',
  fileSizeMb: 4.2,
  tableCount: 3,
  lastWrittenAt: '2026-09-11T15:20:00.000Z',
  updatedAt: '2026-09-12T08:00:00.000Z',
}

const PENDING_FILE: DatabaseInstance = {
  id: 'sqlite-orders',
  engine: 'SQLite',
  name: 'orders-import',
  version: '3.46.1',
  status: 'warning',
  source: 'managed',
  filePath: '/root/.Elysian/data/sqlite/orders-import.db',
  fileSizeMb: 1.5,
  needsAttention: true,
  updatedAt: '2026-09-12T08:00:00.000Z',
}

const CONTAINER_FIXTURES = [MARIADB_ROW, MYSQL_ROW, REDIS_ROW, ATTENTION_ROW]
const SQLITE_FIXTURES = [NOTES_FILE, PENDING_FILE]

beforeEach(() => {
  useDatabaseStore.setState({
    tab: 'MariaDB',
    status: 'idle',
    sqliteStatus: 'idle',
    databases: [],
    sqliteFiles: [],
    errorMessage: undefined,
    sqliteErrorMessage: undefined,
    createOpen: false,
    createKind: 'file',
    creating: false,
    removingContainerIds: [],
    removingSqliteIds: [],
  })
  useContainersStore.setState(useContainersStore.getInitialState(), true)
})

/**
 * 数据库域在测试里用自建 fake（gateway 已固定走 http adapter，jsdom 下 fetch 不可达）：
 * fake 像真实服务端一样持有行集——create 落行、删除删行、list 返回当前行集，
 * 因此界面每次 refresh 都以 fake 的状态为准；容器事实仍取 base 的 mock 容器数据集。
 */
function pageGateway(overrides: Partial<ElysianGateway['databases']> = {}): {
  gateway: ElysianGateway
  base: ElysianGateway
  containerRows: DatabaseContainerInstance[]
  sqliteRows: DatabaseInstance[]
} {
  const base = createMockGateway({ eventIntervalMs: 60_000, eventStream: 'memory' })
  const containerRows: DatabaseContainerInstance[] = CONTAINER_FIXTURES.map((row) => structuredClone(row))
  const sqliteRows: DatabaseInstance[] = SQLITE_FIXTURES.map((row) => structuredClone(row))
  const databases: ElysianGateway['databases'] = {
    ...base.databases,
    async listLogicalTasks() { return [] },
    async list() {
      return containerRows.map((row) => structuredClone(row))
    },
    async listSqlite() {
      return sqliteRows.map((row) => structuredClone(row))
    },
    async create(input, _onProgress) {
      if (input.kind === 'file') {
        const created: DatabaseInstance = {
          id: `sqlite-${input.name}`,
          engine: 'SQLite',
          name: input.name,
          version: '3.46.1',
          status: 'running',
          source: 'managed',
          // 真实链路里路径与大小由服务端决定（randomUUID 命名 + stat 实测），客户端不报送。
          filePath: `/root/.Elysian/data/sqlite/${input.name}.db`,
          fileSizeMb: input.origin === 'uploaded' ? 2 : 0,
          tableCount: 0,
          updatedAt: '2026-09-12T08:00:00.000Z',
        }
        sqliteRows.push(created)
        return { instance: structuredClone(created), firewallPort: null }
      }
      const created: DatabaseContainerInstance = {
        id: `ctr-${input.containerName}`,
        engine: input.engine,
        name: input.containerName,
        version: input.versionTag,
        status: 'running',
        image: `${input.engine.toLowerCase()}:${input.versionTag}`,
        containerId: `ctr-${input.containerName}`,
        source: 'managed',
        versionTag: input.versionTag,
        ports: input.accessScope === 'any-host' && input.hostPort
          ? [{ containerPort: input.engine === 'Redis' ? 6379 : 3306, hostPort: input.hostPort, protocol: 'tcp', hostIp: '0.0.0.0' }]
          : [],
        networks: [input.accessScope === 'container-network' ? 'elysian-db-shared' : 'elysian-db-local'],
        volumeName: 'elysian-db-0f0e0d0c0b0a09080706050403020100',
        address: input.accessScope === 'any-host' && input.hostPort ? { host: '127.0.0.1', port: input.hostPort } : undefined,
        credentialUsername: input.engine === 'Redis' ? 'default' : 'root',
        credentialsVerified: true,
        needsAttention: false,
        updatedAt: '2026-09-12T08:00:00.000Z',
      }
      containerRows.push(created)
      return { instance: structuredClone(created), firewallPort: null }
    },
    async removeSqlite(fileId) {
      const index = sqliteRows.findIndex((row) => row.id === fileId)
      if (index >= 0) sqliteRows.splice(index, 1)
    },
    async adopt(containerId, credentials) {
      const row = containerRows.find((item) => item.id === containerId)
      if (!row) throw new Error('数据库容器已不存在')
      row.source = 'adopted'
      row.credentialUsername = credentials.username
      row.credentialsVerified = true
      return structuredClone(row)
    },
    async releaseAdoption(containerId) {
      const row = containerRows.find((item) => item.id === containerId)
      if (row) {
        row.source = undefined
        row.credentialUsername = undefined
        row.credentialsVerified = false
      }
    },
    async removeContainer(containerId) {
      const index = containerRows.findIndex((row) => row.id === containerId)
      if (index >= 0) containerRows.splice(index, 1)
    },
    async reveal(containerId) {
      const row = containerRows.find((item) => item.id === containerId)
      if (!row?.credentialsVerified) throw new Error('该容器没有已核验的管理员凭据')
      return { username: row.credentialUsername ?? 'root', password: 'real-secret-1' }
    },
    async reconcile(containerId) {
      const row = containerRows.find((item) => item.id === containerId)
      if (row) row.needsAttention = false
      return structuredClone(row!)
    },
    async reconcileSqlite(fileId) {
      const row = sqliteRows.find((item) => item.id === fileId)
      if (row) { row.needsAttention = false; row.status = 'running' }
      return structuredClone(row!)
    },
    async forget() { /* 容器行来自 Docker 清单，fake 只作记录 */ },
    async forgetSqlite(fileId) {
      const index = sqliteRows.findIndex((row) => row.id === fileId)
      if (index >= 0) sqliteRows.splice(index, 1)
    },
    async downloadSqlite(fileId) {
      if (!sqliteRows.some((row) => row.id === fileId)) throw new Error('SQLite 文件不存在')
    },
  }
  return { base, gateway: { ...base, databases: Object.assign(databases, overrides) }, containerRows, sqliteRows }
}

describe('数据库页面', () => {
  it('容器消失后仍可核实待确认的删除，核实不会再次删除', async () => {
    const task = { id: 'delete-1', instanceId: MARIADB_ROW.id, database: MARIADB_ROW.name, requestId: 'req', updatedAt: MARIADB_ROW.updatedAt, action: 'delete-instance' as const, state: 'unknown' as const }
    const reconcileLogical = vi.fn(async () => ({ ...task, state: 'succeeded' as const }))
    const { gateway } = pageGateway({
      list: async () => [{ ...MARIADB_ROW, status: 'missing', databases: undefined }],
      listLogicalTasks: async () => [task],
      reconcileLogical,
    })
    renderApp('/databases', { gateway })
    const panel = await screen.findByRole('region', { name: 'mariadb-primary 的数据库任务' })
    expect(panel).toHaveTextContent('删除实例及专属卷')
    fireEvent.click(within(panel).getByRole('button', { name: '重新核实' }))
    await waitFor(() => expect(reconcileLogical).toHaveBeenCalledWith(task.instanceId, task.id))
    expect(reconcileLogical).toHaveBeenCalledTimes(1)
  })

  it('前台每 15 秒静默刷新，后台暂停，恢复可见立即补读', async () => {
    const { gateway } = pageGateway()
    const list = vi.spyOn(gateway.databases, 'list')
    const listSqlite = vi.spyOn(gateway.databases, 'listSqlite')
    const visibility = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('visible')
    vi.useFakeTimers()
    const view = renderApp('/databases', { gateway })
    const advance = (ms: number) => act(() => advancePoll(ms))
    const setHidden = (value: boolean) => {
      visibility.mockReturnValue(value ? 'hidden' : 'visible')
      document.dispatchEvent(new Event('visibilitychange'))
    }
    try {
      await advance(0)
      const card = screen.getByRole('article', { name: 'MariaDB 数据库 inventory · mariadb-primary' })
      const refresh = screen.getByRole('button', { name: '刷新' })
      expect(list).toHaveBeenCalledTimes(1)
      expect(listSqlite).not.toHaveBeenCalled()
      await advance(14_999)
      expect(list).toHaveBeenCalledTimes(1)

      const rows = await list.mock.results[0]!.value
      let finish!: (value: typeof rows) => void
      list.mockReturnValueOnce(new Promise(resolve => { finish = resolve }))
      await advance(1)
      expect(list).toHaveBeenCalledTimes(2)
      expect(refresh).toBeEnabled()
      expect(card).toBeInTheDocument()
      fireEvent.click(refresh)
      expect(refresh).toBeDisabled()
      expect(list).toHaveBeenCalledTimes(2)
      expect(listSqlite).not.toHaveBeenCalled()
      await act(async () => { finish(rows) })
      expect(refresh).toBeEnabled()

      setHidden(true)
      await advance(30_000)
      expect(list).toHaveBeenCalledTimes(2)
      expect(listSqlite).not.toHaveBeenCalled()
      setHidden(false)
      await advance(0)
      expect(list).toHaveBeenCalledTimes(3)
      expect(listSqlite).not.toHaveBeenCalled()

      list.mockReturnValueOnce(new Promise(resolve => { finish = resolve }))
      fireEvent.click(refresh)
      expect(list).toHaveBeenCalledTimes(4)
      expect(refresh).toBeDisabled()
      await act(async () => { finish(rows) })
      expect(refresh).toBeEnabled()
      expect(card).toBeInTheDocument()
    } finally {
      view.unmount()
      visibility.mockRestore()
      vi.useRealTimers()
    }
  })

  it('只展示业务逻辑库及连接信息，不显示系统库或实例占位卡', async () => {
    renderApp('/databases', { gateway: pageGateway().gateway })
    const list = await screen.findByRole('list', { name: 'MariaDB 数据库列表' })
    const card = within(list).getByRole('article', { name: 'MariaDB 数据库 inventory · mariadb-primary' })
    expect(list).not.toHaveTextContent('系统库')
    expect(within(list).getAllByRole('article')).toHaveLength(1)
    expect(within(list).queryByRole('heading', { name: 'mysql' })).not.toBeInTheDocument()
    expect(screen.queryByRole('article', { name: 'MariaDB 数据库容器 mariadb-broken' })).not.toBeInTheDocument()
    expect(card).toHaveTextContent('运行中')
    expect(card).toHaveTextContent('127.0.0.1:13306')
    expect(card).not.toHaveTextContent('root')
    expect(within(card).getByRole('button', { name: '重设密码' })).toBeEnabled()
    expect(within(card).getByLabelText('MariaDB 图标')).toBeInTheDocument()
  })

  it('容器内存读不到时消隐为「不可用」，未登记容器标「未核验」且不给复制与删除入口', async () => {
    const user = userEvent.setup()
    renderApp('/databases', { gateway: pageGateway().gateway })
    await user.click(await within(screen.getByRole('main')).findByRole('button', { name: 'Redis' }))

    const card = await screen.findByRole('article', { name: 'Redis 数据库容器 redis-agent' })
    expect(screen.queryByRole('link', { name: '在 Docker 中管理 Redis 容器' })).not.toBeInTheDocument()
    expect(within(card).getByRole('link', { name: '查看容器' })).toHaveAttribute('href', '/docker?containerId=ctr-redis-agent')
    expect(within(card).getAllByText('不可用')).toHaveLength(2)
    expect(within(card).getByText('未核验')).toBeInTheDocument()
    expect(within(card).queryByRole('button', { name: '复制用户名' })).not.toBeInTheDocument()
    expect(within(card).queryByRole('button', { name: '复制密码' })).not.toBeInTheDocument()
    expect(within(card).queryByRole('button', { name: '删除容器及数据' })).not.toBeInTheDocument()
    expect(within(card).queryByRole('button', { name: '停止' })).not.toBeInTheDocument()
    // 外部容器没有专属卷，如实呈现。
    expect(card).toHaveTextContent('未挂载专属卷')
  })

  it('业务库展示所属实例的停止状态，通过查看容器打开管理入口', async () => {
    const user = userEvent.setup()
    renderApp('/databases', { gateway: pageGateway().gateway })
    await user.click(await within(screen.getByRole('main')).findByRole('button', { name: 'MySQL' }))

    const card = await screen.findByRole('article', { name: 'MySQL 数据库 orders · mysql-orders' })
    expect(within(card).getByText('已停止')).toBeInTheDocument()
    expect(within(card).queryByRole('button', { name: '启动' })).not.toBeInTheDocument()
    // adopted（接管）行不给删除入口：服务端只删面板创建的容器及专属卷，无 managed 登记恒 403。
    expect(within(card).queryByRole('button', { name: '删除容器及数据' })).not.toBeInTheDocument()
    expect(within(card).getByRole('link', { name: '查看容器' })).toHaveAttribute('href', '/docker?containerId=ctr-mysql-orders')
  })

  it('业务库凭据只在点击复制时按库和用户读取，卡片不出现明文', async () => {
    const user = userEvent.setup()
    const reveal = vi.fn(async () => ({ username: 'inventory_user', password: 'real-secret-1' }))
    const { gateway } = pageGateway({ reveal })
    renderApp('/databases', { gateway })

    const card = await screen.findByRole('article', { name: 'MariaDB 数据库 inventory · mariadb-primary' })
    expect(card).not.toHaveTextContent('real-secret-1')
    expect(within(card).getByRole('button', { name: '复制用户名' })).toBeEnabled()

    await user.click(within(card).getByRole('button', { name: '复制密码' }))
    await expect(navigator.clipboard.readText()).resolves.toBe('real-secret-1')
    expect(reveal).toHaveBeenCalledWith('ctr-mariadb-primary', { database: 'inventory', username: 'inventory_user' })
  })

  it('会话失效后迟到的凭据不写入剪贴板', async () => {
    const user = userEvent.setup()
    let finish!: (value: { username: string; password: string }) => void
    const result = new Promise<{ username: string; password: string }>((resolve) => { finish = resolve })
    const reveal = vi.fn(() => result)
    const { gateway } = pageGateway({ reveal })
    await navigator.clipboard.writeText('保留的文本')
    renderApp('/databases', { gateway })

    const card = await screen.findByRole('article', { name: 'MariaDB 数据库 inventory · mariadb-primary' })
    await user.click(within(card).getByRole('button', { name: '复制密码' }))
    expect(reveal).toHaveBeenCalledOnce()
    await act(async () => {
      useSessionStore.getState().expire()
      finish({ username: 'root', password: '旧会话凭据' })
    })

    await expect(navigator.clipboard.readText()).resolves.toBe('保留的文本')
  })

  it('删除容器及数据需要在 Docker 页停机后确认', async () => {
    const user = userEvent.setup()
    const { gateway, containerRows } = pageGateway()
    const remove = vi.spyOn(gateway.databases, 'removeContainer')
    const list = gateway.containers.list.bind(gateway.containers)
    vi.spyOn(gateway.containers, 'list').mockImplementation(async () => (await list()).map(row =>
      row.id === MARIADB_ROW.containerId ? { ...row, status: 'stopped' } : row))
    containerRows[0]!.status = 'stopped'
    renderApp('/docker', { gateway })
    const card = await screen.findByRole('article', { name: 'mariadb-primary' })
    const action = await within(card).findByRole('button', { name: '删除容器及数据' })
    await user.click(action)
    const confirm = screen.getByRole('dialog', { name: '删除容器「mariadb-primary」及全部数据？' })
    expect(confirm).toHaveTextContent(MARIADB_ROW.volumeName!)
    expect(confirm).toHaveTextContent(MARIADB_ROW.containerId)
    await user.click(within(confirm).getByRole('button', { name: '取消' }))
    expect(remove).not.toHaveBeenCalled()
    await user.click(action)
    await user.click(screen.getByRole('button', { name: '确认删除容器及数据' }))
    expect(remove).toHaveBeenCalledWith(MARIADB_ROW.containerId, MARIADB_ROW.volumeName)
  })

  it('删除数据库容器后等待名单回读才释放该行，期间不重复提交', async () => {
    const { gateway } = pageGateway()
    const { load, removeContainer } = useDatabaseStore.getState()
    await load(gateway)
    const id = useDatabaseStore.getState().databases.find(row => row.name === 'mariadb-primary')!.id
    let release!: () => void
    const pendingRefresh = new Promise<void>(resolve => { release = resolve })
    const originalList = gateway.databases.list.bind(gateway.databases)
    const list = vi.spyOn(gateway.databases, 'list').mockImplementationOnce(async () => {
      await pendingRefresh
      return originalList()
    })
    const remove = vi.spyOn(gateway.databases, 'removeContainer')

    const removing = removeContainer(gateway, id)
    await waitFor(() => expect(list).toHaveBeenCalledTimes(1))
    expect(useDatabaseStore.getState().removingContainerIds).toEqual([id])
    await removeContainer(gateway, id)
    expect(remove).toHaveBeenCalledExactlyOnceWith(id, MARIADB_ROW.volumeName)

    release()
    await removing
    expect(useDatabaseStore.getState().removingContainerIds).toEqual([])
    expect(useDatabaseStore.getState().databases.map(row => row.id)).not.toContain(id)
  })

  it('只有实例或系统库时显示空状态，仍可选择已有实例创建业务库', async () => {
    const user = userEvent.setup()
    const { gateway } = pageGateway({ list: async () => [{ ...MARIADB_ROW, databases: [
      { id: 'system', name: 'mysql', kind: 'database', users: ['root'], state: 'active', createdAt: '' },
    ] }, ATTENTION_ROW] })
    const reveal = vi.spyOn(gateway.databases, 'reveal')
    renderApp('/databases', { gateway })
    const title = await screen.findByText('没有 MariaDB 业务数据库')
    expect(title.closest('.panel-surface')).toBeNull()
    expect(screen.queryByRole('article')).not.toBeInTheDocument()
    expect(screen.getByText(/已有 1 个运行中的 MariaDB 容器/)).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '安装 MariaDB' })).not.toBeInTheDocument()
    expect(reveal).not.toHaveBeenCalled()
    await user.click(screen.getByRole('button', { name: '创建业务数据库' }))
    const dialog = await screen.findByRole('dialog', { name: '添加数据库' })
    expect(within(dialog).getByRole('button', { name: '所属实例：mariadb-primary' })).toHaveTextContent('mariadb-primary')
    expect(within(dialog).getByLabelText('库名')).toBeEnabled()
  })

  it('数据库卡按完整 ID 打开 Docker 容器详情', async () => {
    const user = userEvent.setup()
    const { router } = renderApp('/databases', { gateway: pageGateway().gateway })
    const card = await screen.findByRole('article', { name: 'MariaDB 数据库 inventory · mariadb-primary' })
    await user.click(within(card).getByRole('link', { name: '查看容器' }))
    expect(router.state.location.pathname).toBe('/docker')
    expect(router.state.location.search).toBe('?containerId=ctr-mariadb-primary')
    expect(await screen.findByRole('dialog', { name: 'mariadb-primary' })).toBeInTheDocument()
  })

  it('容器读取失败时可切换到 SQLite，切回自动补读后恢复容器卡片', async () => {
    const user = userEvent.setup()
    let failed = true
    const { gateway } = pageGateway({
      list: async () => {
        if (failed) throw new Error('演示数据库连接失败')
        return [structuredClone(MARIADB_ROW)]
      },
    })
    renderApp('/databases', { gateway })

    const alert = await screen.findByRole('region', { name: '数据库数据加载失败' })
    expect(alert).toHaveTextContent('演示数据库连接失败')
    await user.click(within(screen.getByRole('group', { name: '数据库类型' })).getByRole('button', { name: 'SQLite' }))
    expect(await screen.findByRole('article', { name: `SQLite 数据库 ${NOTES_FILE.name}` })).toBeInTheDocument()
    expect(screen.getByRole('button', { name: '添加 SQLite 文件' })).toBeEnabled()
    expect(alert).not.toBeInTheDocument()
    failed = false
    await user.click(within(screen.getByRole('group', { name: '数据库类型' })).getByRole('button', { name: 'MariaDB' }))
    expect(await screen.findByRole('article', { name: 'MariaDB 数据库 inventory · mariadb-primary' })).toBeInTheDocument()
  })

  it('丢失容器的专属卷从 Docker 页清理', async () => {
    const user = userEvent.setup()
    const { gateway, containerRows } = pageGateway()
    const row = { ...MARIADB_ROW, status: 'missing', credentialsVerified: false, needsAttention: true } as const
    containerRows.splice(0, containerRows.length, row)
    const list = gateway.containers.list.bind(gateway.containers)
    vi.spyOn(gateway.containers, 'list').mockImplementation(async () => (await list()).filter(item => item.id !== row.id))
    const remove = vi.spyOn(gateway.databases, 'removeContainer')
    renderApp('/databases', { gateway })
    const card = await screen.findByRole('article', { name: `MariaDB 数据库 inventory · ${row.name}` })
    expect(within(card).queryByRole('button', { name: '删除专属卷及登记' })).not.toBeInTheDocument()
    await user.click(within(card).getByRole('link', { name: '查看容器' }))
    await user.click(await screen.findByRole('button', { name: '删除专属卷及登记' }))
    await user.click(screen.getByRole('button', { name: '确认清理' }))
    expect(remove).toHaveBeenCalledWith(row.id, row.volumeName)
  })

  it('四个页签空列表时直接显示提示，不渲染卡片外框', async () => {
    const user = userEvent.setup()
    renderApp('/databases', { gateway: pageGateway({ list: async () => [], listSqlite: async () => [] }).gateway })
    const tabs = within(await screen.findByRole('group', { name: '数据库类型' }))
    for (const engine of ['MariaDB', 'MySQL', 'Redis']) {
      if (engine !== 'MariaDB') await user.click(tabs.getByRole('button', { name: engine }))
      const title = await screen.findByText(`尚未安装 ${engine}`)
      expect(title.closest('.panel-surface')).toBeNull()
    }
    expect(screen.queryByText('没有 SQLite 文件')).not.toBeInTheDocument()
    await user.click(tabs.getByRole('button', { name: 'SQLite' }))
    const title = await screen.findByText('没有 SQLite 文件')
    expect(title.closest('.panel-surface')).toBeNull()
    expect(screen.queryByText(/尚未安装/)).not.toBeInTheDocument()
  })

  it.each(['MySQL', 'MariaDB', 'Redis'] as const)('%s 没有容器时可直接打开对应引擎的安装表单', async engine => {
    const user = userEvent.setup()
    const { gateway } = pageGateway({ list: async () => [] })
    const create = vi.spyOn(gateway.databases, 'create')
    renderApp(`/databases?engine=${engine}`, { gateway })
    await screen.findByText(`尚未安装 ${engine}`)
    await user.click(screen.getByRole('button', { name: `安装 ${engine}` }))
    const dialog = await screen.findByRole('dialog', { name: `创建 ${engine} 容器` })
    expect(within(dialog).getByLabelText('镜像名称')).toHaveTextContent(engine.toLowerCase())
    expect(create).not.toHaveBeenCalled()
  })

  it('无 MySQL 容器与 MariaDB 已运行但无业务库分别显示安装和建库引导', async () => {
    const user = userEvent.setup()
    const { gateway } = pageGateway({ list: async () => [{ ...MARIADB_ROW, databases: [] }] })
    renderApp('/databases?engine=MySQL', { gateway })
    await screen.findByText('尚未安装 MySQL')
    expect(screen.getByRole('button', { name: '安装 MySQL' })).toBeEnabled()
    await user.click(within(screen.getByRole('group', { name: '数据库类型' })).getByRole('button', { name: 'MariaDB' }))
    await screen.findByText('没有 MariaDB 业务数据库')
    expect(screen.getByRole('button', { name: '创建业务数据库' })).toBeEnabled()
    expect(screen.queryByText('尚未安装 MySQL')).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '安装 MariaDB' })).not.toBeInTheDocument()
  })

  it('已有容器但未启动时引导到对应容器，不显示安装或建库动作', async () => {
    const user = userEvent.setup()
    const { gateway } = pageGateway({ list: async () => [{ ...MYSQL_ROW, databases: [] }] })
    await gateway.containers.requestAction(MYSQL_ROW.id, 'stop')
    const action = vi.spyOn(gateway.containers, 'requestAction')
    const { router } = renderApp('/databases?engine=MySQL', { gateway })
    await screen.findByText('MySQL 容器未启动')
    expect(screen.getByText(/已发现 1 个 MySQL 容器，当前均已停止/)).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '安装 MySQL' })).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '创建业务数据库' })).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '前往启动容器' }))
    expect(router.state.location.pathname).toBe('/docker')
    expect(router.state.location.search).toBe(`?containerId=${MYSQL_ROW.containerId}`)
    const detail = await screen.findByRole('dialog', { name: MYSQL_ROW.name })
    expect(action).not.toHaveBeenCalled()
    await user.click(within(detail).getByRole('button', { name: '启动容器' }))
    expect(action).toHaveBeenCalledExactlyOnceWith(MYSQL_ROW.id, 'start')
    await waitFor(() => expect(within(detail).queryByRole('button', { name: '启动容器' })).not.toBeInTheDocument())
    expect(within(detail).getByText('运行中')).toBeInTheDocument()
  })

  it('运行中未接管的 SQL 容器引导核验管理员凭据', async () => {
    const user = userEvent.setup()
    const { gateway } = pageGateway({ list: async () => [{ ...MARIADB_ROW, source: undefined, credentialsVerified: false, databases: [] }] })
    renderApp('/databases', { gateway })
    await screen.findByText('MariaDB 实例尚未接管')
    expect(screen.queryByRole('button', { name: '安装 MariaDB' })).not.toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: '接管实例' }))
    expect(screen.getByRole('dialog')).toHaveTextContent(MARIADB_ROW.name)
    expect(screen.getByLabelText('管理员密码')).toBeEnabled()
  })

  it('运行中的异常实例不会被当成可建库实例或未安装', async () => {
    const { gateway } = pageGateway({ list: async () => [{ ...ATTENTION_ROW, status: 'running' }] })
    renderApp('/databases', { gateway })
    await screen.findByText('MariaDB 实例需要处理')
    expect(screen.getByRole('button', { name: '查看容器' })).toBeEnabled()
    expect(screen.queryByRole('button', { name: '创建业务数据库' })).not.toBeInTheDocument()
    expect(screen.queryByRole('button', { name: '安装 MariaDB' })).not.toBeInTheDocument()
  })

  it('只有消失容器的登记时提示重新安装并保留核对入口', async () => {
    const { gateway } = pageGateway({ list: async () => [{ ...MARIADB_ROW, status: 'missing', databases: [] }] })
    renderApp('/databases', { gateway })
    await screen.findByText('尚未安装 MariaDB')
    expect(screen.getByText(/原 MariaDB 容器已不存在/)).toBeInTheDocument()
    expect(screen.getByRole('button', { name: '安装 MariaDB' })).toBeEnabled()
    expect(screen.getByRole('button', { name: '查看残留登记' })).toBeEnabled()
  })

  it('添加数据库向已选现有实例提交，连接失败时查询原请求', async () => {
    const user = userEvent.setup()
    const createLogical = vi.fn<ElysianGateway['databases']['createLogical']>().mockRejectedValue(new Error('连接中断'))
    const listLogicalTasks = vi.fn<ElysianGateway['databases']['listLogicalTasks']>().mockImplementation(async (id, request) =>
      request ? [{ id: 'task', instanceId: id, requestId: request, database: 'orders', state: 'running', updatedAt: '' }] : [])
    const { gateway } = pageGateway({ createLogical, listLogicalTasks })
    const create = vi.spyOn(gateway.databases, 'create')
    renderApp('/databases', { gateway })
    await screen.findByRole('list', { name: 'MariaDB 数据库列表' })
    await user.click(screen.getByRole('button', { name: '添加数据库' }))
    const dialog = await screen.findByRole('dialog', { name: '添加数据库' })
    await user.type(within(dialog).getByLabelText('库名'), 'orders')
    await user.click(within(dialog).getByRole('button', { name: '创建数据库' }))
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument())
    const [id, input] = createLogical.mock.calls[0]!
    expect(id).toBe(MARIADB_ROW.containerId)
    expect(input).toMatchObject({ database: 'orders', requestId: expect.stringMatching(/^[a-f0-9]{64}$/) })
    expect(listLogicalTasks).toHaveBeenCalledWith(id, input.requestId)
    expect(create).not.toHaveBeenCalled()
  })

  it('添加与刷新在页头，SQLite 文件只在自己的页签显示', async () => {
    const user = userEvent.setup()
    const downloadSqlite = vi.fn()
    const { gateway } = pageGateway({ downloadSqlite })
    renderApp('/databases', { gateway })
    await screen.findByRole('list', { name: 'MariaDB 数据库列表' })
    const containers = screen.getByRole('region', { name: '数据库' })
    const header = within(screen.getByRole('region', { name: '数据库页头' }))
    const refresh = header.getByRole('button', { name: '刷新' })
    expect(refresh.compareDocumentPosition(header.getByRole('button', { name: '添加数据库' })) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
    expect(within(containers).queryByRole('button', { name: '刷新' })).not.toBeInTheDocument()
    expect(within(containers).queryByRole('heading', { name: 'MariaDB 数据库容器' })).not.toBeInTheDocument()
    expect(screen.queryByRole('region', { name: 'SQLite 文件' })).not.toBeInTheDocument()

    await user.click(within(screen.getByRole('group', { name: '数据库类型' })).getByRole('button', { name: 'SQLite' }))
    const section = await screen.findByRole('region', { name: 'SQLite 文件' })
    expect(screen.queryByRole('region', { name: '数据库' })).not.toBeInTheDocument()
    const notes = await within(section).findByRole('article', { name: 'SQLite 数据库 elysian-notes' })
    expect(header.getByRole('button', { name: '添加 SQLite 文件' })).toBeEnabled()
    expect(header.getByRole('button', { name: '刷新' })).toBe(refresh)
    expect(notes).toHaveTextContent('数据库文件')
    expect(notes).toHaveTextContent('/root/.Elysian/data/sqlite/elysian-notes.db')
    expect(notes).toHaveTextContent('4.2 MB')
    expect(notes).toHaveTextContent('3')
    expect(within(notes).getByRole('button', { name: '下载快照' })).toBeInTheDocument()

    await user.click(within(notes).getByRole('button', { name: '下载快照' }))
    expect(downloadSqlite).toHaveBeenCalledWith('sqlite-notes')
    expect(useMessageStore.getState().messages).toContainEqual(expect.objectContaining({ tone: 'success', message: '已发起数据库 elysian-notes 的快照下载' }))
  })

  it('SQLite 手动刷新只读文件数据，保留现有卡片并显示忙碌状态', async () => {
    const user = userEvent.setup()
    const { gateway } = pageGateway()
    const list = vi.spyOn(gateway.databases, 'list')
    const listSqlite = vi.spyOn(gateway.databases, 'listSqlite')
    useDatabaseStore.setState({ tab: 'SQLite' })
    renderApp('/databases', { gateway })
    const notes = await screen.findByRole('article', { name: 'SQLite 数据库 elysian-notes' })
    const rows = await listSqlite.mock.results[0]!.value
    let finish!: (value: typeof rows) => void
    listSqlite.mockReturnValueOnce(new Promise(resolve => { finish = resolve }))

    const refresh = screen.getByRole('button', { name: '刷新' })
    await user.click(refresh)
    expect(refresh).toBeDisabled()
    expect(notes).toBeInTheDocument()
    expect(list).not.toHaveBeenCalled()
    expect(listSqlite).toHaveBeenCalledTimes(2)

    await act(async () => { finish(rows) })
    expect(refresh).toBeEnabled()
  })

  it('pending 行按三值状态渲染「需要处理」覆盖标签，并可核对与清理', async () => {
    const user = userEvent.setup()
    const { gateway } = pageGateway()
    useDatabaseStore.setState({ tab: 'SQLite' })
    renderApp('/databases', { gateway })

    const section = await screen.findByRole('region', { name: 'SQLite 文件' })
    const pending = await within(section).findByRole('article', { name: 'SQLite 数据库 orders-import' })
    expect(within(pending).getByText('需要处理')).toBeInTheDocument()
    expect(within(pending).queryByRole('button', { name: '下载快照' })).not.toBeInTheDocument()

    await user.click(within(pending).getByRole('button', { name: '重新核对' }))
    await waitFor(() => expect(within(pending).queryByRole('button', { name: '重新核对' })).not.toBeInTheDocument())
    expect(within(pending).getByRole('button', { name: '下载快照' })).toBeInTheDocument()
  })

  it('添加 SQLite：表单没有账号与容器，拖拽文件后按文件名建库并入列', async () => {
    const user = userEvent.setup()
    const { gateway } = pageGateway()
    useDatabaseStore.setState({ tab: 'SQLite' })
    renderApp('/databases', { gateway })
    await screen.findByRole('list', { name: 'SQLite 文件列表' })

    await user.click(screen.getByRole('button', { name: /添加 SQLite 文件/ }))
    const dialog = await screen.findByRole('dialog', { name: '添加 SQLite 数据库' })
    expect(within(dialog).queryByLabelText('用户名')).not.toBeInTheDocument()
    expect(within(dialog).queryByLabelText('密码')).not.toBeInTheDocument()
    expect(within(dialog).getByText('管理目录：~/.Elysian/data/sqlite（文件名由服务端生成）')).toBeInTheDocument()

    const dropped = new File([new Uint8Array(2 * 1024 * 1024)], 'orders-backup.db', {
      type: 'application/vnd.sqlite3',
    })
    fireEvent.drop(within(dialog).getByText('把 SQLite 数据库文件拖到这里'), {
      dataTransfer: { files: [dropped] },
    })

    expect(await within(dialog).findByText('orders-backup.db')).toBeInTheDocument()
    expect(within(dialog).getByLabelText(/数据库名/)).toHaveValue('orders-backup')

    await user.click(within(dialog).getByRole('button', { name: '上传并创建' }))

    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument())
    const created = await screen.findByRole('article', { name: 'SQLite 数据库 orders-backup' })
    expect(created).toHaveTextContent('/root/.Elysian/data/sqlite/orders-backup.db')
    expect(created).toHaveTextContent('2.0 MB')
  })

  it('删除 SQLite 文件需要确认：确认后文件卡消失', async () => {
    const user = userEvent.setup()
    const { gateway } = pageGateway()
    useDatabaseStore.setState({ tab: 'SQLite' })
    renderApp('/databases', { gateway })
    const section = await screen.findByRole('region', { name: 'SQLite 文件' })
    const card = await within(section).findByRole('article', { name: 'SQLite 数据库 elysian-notes' })

    await user.click(within(card).getByRole('button', { name: '删除文件' }))
    const confirm = await screen.findByRole('dialog', { name: '确认删除 SQLite 文件「elysian-notes」？' })
    expect(confirm).toHaveTextContent('将永久删除面板管理目录中的实际 SQLite 数据库文件。')
    await user.click(within(confirm).getByRole('button', { name: '确认删除' }))

    await waitFor(() =>
      expect(screen.queryByRole('article', { name: 'SQLite 数据库 elysian-notes' })).not.toBeInTheDocument(),
    )
    await waitFor(() => expect(useMessageStore.getState().messages).toContainEqual(expect.objectContaining({ tone: 'success', message: 'SQLite 文件 elysian-notes 已删除' })))
  })

  it('点击文件路径行把路径复制到剪贴板，并给出已复制反馈', async () => {
    const user = userEvent.setup()
    const { gateway } = pageGateway()
    useDatabaseStore.setState({ tab: 'SQLite' })
    renderApp('/databases', { gateway })

    const section = await screen.findByRole('region', { name: 'SQLite 文件' })
    const card = await within(section).findByRole('article', { name: 'SQLite 数据库 elysian-notes' })
    const row = within(card).getByRole('button', { name: /复制数据库文件路径/ })

    await user.click(row)

    await expect(navigator.clipboard.readText()).resolves.toBe(
      '/root/.Elysian/data/sqlite/elysian-notes.db',
    )
    expect(await within(card).findByText('已复制')).toBeInTheDocument()
    expect(useMessageStore.getState().messages[0]).toMatchObject({
      tone: 'success',
      message: '已复制文件路径',
    })
  })
})

it('实例任务最多四路并发，跳过已取消的排队项，并在读取失败后交还名额', async () => {
  const read = createTaskReader()
  const signal = new AbortController().signal
  const cancelled = new AbortController()
  const skipped = vi.fn()
  const next = vi.fn(async () => 'next')
  let release!: () => void
  const gate = new Promise<void>(resolve => { release = resolve })
  const running = Array.from({ length: 4 }, (_, i) => read(signal, async () => {
    await gate
    if (i === 0) throw new Error('读取失败')
  }))
  const aborted = read(cancelled.signal, skipped)
  const queued = read(signal, next)
  cancelled.abort()
  await expect(aborted).rejects.toMatchObject({ name: 'AbortError' })
  expect(next).not.toHaveBeenCalled()
  release()
  const results = await Promise.allSettled(running)
  expect(results[0]?.status).toBe('rejected')
  await expect(queued).resolves.toBe('next')
  expect(skipped).not.toHaveBeenCalled()
})
