/**
 * 终端连接关闭码 → 界面错误消息的映射（终端消息协议「客户端错误映射」的唯一权威）：
 * 1008、4001、4004 原样透传服务端中文 reason——协议违规与上限、本连接跟不上输出、
 * 会话被结束或指向已结束的会话，原因都只有服务端知道；1006 与其它一律按连接中断处理。
 * 4000（空闲超时）随 30 分钟空闲计时一起退役，不再有专属文案。
 * 映射逻辑不分域；「连接中断」的兜底措辞由调用方按域传入，缺省为本机终端文案。
 */
export function hostTerminalCloseMessage(
  code: number,
  reason: string,
  fallback = '本机终端连接中断',
): string {
  if (code === 1008 || code === 4001 || code === 4004) return reason.length > 0 ? reason : fallback
  return fallback
}
