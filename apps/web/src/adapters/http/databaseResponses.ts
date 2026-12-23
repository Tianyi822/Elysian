import { DATABASE_CONTAINER_STATUSES, DATABASE_ENGINES, DATABASE_STATUSES } from '@elysian/contracts'
import type { DatabaseContainerInstance, DatabaseInstance } from '@elysian/contracts'
import type { DatabaseLogicalTask } from '../../contracts/adapters'

type Row = Record<string, unknown>
function invalid(): never { throw new Error('数据库响应格式无效') }
export function object(value: unknown): Row {
  if (!value || typeof value !== 'object' || Array.isArray(value)) invalid()
  return value as Row
}
function text(value: unknown): value is string { return typeof value === 'string' }
function identifier(value: unknown): value is string { return text(value) && !!value.trim() }
function strings(value: unknown) { return Array.isArray(value) && value.every(text) }
function optionalStrings(row: Row, keys: string[]) { return keys.every(key => row[key] === undefined || text(row[key])) }
function oneOf(value: unknown, options: readonly string[]) { return text(value) && options.includes(value) }
function port(value: unknown) { return typeof value === 'number' && Number.isInteger(value) && value >= 1 && value <= 65535 }
function size(value: unknown) { return typeof value === 'number' && Number.isFinite(value) && value >= 0 }

export function rows<T>(value: unknown, parse: (item: unknown) => T): T[] {
  if (!Array.isArray(value)) invalid()
  return value.map(item => parse(item))
}

function instance(value: unknown) {
  const row = object(value)
  if (!identifier(row.id) || !text(row.name) || !text(row.version) || !text(row.updatedAt)
    || (row.source !== undefined && !oneOf(row.source, ['managed', 'adopted']))) invalid()
  return row
}

export function sqlite(value: unknown): DatabaseInstance {
  const row = instance(value)
  if (row.engine !== 'SQLite' || !oneOf(row.status, DATABASE_STATUSES)
    || !optionalStrings(row, ['filePath', 'lastWrittenAt', 'metricsError'])
    || (row.fileSizeMb !== undefined && !size(row.fileSizeMb))
    || (row.tableCount !== undefined && (!size(row.tableCount) || !Number.isSafeInteger(row.tableCount)))
    || (row.needsAttention !== undefined && typeof row.needsAttention !== 'boolean')) invalid()
  return row as DatabaseInstance
}

export function container(value: unknown): DatabaseContainerInstance {
  const row = instance(value)
  if (!oneOf(row.engine, DATABASE_ENGINES) || row.engine === 'SQLite'
    || !oneOf(row.status, DATABASE_CONTAINER_STATUSES) || row.containerId !== row.id
    || !text(row.image) || !strings(row.networks) || !Array.isArray(row.ports)
    || typeof row.credentialsVerified !== 'boolean' || typeof row.needsAttention !== 'boolean'
    || !optionalStrings(row, ['versionTag', 'volumeName', 'credentialUsername'])
    || (row.resourceTier !== undefined && !oneOf(row.resourceTier, ['small', 'medium', 'large']))) invalid()
  for (const raw of row.ports) {
    const item = object(raw)
    if (!port(item.containerPort) || !oneOf(item.protocol, ['tcp', 'udp'])
      || (item.hostPort !== undefined && !port(item.hostPort)) || !optionalStrings(item, ['hostIp'])) invalid()
  }
  if (row.address !== undefined) {
    const address = object(row.address)
    if (!text(address.host) || !port(address.port)) invalid()
  }
  if (row.memory !== undefined) {
    const memory = object(row.memory)
    if (!size(memory.usedGb) || !size(memory.totalGb)) invalid()
  }
  if (row.sqlMaintenance !== undefined) {
    const maintenance = object(row.sqlMaintenance)
    if (!oneOf(maintenance.action, ['reset-password', 'delete-database']) || !optionalStrings(maintenance, ['logicalId'])) invalid()
  }
  if (row.databases !== undefined) {
    if (!Array.isArray(row.databases)) invalid()
    for (const value of row.databases) {
      const item = object(value)
      if (!identifier(item.id) || !oneOf(item.kind, ['database', 'acl-user']) || !text(item.name)
        || !strings(item.users) || !optionalStrings(item, ['keyPrefix'])
        || !oneOf(item.state, ['pending', 'active']) || !text(item.createdAt)) invalid()
    }
  }
  return row as DatabaseContainerInstance
}

export function logicalTask(value: unknown, instanceId: string, taskId?: string, requestId?: string): DatabaseLogicalTask {
  const row = object(value)
  if ((requestId !== undefined && row.requestId !== requestId) || !identifier(row.id) || (taskId !== undefined && row.id !== taskId) || row.instanceId !== instanceId
    || !text(row.requestId) || !text(row.database) || !text(row.updatedAt) || !optionalStrings(row, ['message'])
    || !oneOf(row.state, ['running', 'succeeded', 'failed', 'unknown'])
    || (row.action !== undefined && !oneOf(row.action, ['create-instance', 'delete-instance', 'delete-logical']))) invalid()
  return row as DatabaseLogicalTask
}

export function credentials(value: unknown) {
  const { username, password } = object(value)
  if (!identifier(username) || !text(password)) invalid()
  return { username, password }
}
