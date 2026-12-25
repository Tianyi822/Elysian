import { useEffect, useSyncExternalStore } from 'react'

/** 只缓存模块与在途下载，不缓存业务数据。失败可重试，多个入口共享同一次下载。 */
export function deferredModule<T>(load: () => Promise<T>) {
  let value: T | undefined
  let pending: Promise<void> | undefined
  let failed = false
  const listeners = new Set<() => void>()
  const notify = () => listeners.forEach(listener => listener())
  const subscribe = (listener: () => void) => {
    listeners.add(listener)
    return () => { listeners.delete(listener) }
  }
  const read = () => value ?? (failed ? null : undefined)
  const preload = () => {
    if (value || pending) return pending
    failed = false
    pending = load().then(result => { value = result }, () => { failed = true })
      .finally(() => { pending = undefined; notify() })
    notify()
    return pending
  }
  function useModule(enabled = true) {
    const result = useSyncExternalStore(subscribe, read)
    useEffect(() => { if (enabled) void preload() }, [enabled])
    return result
  }
  return { useModule, preload }
}
