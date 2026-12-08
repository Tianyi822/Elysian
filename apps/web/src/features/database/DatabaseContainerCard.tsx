import { DATABASE_CONTAINER_STATUS_LABELS, type DatabaseContainerInstance, type DatabaseContainerStatus, type DatabaseLogicalDatabase, type DatabasePortMapping } from '@elysian/contracts'
import { Cable, KeyRound, MemoryStick } from '../../components/icons'
import { useRef, useState } from 'react'
import { Link } from 'react-router'
import { useGateway } from '../../adapters/GatewayProvider'
import { Button } from '../../components/Button'
import { ConfirmDialog } from '../../components/ConfirmDialog'
import { useClipboardCopy } from '../../components/CopyButton'
import { formatDateTime } from '../../components/format'
import { StatusTag, type StatusTone } from '../../components/StatusTag'
import { useFeedbackMessage } from '../../components/useFeedbackMessage'
import { useDatabaseStore } from '../../stores/databaseStore'
import { useMessageStore } from '../../stores/messageStore'
import { captureAuthGeneration } from '../../utils/authGeneration'
import { messageOf } from '../../utils/errorMessage'
import { DatabaseAdoptDialog } from './DatabaseAdoptDialog'
import { DatabaseMark, FileStat } from './databaseCardParts'

const CONTAINER_STATUS_TONE: Record<DatabaseContainerStatus, StatusTone> = {
  running: 'success',
  stopped: 'danger',
  missing: 'warning',
}

const SQL_SYSTEM_DATABASES = new Set(['mysql', 'sys', 'information_schema', 'performance_schema'])

/** 数据库容器卡：连接地址、端口、网络、卷、凭据状态与容器内存全部来自 Docker 事实。 */
export function DatabaseContainerCard({
  row,
  database,
  refreshing = false,
}: {
  row: DatabaseContainerInstance
  database?: DatabaseLogicalDatabase
  refreshing?: boolean
}) {
  const gateway = useGateway()
  const redis = row.engine === 'Redis'
  const [adopting, setAdopting] = useState(false)
  const [confirmRelease, setConfirmRelease] = useState(false)
  const [confirmDelete, setConfirmDelete] = useState(false)
  const [actionError, setActionError] = useState('')
  const [sqlAction, setSQLAction] = useState<'reset-password' | 'delete-database' | null>(null)
  const [passwordBlocked, setPasswordBlocked] = useState(false)
  const credentialRevision = useRef(0)
  const sqlBusy = useRef(false)
  useFeedbackMessage(actionError)
  const { copy: copyCredential } = useClipboardCopy()
  const pendingSQL = row.sqlMaintenance
  const ownPending = pendingSQL && pendingSQL.logicalId === database?.id ? pendingSQL : undefined
  const credentialsBusy = sqlAction !== null || ownPending !== undefined

  const performAction = async (action: () => Promise<unknown>, message: string) => {
    const auth = captureAuthGeneration()
    setActionError('')
    try {
      await action()
      if (auth !== captureAuthGeneration()) return
      useMessageStore.getState().notify({ tone: 'success', message })
      await useDatabaseStore.getState().refreshAfterMutation(gateway, 'container')
    } catch (error) {
      if (auth === captureAuthGeneration()) setActionError(messageOf(error, '数据库操作失败'))
    }
  }

  const revealAndCopy = async (field: 'username' | 'password') => {
    const auth = captureAuthGeneration()
    if (sqlBusy.current || credentialsBusy || (field === 'password' && passwordBlocked)) return
    const revision = credentialRevision.current
    try {
      const secret = await gateway.databases.reveal(row.id)
      if (auth !== captureAuthGeneration() || revision !== credentialRevision.current) return
      await copyCredential(secret[field], field === 'username' ? '管理员用户名' : '管理员密码')
      if (auth === captureAuthGeneration()) setActionError('')
    } catch (error) {
      if (auth === captureAuthGeneration()) setActionError(messageOf(error, '读取管理员凭据失败'))
    }
  }

  // 逻辑库用户的凭据按「库 + 用户」读取：与管理员凭据分开登记，不能拿管理员密码顶替。
  const copyLogicalCredential = async (database: string, username: string, field: 'username' | 'password') => {
    const auth = captureAuthGeneration()
    if (sqlBusy.current || credentialsBusy || (field === 'password' && passwordBlocked)) return
    const revision = credentialRevision.current
    try {
      const secret = await gateway.databases.reveal(row.id, { database, username })
      if (auth !== captureAuthGeneration() || revision !== credentialRevision.current) return
      const label = field === 'username' ? '用户名' : '密码'
      await copyCredential(secret[field], redis ? `${database} 的用户 ${username} 的${label}` : ` ${database} 的${label}`)
      if (auth === captureAuthGeneration()) setActionError('')
    } catch (error) {
      if (auth === captureAuthGeneration()) setActionError(`读取数据库用户凭据失败：${messageOf(error, '未知原因')}`)
    }
  }

  // 接管只对未登记但凭据未知的运行中容器开放；已接管的可解除；受管实例两者都不需要。
  const canAdopt = !database && row.source === undefined && !row.credentialsVerified && row.status === 'running'
  const canRelease = !database && row.source === 'adopted' && row.status !== 'missing'
  const releaseAdoption = async () => {
    const auth = captureAuthGeneration()
    setActionError('')
    try {
      await gateway.databases.releaseAdoption(row.id)
      if (auth !== captureAuthGeneration()) return
      useMessageStore.getState().notify({ tone: 'success', message: `已解除接管容器 ${row.name}，容器与数据未改动` })
      await useDatabaseStore.getState().refreshAfterMutation(gateway, 'container')
    } catch (error) {
      if (auth === captureAuthGeneration()) setActionError(messageOf(error, '解除接管失败'))
    }
  }

  const address = row.address ? `${row.address.host}:${row.address.port}` : undefined
  const missing = row.status === 'missing'
  const admin = !database && row.credentialsVerified && !row.needsAttention && !missing
  const system = !redis && admin
  const name = database?.name ?? (system ? 'mysql' : row.name)
  const accounts = redis ? row.databases ?? [] : []
  const logicalActive = database?.kind === 'database' && database.state === 'active'
  const protectedLogical = database && (SQL_SYSTEM_DATABASES.has(database.name.toLowerCase()) ||
    database.users.some(user => user.toLowerCase() === 'root' || user === row.credentialUsername))
  const managedLogical = logicalActive && !protectedLogical && database.users.length === 1
  const canManageSQL = row.status === 'running' && row.credentialsVerified && !row.needsAttention && !sqlAction && (!pendingSQL || Boolean(ownPending))
  const canReset = canManageSQL && (system || managedLogical) && ownPending?.action !== 'delete-database'
  const canDelete = canManageSQL && managedLogical && ownPending?.action !== 'reset-password'
  const canCopyPassword = !credentialsBusy && !passwordBlocked
  const containerLink = `/docker?containerId=${encodeURIComponent(row.containerId)}`

  const manageSQL = async (action: 'reset-password' | 'delete-database') => {
    if (sqlBusy.current || (action === 'reset-password' ? !canReset : !canDelete)) return
    sqlBusy.current = true
    credentialRevision.current += 1
    const auth = captureAuthGeneration()
    setSQLAction(action)
    setActionError('')
    if (action === 'reset-password') setPasswordBlocked(true)
    try {
      if (action === 'delete-database' && database) await gateway.databases.removeLogical(row.id, database.id)
      else await gateway.databases.resetPassword(row.id, database?.id)
      if (auth !== captureAuthGeneration()) return
      if (action === 'reset-password') setPasswordBlocked(false)
      useMessageStore.getState().notify({ tone: 'success', message: action === 'reset-password' ? '数据库密码已重设并核验' : `数据库 ${name} 已删除` })
    } catch (error) {
      if (auth === captureAuthGeneration()) setActionError(messageOf(error, '数据库操作尚未确认，请重试'))
    } finally {
      if (auth === captureAuthGeneration()) {
        await useDatabaseStore.getState().refreshAfterMutation(gateway, 'container')
        if (auth === captureAuthGeneration()) setSQLAction(null)
      }
      sqlBusy.current = false
    }
  }

  return (
    <article
      aria-label={database || system ? `${row.engine} 数据库 ${name} · ${row.name}` : `${row.engine} 数据库容器 ${row.name}`}
      aria-busy={refreshing}
      className="@container flex h-full flex-col gap-3 panel-surface p-4 md:p-5"
    >
      {/* 头部是两行网格：图标跨两行；第一行容器名对状态标签，第二行版本对更新时间——左右同行同基线。 */}
      <div className="grid grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-x-3 gap-y-1">
        <div className="row-span-2 flex items-center">
          <DatabaseMark engine={row.engine} />
        </div>
        <h3 className="text-sm font-semibold wrap-anywhere">{name}</h3>
        <StatusTag label={database?.state === 'pending' ? '待确认' : DATABASE_CONTAINER_STATUS_LABELS[row.status]} tone={database?.state === 'pending' ? 'warning' : CONTAINER_STATUS_TONE[row.status]} />
        <p className={redis ? 'truncate text-xs text-fg-muted' : 'col-span-2 text-xs text-fg-muted wrap-anywhere'}>
          {row.engine} · {row.version}{system ? ' · 系统库' : ''}
        </p>
        {redis && <time dateTime={row.updatedAt} className="whitespace-nowrap text-xs text-fg-subtle">
          更新于 {formatDateTime(row.updatedAt)}
        </time>}
      </div>
      {missing ? (
        <p className="text-xs text-warning">容器已从 Docker 移除。前往 Docker 页查看待清理项。</p>
      ) : (
        <>
          <dl className="space-y-1 text-sm">
            <div className="flex items-start gap-2"><dt className="shrink-0 text-fg-muted">所属实例</dt><dd className="min-w-0 wrap-anywhere">{row.name}</dd></div>
            {!redis && <div className="flex items-start gap-2"><dt className="shrink-0 text-fg-muted">连接地址</dt><dd className="min-w-0 font-mono wrap-anywhere">{address ?? '不可用'}</dd></div>}
          </dl>
          {redis && <>
          <p className="text-xs text-fg-muted wrap-anywhere">镜像 <code>{row.image}</code></p>
          {/* 指标格随卡片实际宽度分栏：三列布局下卡片窄、指标竖排，宽卡才三格横排（容器查询而非视口断点）。 */}
          <div className="grid grid-cols-1 gap-2.5 @lg:grid-cols-3">
            <FileStat icon={<Cable aria-hidden size={14} />} label="连接地址" value={address ?? '不可用'} />
            <FileStat icon={<MemoryStick aria-hidden size={14} />} label="容器内存" value={row.memory ? `${(row.memory.usedGb * 1024).toFixed(1)} MB` : '不可用'} />
            <FileStat
              icon={<KeyRound aria-hidden size={14} />}
              label="管理员凭据"
              value={row.credentialsVerified ? row.credentialUsername || '已核验' : '未核验'}
            />
          </div>
          {/* 端口、网络与卷直接取 Docker inspect 事实；每行单值截断，完整内容放 title。 */}
          <dl className="space-y-1 text-xs">
            <div className="flex min-w-0 gap-2">
              <dt className="shrink-0 text-fg-subtle">端口</dt>
              <dd className="min-w-0 flex-1 truncate font-mono text-fg" title={formatPorts(row.ports)}>
                {formatPorts(row.ports)}
              </dd>
            </div>
            <div className="flex min-w-0 gap-2">
              <dt className="shrink-0 text-fg-subtle">网络</dt>
              <dd className="min-w-0 flex-1 truncate text-fg" title={row.networks.join('、')}>
                {row.networks.join('、') || '—'}
              </dd>
            </div>
            <div className="flex min-w-0 gap-2">
              <dt className="shrink-0 text-fg-subtle">卷</dt>
              <dd className="min-w-0 flex-1 truncate font-mono text-fg" title={row.volumeName ?? ''}>
                {row.volumeName ?? '未挂载专属卷'}
              </dd>
            </div>
          </dl>
          </>}
          {accounts.length > 0 && <ul aria-label="ACL 用户" className="space-y-2 border-t border-line pt-3">
            {accounts.map((account) => <li key={account.id} className="space-y-1">
              {redis && <div className="flex flex-wrap items-center gap-2 text-xs">
                <code className="wrap-anywhere">{account.name}</code>
                {account.keyPrefix && <span className="text-fg-muted wrap-anywhere">前缀 {account.keyPrefix}</span>}
                {account.state === 'pending' && <StatusTag label="待确认" tone="warning" />}
              </div>}
              {account.users.map((username) => <div key={username} className="flex flex-wrap items-center gap-2 text-xs">
                <code className="min-w-0 text-fg-muted wrap-anywhere">{username}</code>
                <Button variant="outline" type="button" size="sm" disabled={account.state !== 'active'} onClick={() => void copyLogicalCredential(account.name, username, 'username')}>复制用户名</Button>
                <Button variant="outline" type="button" size="sm" disabled={account.state !== 'active'} onClick={() => void copyLogicalCredential(account.name, username, 'password')}>复制密码</Button>
              </div>)}
            </li>)}
          </ul>}
          {!database && row.needsAttention ? <div className="rounded-lg border border-warning/40 p-2 text-xs text-warning"><p>容器尚未核对完成。请在 Docker 页检查容器后重新核对。</p><div className="mt-2 flex gap-2"><Button variant="outline" type="button" onClick={() => void performAction(() => gateway.databases.reconcile(row.id), `数据库容器 ${row.name} 已重新核对`)} className="rounded border border-line px-2 py-1">重新核对</Button></div></div> : null}
        </>
      )}
      {ownPending && <p role="status" className="text-xs text-warning">{ownPending.action === 'reset-password' ? '密码重设尚未核实' : '数据库删除尚未核实'}。可重试原操作。</p>}
      {actionError && <p role="alert" className="text-xs text-danger wrap-anywhere">{actionError}</p>}

      <div className={`mt-auto gap-2 border-t border-line pt-3 ${redis ? 'flex flex-wrap items-center' : 'grid @min-[31rem]:flex @min-[31rem]:items-center @min-[31rem]:justify-between'}`}>
        {(admin || (!redis && database)) && <div className="flex flex-wrap items-center gap-2">
          {admin && <>
            <Button variant="outline" type="button" size="sm" disabled={credentialsBusy} onClick={() => void revealAndCopy('username')}>复制用户名</Button>
            <Button variant="outline" type="button" size="sm" disabled={!canCopyPassword} onClick={() => void revealAndCopy('password')}>复制密码</Button>
          </>}
          {!redis && database?.users.map((username, index) => <div key={username} className="flex flex-wrap items-center gap-2">
            <Button variant="outline" type="button" size="sm" aria-label={database.users.length > 1 ? `复制用户名（账号 ${index + 1}）` : undefined} disabled={!logicalActive || credentialsBusy} onClick={() => void copyLogicalCredential(database.name, username, 'username')}>复制用户名</Button>
            <Button variant="outline" type="button" size="sm" aria-label={database.users.length > 1 ? `复制密码（账号 ${index + 1}）` : undefined} disabled={!logicalActive || !canCopyPassword} onClick={() => void copyLogicalCredential(database.name, username, 'password')}>复制密码</Button>
          </div>)}
          {!redis && <Button variant="outline" type="button" size="sm" disabled={!canReset} isLoading={sqlAction === 'reset-password'} onClick={() => void manageSQL('reset-password')}>重设密码</Button>}
        </div>}
        <div className={redis ? 'ml-auto flex flex-wrap items-center gap-2' : 'flex min-h-8 flex-wrap items-center gap-2 @min-[31rem]:ml-auto @min-[31rem]:shrink-0'}>
          {!redis && database && !protectedLogical && <Button variant="destructive" type="button" size="sm" disabled={!canDelete} isLoading={sqlAction === 'delete-database'} onClick={() => setConfirmDelete(true)}>删除数据库</Button>}
          {canAdopt ? <Button variant="outline" type="button" onClick={() => setAdopting(true)} title="填写容器里的管理员凭据并核验后接管，Agent 才能复用它建库" className="rounded border border-line px-2 py-1.5 text-xs">接管</Button> : null}
          {canRelease ? <Button variant="outline" type="button" onClick={() => setConfirmRelease(true)} title="只解除面板登记，容器与数据保持原样" className="rounded border border-line px-2 py-1.5 text-xs">解除接管</Button> : null}
          <Link to={containerLink} className="ml-auto rounded-md px-2 py-1.5 text-xs text-accent-fg underline-offset-4 hover:underline focus-visible:outline-2 focus-visible:outline-focus">在 Docker 中查看</Link>
        </div>
      </div>
      {confirmDelete && <ConfirmDialog title={`删除数据库「${name}」？`} danger describe confirmLabel="确认删除数据库" busy={!canDelete}
        description={<p className="mt-2 text-sm text-fg-muted wrap-anywhere">将永久删除 {row.name} 中的 {name}、库内数据及该库的专属账号。</p>}
        onClose={() => setConfirmDelete(false)} onConfirm={() => { setConfirmDelete(false); void manageSQL('delete-database') }} />}
      {adopting ? <DatabaseAdoptDialog containerId={row.id} name={row.name} engine={row.engine} onClose={() => setAdopting(false)} /> : null}
      {confirmRelease ? (
        <ConfirmDialog
          title="解除接管？"
          description={<p className="mt-2 text-xs text-fg-muted">将删除面板对该容器的登记与凭据，容器与数据保持原样。Agent 之后不能再复用它建库，需要时可在数据库页重新接管。</p>}
          confirmLabel="确认解除接管"
          cancelClassName="rounded border border-line px-3 py-1.5 text-xs"
          onClose={() => setConfirmRelease(false)}
          onConfirm={() => { setConfirmRelease(false); void releaseAdoption() }}
        />
      ) : null}
    </article>
  )
}

/** 端口映射列表：宿主 IP + 宿主端口 → 容器端口/协议，全部缺省时只报容器端口。 */
function formatPorts(ports: readonly DatabasePortMapping[]): string {
  if (ports.length === 0) return '未发布端口'
  return ports.map((port) => {
    const host = port.hostPort === undefined
      ? undefined
      : port.hostIp ? `${port.hostIp}:${port.hostPort}` : `${port.hostPort}`
    return host ? `${host}→${port.containerPort}/${port.protocol}` : `${port.containerPort}/${port.protocol}`
  }).join('、')
}
