import { describe, expect, it } from 'vitest'
import { hostTerminalCloseMessage } from './terminalCloseMessage'
import { CONTAINER_TERMINAL_CLOSE_FALLBACK } from '../utils/containerCopy'

/*
 * 终端关闭码 → 界面错误消息的唯一权威。协议 v3 退役了 30 分钟空闲计时，4000 不再有专属文案；
 * 4001（本连接跟不上输出）与 4004（会话被结束或指向已结束的会话）带服务端原因，原样交给运行侧。
 */
describe('hostTerminalCloseMessage', () => {
  it('1008、4001、4004 原样返回服务端原因', () => {
    expect(hostTerminalCloseMessage(1008, '终端协议已更新，请刷新面板')).toBe('终端协议已更新，请刷新面板')
    expect(hostTerminalCloseMessage(1008, '同时接管的连接数已达上限（8）')).toBe('同时接管的连接数已达上限（8）')
    expect(hostTerminalCloseMessage(4001, '终端输出未能及时送达，连接已断开')).toBe('终端输出未能及时送达，连接已断开')
    expect(hostTerminalCloseMessage(4004, '终端会话已结束')).toBe('终端会话已结束')
    expect(hostTerminalCloseMessage(4004, '面板凭据已变更，终端会话已全部结束')).toBe('面板凭据已变更，终端会话已全部结束')
    expect(hostTerminalCloseMessage(4004, '面板正在关闭，终端会话已结束')).toBe('面板正在关闭，终端会话已结束')
  })

  it('1008／4001／4004 没带原因时回兜底文案，容器域沿用传入的兜底', () => {
    for (const code of [1008, 4001, 4004]) {
      expect(hostTerminalCloseMessage(code, ''), `code ${code}`).toBe('本机终端连接中断')
      expect(hostTerminalCloseMessage(code, '', CONTAINER_TERMINAL_CLOSE_FALLBACK), `code ${code}`).toBe(CONTAINER_TERMINAL_CLOSE_FALLBACK)
    }
  })

  it('4000 分支移除：空闲超时码不再有专属文案，也不透传原因，按连接中断处理', () => {
    expect(hostTerminalCloseMessage(4000, '')).toBe('本机终端连接中断')
    expect(hostTerminalCloseMessage(4000, '终端会话空闲超时，已断开')).toBe('本机终端连接中断')
    expect(hostTerminalCloseMessage(4000, '', CONTAINER_TERMINAL_CLOSE_FALLBACK)).toBe(CONTAINER_TERMINAL_CLOSE_FALLBACK)
  })

  it('1006 与其余关闭码回兜底，不透传原因', () => {
    for (const code of [1000, 1006, 1011, 1015, 4005, 4999]) {
      expect(hostTerminalCloseMessage(code, ''), `code ${code}`).toBe('本机终端连接中断')
      expect(hostTerminalCloseMessage(code, '任意原因'), `code ${code}`).toBe('本机终端连接中断')
      expect(hostTerminalCloseMessage(code, '任意原因', CONTAINER_TERMINAL_CLOSE_FALLBACK), `code ${code}`).toBe(CONTAINER_TERMINAL_CLOSE_FALLBACK)
    }
  })
})
