import type { ElysianGateway, RootDiskUsage } from '../../contracts/adapters'
import { createDomainJsonClient } from './domainJson'

const { requestJson } = createDomainJsonClient('根文件系统', {
  networkError: '根文件系统容量暂不可读',
  httpError: '根文件系统容量暂不可读',
})

export function parseRootDiskUsage(value: unknown): RootDiskUsage {
  if (!value || typeof value !== 'object') throw new Error('磁盘容量响应格式无效')
  const { usedBytes, totalBytes } = value as Partial<RootDiskUsage>
  if (typeof usedBytes !== 'number' || !Number.isInteger(usedBytes) || usedBytes < 0 ||
      typeof totalBytes !== 'number' || !Number.isInteger(totalBytes) || totalBytes <= 0 ||
      usedBytes > totalBytes) {
    throw new Error('磁盘容量响应格式无效')
  }
  return { usedBytes, totalBytes }
}

export function createHttpPlatformDiskAdapter(): ElysianGateway['platformDisk'] {
  return {
    readRoot: (signal) => requestJson('/api/platform/root-disk', { cache: 'no-store', signal }).then(parseRootDiskUsage),
  }
}
