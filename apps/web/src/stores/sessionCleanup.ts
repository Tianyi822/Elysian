import type { SessionMode } from '../contracts/adapters'

type Cleanup = { id: string; group?: 'logs'; clear: () => void }
const registered = new Map<string, Cleanup>()

/** 只同步清理由已加载模块持有的状态。重复登记替换旧实现，不保留旧闭包。 */
export function registerSessionCleanup(entry: Cleanup) {
  registered.set(entry.id, entry)
  return () => {
    if (registered.get(entry.id) === entry) registered.delete(entry.id)
  }
}

function clear(group?: 'logs') {
  for (const entry of [...registered.values()]) {
    if (entry.group !== group) continue
    try { entry.clear() } catch {
      console.error('会话清理失败', entry.id)
    }
  }
}

export function clearPrivateDisplays() { clear() }
export function resetLogSession(mode: SessionMode | undefined) {
  if (mode !== 'demo') clear('logs')
}
