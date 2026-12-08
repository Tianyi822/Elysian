import type { DatabaseContainerInstance, DatabaseLogicalDatabase } from '@elysian/contracts'

type DatabaseCard = { row: DatabaseContainerInstance; database?: DatabaseLogicalDatabase; key: string }

/** SQL schemas share the instance grid. Redis keeps its ACL users on the instance card. */
export function projectDatabaseCards(rows: readonly DatabaseContainerInstance[]): DatabaseCard[] {
  return rows.flatMap(row => {
    const instance: DatabaseCard = { row, key: row.id }
    if (row.engine === 'Redis' || row.status === 'missing') return [instance]
    return [instance, ...(row.databases ?? []).filter(database => database.kind === 'database')
      .map(database => ({ row, database, key: `${row.id}:${database.id}` }))]
  })
}
