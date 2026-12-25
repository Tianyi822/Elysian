import { useEffect, useMemo, useState } from 'react'
import type { HostUser } from '@elysian/contracts'
import * as Tooltip from '@radix-ui/react-tooltip'
import { Badge } from '../../components/easyui/Badge'
import { TOOLTIP_CONTENT_CLASS } from '../../components/tooltipStyles'
import { HOST_USER_ACCOUNT_TYPE_LABELS, HOST_USER_LOGIN_METHOD_LABELS, HOST_USER_STATUS_LABELS } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { isDockerRuntime } from '../../utils/isDockerRuntime'
import { IconButton } from '../../components/IconButton'
import { StatusTag } from '../../components/StatusTag'
import { ErrorState, LoadingState } from '../../components/states/StateViews'
import { StaleDataBanner } from '../../components/states/StaleDataBanner'
import { DemoBadge } from '../../components/DemoBadge'
import { RefreshButton } from '../../components/RefreshState'
import { Lock, Pencil, Trash2 } from '../../components/icons'
import { DataTable } from '../../components/DataTable'
import { TableBatchActions } from '../../components/TableBatchActions'
import { TableCreateButton } from '../../components/TableCreateButton'
import { useUsersStore } from '../../stores/usersStore'
import { HostUserRemoveDialog } from './HostUserRemoveDialog'
import { filterHostUsers, normalizeUserSearch } from './hostUserSearch'
import { Button } from '../../components/Button'
import { deferredView } from '../../components/deferredView'

const HostUserDialog = deferredView(() => import('./securityEditors').then(m => m.HostUserDialog))

/**
 * 用户管理面板：工具栏加主机账号表格，没有卡片标题——工具行第一眼就说明这一页是干什么的。
 * 权限与分组沿用 Linux 的模型——主组与用户名同名，管理员组用一个标记表达，不另造枚举分组。
 * root 不在这里，它的登录策略在 SSH 管理页签的 Root 设置里。
 * 账号类型及只读权限由服务端提供，演示数据沿用相同的交互规则。
 */
export function UsersPanel() {
  const gateway = useGateway()
  const status = useUsersStore((s) => s.status)
  const errorMessage = useUsersStore((s) => s.errorMessage)
  const operationError = useUsersStore((s) => s.operationError)
  const users = useUsersStore((s) => s.users)
  const search = useUsersStore((s) => s.search)
  const syncing = useUsersStore((s) => s.syncing)
  const dialogUser = useUsersStore((s) => s.dialogUser)
  const setSearch = useUsersStore((s) => s.setSearch)
  const openCreate = useUsersStore((s) => s.openCreate)
  const syncFromSystem = useUsersStore((s) => s.syncFromSystem)
  const load = useUsersStore((s) => s.load)
  const [selected, setSelected] = useState<(string | number)[]>([])
  const removeUser = useUsersStore(s => s.removeUser)
  const removingUserIds = useUsersStore(s => s.removingUserIds)
  const filtered = useMemo(() => filterHostUsers(search, users), [search, users])

  useEffect(() => {
    void load(gateway)
  }, [gateway, load])

  if (status === 'loading' || status === 'idle') {
    return <LoadingState label="正在加载主机账号…" />
  }

  if (status === 'error') {
    return (
      <ErrorState
        title="账号数据加载失败"
        description={errorMessage}
        onRetry={() => void load(gateway)}
      />
    )
  }

  return (
    <div>
      {errorMessage ? <StaleDataBanner className="mb-3" error={errorMessage} onRetry={() => void load(gateway)} /> : null}
      {operationError ? <div role="alert" className="mb-4 flex flex-wrap items-center gap-3 rounded-lg border border-danger/40 p-3 text-xs text-danger"><p className="min-w-0 flex-1">{operationError}</p><Button variant="outline" type="button" className="rounded border border-line px-3 py-1.5 text-fg" onClick={() => void load(gateway)}>重新读取状态</Button></div> : null}
      {!isDockerRuntime() ? (
        <div className="mb-4 panel-surface px-4 py-3">
          <DemoBadge />
        </div>
      ) : null}
      <DataTable rows={filtered} ariaLabel="主机账号表" query={search} onQueryChange={setSearch}
        className="dt-toolbar-inline-actions"
        toolbar={<div role="group" aria-label="用户操作" className="flex shrink-0 items-center gap-2">
          <TableCreateButton label="创建用户" onPress={() => openCreate()} />
          <RefreshButton className="dt-toolbar-control-icon"
            onPress={() => void syncFromSystem(gateway)} busy={syncing}
            label={syncing ? '正在从系统同步账号' : '从系统同步账号'} />
        </div>}
        filterMode="external" searchPlaceholder="搜索用户名、UID、类型或备注" busy={syncing}
        emptyState={normalizeUserSearch(search) ? <>
          <p className="text-sm font-medium text-fg">没有匹配的用户</p>
          <Button type="button" size="sm" variant="outline" onClick={() => setSearch('')}>清除搜索</Button>
        </> : <p className="text-sm font-medium text-fg">暂无可显示的主机账号</p>}
        isRowSelectable={user => !user.readOnly}
        getRowId={user => user.id} getRowLabel={user => user.name} selected={selected} onSelectionChange={setSelected}
        columns={[
          { key: 'name', header: '用户名', primary: true, accessor: user => user.name, width: '24%', cell: user => (
            <div className="flex min-w-0 flex-col items-start gap-1">
              <div className="flex max-w-full flex-wrap items-center gap-1.5">
                <span className="min-w-0 [overflow-wrap:anywhere]">{user.name}</span>
                <Badge tone={user.accountType === 'conflict' ? 'warning' : 'neutral'} animateChanges={false} className="h-5 px-2">
                  {HOST_USER_ACCOUNT_TYPE_LABELS[user.accountType]}
                </Badge>
              </div>
              <span className="text-xs font-normal tabular-nums text-fg-muted">UID {user.uid}</span>
            </div>
          ) },
          { key: 'group', header: '权限组', accessor: user => user.name, width: '18%', cell: user => <span className="inline-flex max-w-full flex-wrap items-center gap-1.5"><span>{user.name}</span>{user.isAdmin ? <StatusTag label="管理员" tone="warning" /> : null}</span> },
          { key: 'login', header: '登录方式', accessor: user => HOST_USER_LOGIN_METHOD_LABELS[user.loginMethod], width: '16%' },
          { key: 'status', header: '状态', accessor: user => HOST_USER_STATUS_LABELS[user.status], width: '10%', cell: user => <StatusTag label={HOST_USER_STATUS_LABELS[user.status]} tone={user.status === 'active' ? 'success' : 'neutral'} /> },
          { key: 'note', header: '备注', accessor: user => user.note, width: '20%', cell: user => <span title={user.note || undefined}>{user.note || '—'}</span> },
          { key: 'actions', header: '操作', sortable: false, width: '12%', cell: user => <UserActions user={user} /> },
        ]}
        bulkActions={ids => <TableBatchActions selectedRows={users.filter(user => !user.readOnly && ids.includes(user.id))}
          getRowId={user => user.id} getRowLabel={user => user.name} disabled={syncing}
          onSucceeded={ids => setSelected(current => current.filter(id => !ids.includes(id)))}
          actions={[{ key: 'remove', label: '删除', danger: true,
            description: isDockerRuntime() ? '真实执行 userdel（不带 -r）：主目录与文件保留，主组移除，授权 SSH 密钥失效；以账号身份运行的任务需另行处理。最后一个管理员仍受系统保护。' : '从演示数据集移除账号及其主组，以它授权的 SSH 密钥失效；不会触碰真实系统账号。',
            eligible: user => removingUserIds.includes(user.id) ? '账号正在删除' : user.name === 'root' ? 'Root 账号受保护' : undefined,
            execute: rows => removeUser(gateway, rows[0]!.id),
          }]} />}
      />
      {dialogUser !== undefined ? <HostUserDialog closeLoading={useUsersStore.getState().closeDialog} /> : null}
      <HostUserRemoveDialog />
    </div>
  )
}

function UserActions({ user }: { user: HostUser }) {
  const openEdit = useUsersStore(s => s.openEdit)
  const openRemove = useUsersStore(s => s.openRemove)
  const removing = useUsersStore(s => s.removingUserIds.includes(user.id))
  if (user.readOnly) {
    return <Tooltip.Root>
      <Tooltip.Trigger asChild>
        <span role="img" tabIndex={0} aria-label={`${user.name} 只读，${user.readOnlyReason}`}
          className="inline-flex items-center gap-1 whitespace-nowrap rounded-sm text-xs text-fg-muted focus-visible:outline focus-visible:outline-2">
          <Lock size={14} aria-hidden />只读
        </span>
      </Tooltip.Trigger>
      <Tooltip.Portal>
        <Tooltip.Content sideOffset={6} className={`${TOOLTIP_CONTENT_CLASS} max-w-64`}>
          {user.readOnlyReason}
          <Tooltip.Arrow className="fill-surface-raised" />
        </Tooltip.Content>
      </Tooltip.Portal>
    </Tooltip.Root>
  }
  return <div className="flex items-center gap-1">
    <IconButton label={`修改 ${user.name}`} variant="ghost" disabled={removing} onPress={() => openEdit(user)}><Pencil aria-hidden size={14} /></IconButton>
    <IconButton label={`删除 ${user.name}`} variant="ghost" tone="danger-hover" disabled={removing} onPress={() => openRemove(user)}><Trash2 aria-hidden size={14} /></IconButton>
  </div>
}
