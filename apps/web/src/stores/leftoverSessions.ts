import type { ElysianGateway } from '../contracts/adapters'
import { captureAuthGeneration } from '../utils/authGeneration'
import { useMessageStore } from './messageStore'

/** 登录成功后的一次性提示（9.2）：取一次会话列表，存在非本次登录创建的会话就写一条；失败静默跳过。 */
export async function notifyLeftoverSessions(gateway: ElysianGateway): Promise<void> {
  const generation = captureAuthGeneration()
  try {
    const sessions = await gateway.terminals.listSessions()
    if (generation !== captureAuthGeneration()) return
    const count = sessions.filter(session => !session.own).length
    if (count > 0) {
      useMessageStore.getState().notify({
        tone: 'warning',
        message: `上一次登录留下了 ${count} 条终端会话，它们仍在运行。请到终端页核对；修改密码或在面板所在机器执行 ely resetpwd 会结束全部终端会话。`,
      })
    }
  } catch { /* 读取失败或终端片不可用时静默跳过，不影响登录。 */ }
}
