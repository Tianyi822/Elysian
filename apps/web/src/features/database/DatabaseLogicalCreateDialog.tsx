import * as Dialog from '@radix-ui/react-dialog'
import { useRef, useState } from 'react'
import { Link } from 'react-router'
import type { DatabaseContainerInstance } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { Button } from '../../components/Button'
import { DialogSurface } from '../../components/DialogSurface'
import { DIALOG_FORM_FIELD_CLASS, DIALOG_FORM_LABEL_CLASS } from '../../components/formControl'
import { SelectDropdown } from '../../components/SelectDropdown'
import { useDatabaseStore } from '../../stores/databaseStore'
import { captureAuthGeneration } from '../../utils/authGeneration'
import { messageOf } from '../../utils/errorMessage'
import { canCreateLogicalDatabase } from './projectDatabaseCard'

const DATABASE = /^[A-Za-z][A-Za-z0-9_]{0,63}$/
const USERNAME = /^[A-Za-z][A-Za-z0-9_]{0,31}$/

export function DatabaseLogicalCreateDialog({ instances, onClose, onAccepted }: {
  instances: readonly DatabaseContainerInstance[]; onClose(): void; onAccepted(): void
}) {
  const gateway = useGateway()
  const eligible = instances.filter(canCreateLogicalDatabase)
  const existing = instances.filter(row => row.status !== 'missing')
  const stopped = existing.length > 0 && existing.every(row => row.status === 'stopped')
  const containerTarget = existing.find(row => row.status === 'running') ?? existing[0]
  const [target, setTarget] = useState(() => eligible.length === 1 ? eligible[0]!.id : '')
  const [database, setDatabase] = useState('')
  const [username, setUsername] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState('')
  const pending = useRef<{ signature: string; requestId: string } | undefined>(undefined)
  const selected = eligible.find(row => row.id === target)

  const submit = async () => {
    if (!selected || busy) return
    const name = database.trim()
    const user = username.trim()
    if (!DATABASE.test(name) || (user && !USERNAME.test(user))) {
      setError('库名和用户名须以英文字母开头，且只使用字母、数字和下划线。')
      return
    }
    const signature = JSON.stringify([selected.id, name, user])
    if (pending.current?.signature !== signature) {
      const bytes = crypto.getRandomValues(new Uint8Array(32))
      pending.current = { signature, requestId: Array.from(bytes, byte => byte.toString(16).padStart(2, '0')).join('') }
    }
    const { requestId } = pending.current
    const auth = captureAuthGeneration()
    setBusy(true)
    setError('')
    try {
      try {
        await gateway.databases.createLogical(selected.id, { database: name, username: user || undefined, requestId })
      } catch (cause) {
        if (auth !== captureAuthGeneration()) return
        const matched = await gateway.databases.listLogicalTasks(selected.id, requestId).catch(() => [])
        if (!matched.some(task => task.requestId === requestId && task.instanceId === selected.id)) throw cause
      }
      if (auth !== captureAuthGeneration()) return
      void useDatabaseStore.getState().refreshAfterMutation(gateway, 'container')
      onAccepted()
    } catch (cause) {
      if (auth === captureAuthGeneration()) setError(messageOf(cause, '未能确认建库请求，请保留原参数重试。'))
    } finally {
      if (auth === captureAuthGeneration()) setBusy(false)
    }
  }

  return <Dialog.Root open onOpenChange={open => { if (!open && !busy) onClose() }}>
    <DialogSurface aria-describedby={undefined}>
      <Dialog.Title className="text-base font-semibold">添加数据库</Dialog.Title>
      {eligible.length === 0 ? <div className="mt-4 space-y-3 text-sm">
        <p className="text-fg-muted">{stopped ? '已有数据库容器尚未启动。请先启动实例，再创建业务数据库。' : '需要一个正在运行且凭据已核验的实例。请先核验管理员凭据、接管已有实例或处理实例异常。'}</p>
        <Link to={containerTarget ? `/docker?containerId=${encodeURIComponent(containerTarget.containerId)}` : '/docker?view=containers'} className="inline-block rounded-md text-accent-fg underline underline-offset-4">{stopped ? '前往启动容器' : '查看实例容器'}</Link>
      </div> : <form className="mt-4 space-y-4" onSubmit={event => { event.preventDefault(); void submit() }}>
        <div>
          <label htmlFor="logical-instance" className={DIALOG_FORM_LABEL_CLASS}>所属实例</label>
          <SelectDropdown id="logical-instance" ariaLabel="所属实例" fullWidth disabled={busy} value={selected?.id}
            fallbackLabel="选择实例" items={eligible.map(row => ({ value: row.id, label: row.name, description: `${row.engine} ${row.version}` }))} onSelect={setTarget} />
        </div>
        <div>
          <label htmlFor="logical-database" className={DIALOG_FORM_LABEL_CLASS}>库名</label>
          <input id="logical-database" className={DIALOG_FORM_FIELD_CLASS} required maxLength={64} autoComplete="off" disabled={busy} value={database} onChange={event => setDatabase(event.target.value)} />
        </div>
        <div>
          <label htmlFor="logical-username" className={DIALOG_FORM_LABEL_CLASS}>专属用户名（可选）</label>
          <input id="logical-username" className={DIALOG_FORM_FIELD_CLASS} maxLength={32} autoComplete="off" disabled={busy} value={username} onChange={event => setUsername(event.target.value)} />
          <p className="mt-1 text-xs text-fg-muted">服务端生成密码，专属用户仅可访问此库。创建完成后可在库卡片复制凭据。</p>
        </div>
        {error && <p role="alert" className="text-sm text-danger wrap-anywhere">{error}</p>}
        <div className="flex flex-wrap justify-end gap-2">
          <Button variant="outline" type="button" disabled={busy} onClick={onClose}>取消</Button>
          <Button type="submit" isLoading={busy} disabled={!selected || !database.trim()}>创建数据库</Button>
        </div>
      </form>}
      {eligible.length === 0 && <Button variant="outline" type="button" className="mt-4" onClick={onClose}>关闭</Button>}
    </DialogSurface>
  </Dialog.Root>
}
