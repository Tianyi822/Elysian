import type { ScheduledJob } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { Button } from '../../components/Button'
import { useCronStore } from '../../stores/cronStore'

export function CronRequestNotice({ job }: { job: ScheduledJob }) {
  const gateway = useGateway()
  const verify = useCronStore(state => state.verifyRun)
  const dismiss = useCronStore(state => state.dismissRequest)
  const busy = useCronStore(state => state.runningActionIds.includes(job.id))
  return (
    <div role="status" className="panel-surface flex flex-wrap items-center gap-2 px-4 py-3 text-sm">
      <span>「{job.name}」执行结果未知。再次执行可能重复启动。</span>
      <Button type="button" size="sm" disabled={busy} onClick={() => void verify(gateway, job.id)}>核实原请求</Button>
      <Button type="button" size="sm" variant="ghost" disabled={busy} onClick={() => dismiss(job.id)}>放弃核实</Button>
    </div>
  )
}
