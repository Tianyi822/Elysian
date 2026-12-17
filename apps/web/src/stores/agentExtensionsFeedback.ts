import { messageOf as errorMessageOf } from '../utils/errorMessage'

export function messageOf(error: unknown): string {
  return errorMessageOf(error, '操作失败，请稍后重试')
}
