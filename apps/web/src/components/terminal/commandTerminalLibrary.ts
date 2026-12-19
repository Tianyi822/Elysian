import type { JQueryTerminal } from 'jquery.terminal'

export type CommandTerminalInstance = JQueryTerminal
let library: Promise<JQueryStatic> | undefined

/** 仅加载 REPL 核心；可选的 ANSI/Prism/RPC 扩展不进入打包产物。 */
export function loadCommandTerminalLibrary(): Promise<JQueryStatic> {
  library ??= Promise.all([
    import('jquery'),
    import('jquery.terminal'),
    import('jquery.terminal/css/jquery.terminal.min.css'),
  ]).then(([jquery, terminal]) => {
    const $ = jquery.default
    if (!$.fn.terminal) terminal.default(window, $)
    return $
  }).catch((error: unknown) => { library = undefined; throw error })
  return library
}
