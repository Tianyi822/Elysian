import { it, expect, vi } from 'vitest'
import { registerSessionCleanup, clearPrivateDisplays, resetLogSession } from './sessionCleanup'

it('同名替换、异常隔离和演示日志保留', () => {
  const old = vi.fn(), current = vi.fn(), logs = vi.fn()
  const log = vi.spyOn(console, 'error').mockImplementation(() => {})
  const removeOld = registerSessionCleanup({ id: 'test', clear: old })
  const remove = registerSessionCleanup({ id: 'test', clear: () => { throw Error() } })
  const removeNext = registerSessionCleanup({ id: 'next', clear: current })
  const removeLog = registerSessionCleanup({ id: 'log', group: 'logs', clear: logs })
  try {
    removeOld()
    clearPrivateDisplays()
    resetLogSession('demo')
    expect(log).toHaveBeenCalledOnce()
    expect(old).not.toHaveBeenCalled()
    expect(current).toHaveBeenCalledOnce()
    expect(logs).not.toHaveBeenCalled()
    resetLogSession('real')
    expect(logs).toHaveBeenCalledOnce()
  } finally { remove(); removeNext(); removeLog(); log.mockRestore() }
})
