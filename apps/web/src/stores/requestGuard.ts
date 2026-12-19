import { captureAuthGeneration } from '../utils/authGeneration'

/** 一个守卫拥有一次请求的生命周期；在失效前可同时存在多个捕获。 */
export function createRequestGuard() {
  let generation = 0

  function capture() {
    const request = generation
    const auth = captureAuthGeneration()
    return () => request === generation && auth === captureAuthGeneration()
  }

  function invalidate() { generation += 1 }

  return {
    capture,
    invalidate,
    replace() {
      invalidate()
      return capture()
    },
  }
}
