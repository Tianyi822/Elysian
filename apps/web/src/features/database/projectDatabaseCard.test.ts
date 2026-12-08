import { expect, it } from 'vitest'
import type { DatabaseContainerInstance } from '@elysian/contracts'
import { projectDatabaseCards } from './projectDatabaseCard'

const row: DatabaseContainerInstance = {
  id: 'first', containerId: 'first', engine: 'MySQL', name: 'first', version: '8.0',
  image: 'mysql:8.0', status: 'running', source: 'managed', credentialsVerified: true,
  needsAttention: false, updatedAt: '', ports: [], networks: [],
  databases: [{ id: 'orders', name: 'orders', kind: 'database', users: ['orders_user'], state: 'active', createdAt: '' }],
}

it('joins independent cards by container identity and keeps Redis and missing records whole', () => {
  const second = { ...row, id: 'second', containerId: 'second', engine: 'MariaDB' } as const
  const redis = { ...row, id: 'redis', engine: 'Redis' } as const
  const missing = { ...row, id: 'missing', status: 'missing' } as const
  expect(projectDatabaseCards([row, second, redis, missing]).map(item => item.key)).toEqual([
    'first', 'first:orders', 'second', 'second:orders', 'redis', 'missing',
  ])
})
