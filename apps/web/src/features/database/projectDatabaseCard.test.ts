import { expect, it } from 'vitest'
import type { DatabaseContainerInstance, DatabaseLogicalDatabase } from '@elysian/contracts'
import { canCreateLogicalDatabase, projectDatabaseCards } from './projectDatabaseCard'

const row: DatabaseContainerInstance = {
  id: 'first', containerId: 'first', engine: 'MySQL', name: 'first', version: '8.0',
  image: 'mysql:8.0', status: 'running', source: 'managed', credentialsVerified: true,
  needsAttention: false, updatedAt: '', ports: [], networks: [],
  databases: [{ id: 'orders', name: 'orders', kind: 'database', users: ['orders_user'], state: 'active', createdAt: '' }],
}

it('projects SQL business databases with stable instance and logical identities, preserving Redis', () => {
  const second = { ...row, id: 'second', containerId: 'second', engine: 'MariaDB' } as const
  const redis = { ...row, id: 'redis', engine: 'Redis' } as const
  const missing = { ...row, id: 'missing', status: 'missing' } as const
  const cards = projectDatabaseCards([row, second, redis, missing])
  expect(cards.map(item => item.key)).toEqual(['first:orders', 'second:orders', 'redis', 'missing:orders'])
  expect(cards[0]?.database).toBe(row.databases![0])
  expect(cards[2]?.database).toBeUndefined()
  expect(cards[3]?.row).toBe(missing)
})

it.each(['MySQL', 'MariaDB'] as const)('%s excludes internal schemas case-insensitively and preserves business databases using root', engine => {
  const names = ['mysql', 'SYS', 'Information_Schema', 'performance_schema', 'business']
  const databases: DatabaseLogicalDatabase[] = names.map(name => ({
    id: name, name, kind: 'database', users: ['root'], state: 'active', createdAt: '',
  }))
  const input = { ...row, engine, databases }
  const before = structuredClone(input)
  expect(projectDatabaseCards([input]).map(card => card.database?.name)).toEqual(['business'])
  expect(input).toEqual(before)
})

it('does not create SQL instance placeholders for empty, missing or ACL-only records', () => {
  expect(projectDatabaseCards([
    { ...row, databases: [] },
    { ...row, databases: undefined },
    { ...row, status: 'missing', databases: [] },
    { ...row, databases: [{ ...row.databases![0]!, kind: 'acl-user' }] },
  ])).toEqual([])
})

it('keeps pending business records visible for confirmation', () => {
  const database = { ...row.databases![0]!, state: 'pending' as const }
  expect(projectDatabaseCards([{ ...row, databases: [database] }])[0]?.database).toBe(database)
})

it('only allows running, registered and verified instances without pending attention to create logical databases', () => {
  expect(canCreateLogicalDatabase(row)).toBe(true)
  expect(canCreateLogicalDatabase({ ...row, source: 'adopted' })).toBe(true)
  for (const patch of [
    { status: 'stopped' as const },
    { status: 'missing' as const },
    { source: undefined },
    { credentialsVerified: false },
    { needsAttention: true },
  ]) expect(canCreateLogicalDatabase({ ...row, ...patch })).toBe(false)
})
