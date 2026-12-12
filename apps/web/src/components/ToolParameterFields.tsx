import { useMemo } from 'react'
import { isJsonArray, JsonFieldList, JsonFieldRows, readJsonFields, type JsonFieldRow, type JsonObject } from './JsonFields'

const databaseTools = new Set([
  'database_instance_create', 'database_provision', 'database_logical_delete', 'database_instance_delete',
  'database_instances', 'database_instance_check',
])
const databaseFields = new Map([
  ['instanceName', '实例名称'], ['engine', '数据库引擎'], ['version', '版本'],
  ['database', '逻辑库名'], ['username', '专属用户名'], ['instance', '指定实例 ID'],
  ['id', '实例 ID'], ['logicalId', '逻辑库登记 ID'],
  ['newInstance', '强制新建实例'], ['resourceTier', '资源档位'],
  ['networkScope', '访问范围'], ['hostPort', '宿主机端口'], ['requestId', '请求 ID'],
])
const databaseValues = new Map([
  ['networkScope', new Map([['container-network', '容器网络内'], ['localhost', '仅宿主回环'], ['any-host', '任意主机']])],
  ['resourceTier', new Map([['small', '小型'], ['medium', '中型'], ['large', '大型']])],
])

function parameterRows(values: JsonObject, tool?: string): JsonFieldRow[] {
  const database = tool !== undefined && databaseTools.has(tool)
  return Object.entries(values).map(([name, value]) => ({
    name,
    label: (database ? databaseFields.get(name) : undefined) ?? name,
    value: database && typeof value === 'string' ? databaseValues.get(name)?.get(value) ?? value : value,
  }))
}

export function ToolParameterFields({ raw, fallback, tool }: { raw?: string; fallback?: JsonObject; tool?: string }) {
  const data = useMemo(() => raw?.trim() ? readJsonFields(raw) : fallback, [raw, fallback])
  if (!data && raw?.trim()) return <p className="px-3 py-2 text-fg-muted">参数格式无效或内容不完整。</p>
  if (!data || !Object.keys(data).length) return <p className="px-3 py-2 text-fg-muted">无参数</p>
  if (isJsonArray(data)) return <JsonFieldList values={data} />
  return <JsonFieldRows rows={parameterRows(data, tool)} />
}
