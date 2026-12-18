import type { DatabaseContainerInstance, DatabaseLogicalDatabase } from '@elysian/contracts'

type DatabaseCard = { row: DatabaseContainerInstance; database?: DatabaseLogicalDatabase; key: string }

const SQL_SYSTEM_DATABASES = new Set(['mysql', 'sys', 'information_schema', 'performance_schema'])

export function isSQLSystemDatabase(name: string): boolean {
  return SQL_SYSTEM_DATABASES.has(name.toLowerCase())
}

export function canCreateLogicalDatabase(row: DatabaseContainerInstance): boolean {
  return row.status === 'running' && row.credentialsVerified && !row.needsAttention && row.source !== undefined
}

/** SQL 只展示登记的业务逻辑库；Redis 保留实例及 ACL 用户。 */
export function projectDatabaseCards(rows: readonly DatabaseContainerInstance[]): DatabaseCard[] {
  return rows.flatMap(row => {
    const instance: DatabaseCard = { row, key: row.id }
    if (row.engine === 'Redis') return [instance]
    return (row.databases ?? []).filter(database => database.kind === 'database' && !isSQLSystemDatabase(database.name))
      .map(database => ({ row, database, key: `${row.id}:${database.id}` }))
  })
}
