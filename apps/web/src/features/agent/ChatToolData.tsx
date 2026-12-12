import { useId, type ReactNode } from 'react'
import { DATABASE_CONTAINER_STATUS_LABELS, type RuntimeCall, type RuntimeJSONValue } from '@elysian/contracts'
import { isJsonArray, isJsonFields, JsonFieldList, JsonFieldRows, readStructuredOutput, type JsonField } from '../../components/JsonFields'
import { ToolParameterFields } from '../../components/ToolParameterFields'

const databaseResultLabels = new Map([
  ['name', '实例名称'], ['engine', '数据库引擎'], ['version', '版本'], ['status', '实例状态'],
  ['resourceTier', '资源档位'], ['address', '连接地址'], ['id', '实例 ID'], ['ownership', '实例归属'],
  ['official', '官方镜像'], ['reusable', '可复用'], ['adoptable', '可接管'], ['databases', '逻辑库'],
  ['reason', '说明'], ['credentialsNote', '凭据获取'], ['firewallPort', '防火墙'],
])
const databaseResultValues: Readonly<Record<string, Readonly<Record<string, string>>>> = {
  status: DATABASE_CONTAINER_STATUS_LABELS,
  resourceTier: { small: '小型', medium: '中型', large: '大型' },
  ownership: { managed: '面板管理', adopted: '已接管', unmanaged: '未接管' },
}
const firewallResultLabels = new Map([['opened', '已放行'], ['skipped', '未新增规则'], ['failed', '放行失败']])
const databaseDeletionLabels = new Map([
  ['instanceId', '实例 ID'], ['database', '逻辑库名'], ['logicalId', '逻辑库登记 ID'], ['volume', '数据卷'],
])
const databaseReceiptTools = new Set(['database_instance_create', 'database_provision', 'database_instance_delete', 'database_logical_delete'])
const invalidReceipt = '回执格式无法识别。'

const object = (value: JsonField | undefined) => isJsonFields(value) && !isJsonArray(value) ? value : undefined
const databaseReceipt = (value: JsonField | undefined) => object(typeof value === 'string' ? readStructuredOutput(value) : value)

function databaseInstanceResult(data: JsonField) {
  const task = object(data)
  const receipt = databaseReceipt(task?.result) ?? task
  const instance = object(receipt?.instance)
  if (!receipt || !instance) return
  const fields: [string, JsonField][] = []
  if (receipt.action !== undefined) fields.push(['操作', receipt.action === 'create' ? '创建数据库实例' : receipt.action])
  for (const [key, label] of databaseResultLabels) {
    const raw = Object.hasOwn(instance, key) ? instance[key] : receipt[key]
    if (raw === undefined) continue
    const labels = databaseResultValues[key]
    const value = typeof raw === 'string' && labels && Object.hasOwn(labels, raw) ? labels[raw]! : raw
    const address = key === 'address' ? object(value) : undefined
    const firewall = key === 'firewallPort' ? object(value) : undefined
    if (typeof address?.host === 'string' && address.port !== undefined && Object.keys(address).length === 2) {
      fields.push([label, address.host], ['连接端口', address.port])
    } else if (typeof firewall?.state === 'string' && firewall.port !== undefined && Object.keys(firewall).every(field => ['port', 'state', 'detail'].includes(field))) {
      fields.push(['防火墙端口', firewall.port], ['防火墙状态', firewallResultLabels.get(firewall.state) ?? firewall.state])
      if (typeof firewall.detail === 'string' && firewall.detail) fields.push(['防火墙说明', firewall.detail])
    } else fields.push([label, value])
  }
  const extraInstance = Object.entries(instance).filter(([key]) => !databaseResultLabels.has(key))
  if (extraInstance.length) fields.push(['其他实例字段', Object.fromEntries(extraInstance)])
  const extraReceipt = Object.entries(receipt).filter(([key]) => key !== 'action' && key !== 'instance' && key !== 'credentialsNote' && key !== 'firewallPort')
  if (extraReceipt.length) fields.push(['其他结果字段', Object.fromEntries(extraReceipt)])
  if (task && task !== receipt) fields.push(['任务回执详情', Object.fromEntries(Object.entries(task).filter(([key]) => key !== 'result'))])
  return fields
}

function databaseDeletionResult(data: JsonField): [string, JsonField][] | undefined {
  const task = object(data)
  const receipt = databaseReceipt(task?.result) ?? task
  if (typeof receipt?.deleted !== 'boolean') return undefined

  const fields: [string, JsonField][] = [['已删除', receipt.deleted]]
  const instanceName = Object.hasOwn(receipt, 'instanceName') ? receipt.instanceName : task?.instanceName
  if (instanceName !== undefined) fields.push(['实例名称', instanceName])
  for (const [name, value] of Object.entries(receipt)) {
    if (name !== 'deleted' && name !== 'instanceName') fields.push([databaseDeletionLabels.get(name) ?? name, value])
  }
  if (task && task !== receipt) {
    fields.push(['任务回执详情', Object.fromEntries(Object.entries(task).filter(([key, value]) =>
      key !== 'result' && (key !== 'instanceName' || value !== instanceName)))])
  }
  return fields
}

function ToolDataSection({ label, children }: { label: string; children: ReactNode }) {
  const labelId = useId()
  return <section className="min-w-0 space-y-1.5" aria-labelledby={labelId}>
    <h4 id={labelId} className="text-xs font-semibold text-fg-muted">{label}</h4>
    <div className="chat-tool-data hover-scrollbar" tabIndex={0}>{children}</div>
  </section>
}

export function ChatToolParameters({ tool, raw, call }: { tool: string; raw: string; call: RuntimeCall | null }) {
  return <ToolDataSection label="参数">
    <ToolParameterFields tool={tool} raw={raw || call?.argumentsJson} fallback={call?.args} />
  </ToolDataSection>
}

function resultFields(tool: string, data: JsonField) {
  if (tool === 'database_instance_create') return databaseInstanceResult(data)
  if (tool === 'database_instance_delete' || tool === 'database_logical_delete') return databaseDeletionResult(data)
}

function ToolResultContent({ tool, data }: { tool: string; data: JsonField }) {
  if (databaseReceiptTools.has(tool) && !object(data)) {
    return <p className="px-3 py-2 text-fg-muted">{invalidReceipt}</p>
  }
  if (!isJsonFields(data)) return <JsonFieldRows rows={[{ label: typeof data === 'string' ? '文本输出' : '返回值', value: data }]} />
  if (isJsonArray(data)) {
    return data.length ? <JsonFieldList values={data} decodeOutput /> : <p className="px-3 py-2 text-fg-muted">无条目</p>
  }
  const fields = resultFields(tool, data) ?? Object.entries(data)
  if (!fields.length) return <p className="px-3 py-2 text-fg-muted">无字段</p>
  return <JsonFieldRows rows={fields.map(([label, value]) => ({ label, value }))} decodeOutput />
}

export function ChatToolResult({ tool, value }: { tool: string; value: RuntimeJSONValue }) {
  let data = typeof value === 'string' ? readStructuredOutput(value) ?? value : value
  const task = databaseReceiptTools.has(tool) ? object(data) : undefined
  if (typeof task?.result === 'string') data = { ...task, result: databaseReceipt(task.result) ?? invalidReceipt }
  return <ToolDataSection label="结果"><ToolResultContent tool={tool} data={data} /></ToolDataSection>
}
