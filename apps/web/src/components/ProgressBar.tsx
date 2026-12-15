import { Loader } from './easyui/Loader'
import { cn } from './easyui/utils'

/** 聊天工具进度条：复用 EasyUI Loader 的 line 形态，保留确定进度与不确定状态。 */
export function ProgressBar({ value, label, valueText, className }: {
  value?: number
  label: string
  valueText?: string
  className?: string
}) {
  return <Loader variant="line" fluid size={50} label="" role="progressbar"
    aria-label={label} aria-valuetext={valueText} aria-valuemin={0} aria-valuemax={100} aria-valuenow={value}
    value={value} className={cn('mt-[7px]', className)} />
}
