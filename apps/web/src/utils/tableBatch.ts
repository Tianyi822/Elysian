import { AgentHttpError } from '../contracts/agentHttpError'
import { messageOf } from './errorMessage'

/** 仅限 Web 侧的执行回执；不会改变领域的线协议契约。 */
export type TableBatchOutcome = { status: 'succeeded' | 'failed' | 'unknown'; error?: string }

export function tableBatchFailure(error: unknown): TableBatchOutcome {
  const detail = messageOf(error)
  const rejected = error instanceof AgentHttpError && typeof error.status === 'number' && error.status >= 400 && error.status < 500 && error.status !== 408
  return { status: rejected ? 'failed' : 'unknown', error: detail }
}
