import type { ContainerAdapter, ContainerLiveStatus, EventsAdapter } from '../../contracts/adapters'
import type { ElysianEvent, EventStreamStatus } from '@elysian/contracts'
import { sharedSubscription } from './sharedSubscription'

/**
 * Docker 容器列表走 HTTP 时，容器事件来自 watchLive 而非 mock 采样层；
 * 容器连接状态与全局事件流状态分别回报。
 */
export function attachDockerContainerWatch(
  underlying: EventsAdapter,
  containers: ContainerAdapter,
  enabled = true,
): EventsAdapter {
  if (!enabled) return underlying
  type SharedEvent = { type: 'event'; value: ElysianEvent }
    | { type: 'status'; value: EventStreamStatus }
    | { type: 'container-status'; value: ContainerLiveStatus }
  return {
    subscribe(handlers) {
      return sharedSubscription<SharedEvent>('elysian.global-events.v2', emit => {
        const unsubscribeEvents = underlying.subscribe({
          onEvent: value => emit({ type: 'event', value }),
          onStatus: value => emit({ type: 'status', value }),
        })
        const unsubscribeWatch = containers.watchLive({
          onEvent: value => emit({ type: 'event', value }),
          onStatus: value => emit({ type: 'container-status', value }),
        })
        return () => { unsubscribeEvents(); unsubscribeWatch() }
      }, message => {
        if (message.type === 'event') handlers.onEvent(message.value)
        else if (message.type === 'status') handlers.onStatus(message.value)
        else handlers.onContainerStatus?.(message.value)
      }, message => {
        if (message.type !== 'event') return message.type
        if (message.value.name === 'resource/sample' || message.value.name === 'container/sample') {
          return message.value.name
        }
      })
    },
  }
}
