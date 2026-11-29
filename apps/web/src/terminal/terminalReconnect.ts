/** Delay before each of the six automatic attempts to resume an existing PTY. */
export const TERMINAL_RECONNECT_DELAYS = [500, 1_000, 2_000, 4_000, 8_000, 15_000] as const

export function isTransientTerminalClose(code: number): boolean {
  return code === 1006 || code === 1011 || code === 4001
}
