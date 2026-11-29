import { createRawTerminalTransport, type TerminalSocketFactory } from './terminalWsAdapter'
import { CONTAINER_TERMINAL_CLOSE_FALLBACK } from '../../utils/containerCopy'

/**
 * 容器与本机使用同一原始 PTY 协议（v3）；这里只选择目标和中文错误。
 * 在容器内新建走容器端点、首帧必为 open；接管任意会话走统一端点 /api/terminals/ws，
 * 与 terminals.attach 同出一个原始传输件。结束与本机域调用同一个 REST 端点。
 */
export function createContainerTerminalWsAdapter(socketFactory?: TerminalSocketFactory) {
  const transport = createRawTerminalTransport({
    path: target => `/api/docker/containers/${encodeURIComponent(target ?? '')}/terminal`,
    statusPath: '/api/docker/status', fallback: '连接容器终端失败', attachFallback: CONTAINER_TERMINAL_CLOSE_FALLBACK, socketFactory,
  })
  return {
    terminalMode: 'pty' as const,
    connectTerminal: (containerId: string, handlers: Parameters<typeof transport.connect>[0]) => transport.connect(handlers, containerId),
    attachTerminal: transport.attach,
    sendTerminalInput: transport.sendInput,
    resizeTerminal: transport.resize,
    acknowledgeTerminal: transport.acknowledge,
    claimTerminalInput: transport.claimInput,
    disconnectTerminal: transport.disconnect,
    endTerminal: transport.endSession,
    cancelTerminalConnect: transport.cancelConnect,
    reset: transport.reset,
  }
}
