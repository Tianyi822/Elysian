import { useEffect, useId, useMemo, useState, type FormEvent } from 'react'
import * as Dialog from '@radix-ui/react-dialog'
import {
  buildPresetCronExpression,
  CRON_OVERLAP_POLICIES,
  CRON_OVERLAP_POLICY_LABELS,
  CRON_PAYLOAD_MODE_LABELS,
  CRON_RUNTIME_LABELS,
  CRON_RUNTIMES,
  type CronEnvAction,
  type CronEnvPatch,
  type CronOverlapPolicy,
  type CronPayload,
  type CronPayloadMode,
  type CronPreset,
  type CronPreviewReport,
  type CronRuntime,
  type ScheduledJob,
  type ScheduledJobInput,
} from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { Button, ButtonPressFeedback } from '../../components/Button'
import { ChipGroup } from '../../components/ChipGroup'
import { DialogCloseButton, DialogSurface } from '../../components/DialogSurface'
import { IconButton } from '../../components/IconButton'
import { ScrollArea } from '../../components/ScrollArea'
import { SelectDropdown } from '../../components/SelectDropdown'
import { ToggleSwitch } from '../../components/ToggleSwitch'
import { Badge } from '../../components/easyui/Badge'
import { Input, Textarea } from '../../components/easyui/Form'
import { DIALOG_FORM_LABEL_CLASS } from '../../components/formControl'
import { ChevronDown, Clock, Plus, Settings, Terminal, Trash2 } from '../../components/icons'
import { useImeEnterGuard } from '../../components/useImeEnterGuard'
import { useCronStore } from '../../stores/cronStore'
import { messageOf } from '../../utils/errorMessage'
import { cronTimezoneLabel, formatCronTime } from '../../utils/cronTime'

type ScheduleMode = 'everyMinutes' | 'hourly' | 'daily' | 'weekly' | 'monthly' | 'custom'

type EnvDraftRow = {
  id: string
  key: string
  value: string
  secret: boolean
  existingSecret: boolean
  action: CronEnvAction
}

const timeFieldClass = 'h-7 w-14 px-1.5 text-center text-[13px] tabular-nums [appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none'

const ENV_KEY_PATTERN = /^[A-Za-z_][A-Za-z0-9_]*$/

const SCHEDULE_MODE_ITEMS: readonly { value: ScheduleMode; label: string }[] = [
  { value: 'everyMinutes', label: '每隔分钟' },
  { value: 'hourly', label: '每小时' },
  { value: 'daily', label: '每天' },
  { value: 'weekly', label: '每周' },
  { value: 'monthly', label: '每月' },
  { value: 'custom', label: '自定义' },
]

const PAYLOAD_MODE_ITEMS: readonly { value: CronPayloadMode; label: string }[] = [
  { value: 'inline', label: CRON_PAYLOAD_MODE_LABELS.inline },
  { value: 'file', label: CRON_PAYLOAD_MODE_LABELS.file },
]

const RUNTIME_ITEMS = CRON_RUNTIMES.map((runtime) => ({
  value: runtime,
  label: CRON_RUNTIME_LABELS[runtime],
}))

const INTERPRETER_ITEMS: readonly { value: CronRuntime | ''; label: string }[] = [
  { value: '', label: '默认（直接执行，文件须有可执行权限）' },
  ...RUNTIME_ITEMS,
]

const OVERLAP_ITEMS = CRON_OVERLAP_POLICIES.map((policy) => ({
  value: policy,
  label: CRON_OVERLAP_POLICY_LABELS[policy],
}))

const WEEKDAY_ITEMS = [
  { value: '0', label: '周日' },
  { value: '1', label: '周一' },
  { value: '2', label: '周二' },
  { value: '3', label: '周三' },
  { value: '4', label: '周四' },
  { value: '5', label: '周五' },
  { value: '6', label: '周六' },
] as const

const SECRET_ACTION_ITEMS: readonly { value: CronEnvAction; label: string }[] = [
  { value: 'keep', label: '保持原值' },
  { value: 'replace', label: '替换' },
  { value: 'remove', label: '移除' },
]

function parseStrictInt(
  raw: string,
  min: number,
  max: number,
  label: string,
): { value?: number; error?: string } {
  const trimmed = raw.trim()
  if (!trimmed) return { error: `请填写${label}（${min}–${max}）` }
  if (!/^\d+$/.test(trimmed)) return { error: `${label}必须是 ${min}–${max} 之间的整数` }
  const value = Number(trimmed)
  if (!Number.isInteger(value) || value < min || value > max) {
    return { error: `${label}必须是 ${min}–${max} 之间的整数` }
  }
  return { value }
}

function resolveScheduleExpression(
  mode: ScheduleMode,
  interval: string,
  minute: string,
  hour: string,
  weekday: string,
  day: string,
  custom: string,
): { expression?: string; error?: string } {
  if (mode === 'custom') {
    const normalized = custom.trim().replace(/\s+/g, ' ')
    if (!normalized) return { error: '请填写 5 段 Cron 表达式' }
    if (normalized.split(' ').length !== 5) {
      return { error: 'Cron 表达式必须包含 5 个字段（分 时 日 月 周）' }
    }
    return { expression: normalized }
  }
  let preset: CronPreset
  switch (mode) {
    case 'everyMinutes': {
      const parsed = parseStrictInt(interval, 1, 59, '间隔分钟')
      if (parsed.error) return { error: parsed.error }
      preset = { kind: 'everyMinutes', interval: parsed.value! }
      break
    }
    case 'hourly': {
      const parsed = parseStrictInt(minute, 0, 59, '执行分钟')
      if (parsed.error) return { error: parsed.error }
      preset = { kind: 'hourly', minute: parsed.value! }
      break
    }
    case 'daily': {
      const h = parseStrictInt(hour, 0, 23, '执行小时')
      if (h.error) return { error: h.error }
      const m = parseStrictInt(minute, 0, 59, '执行分钟')
      if (m.error) return { error: m.error }
      preset = { kind: 'daily', hour: h.value!, minute: m.value! }
      break
    }
    case 'weekly': {
      const w = parseStrictInt(weekday, 0, 6, '执行星期')
      if (w.error) return { error: w.error }
      const h = parseStrictInt(hour, 0, 23, '执行小时')
      if (h.error) return { error: h.error }
      const m = parseStrictInt(minute, 0, 59, '执行分钟')
      if (m.error) return { error: m.error }
      preset = { kind: 'weekly', weekday: w.value!, hour: h.value!, minute: m.value! }
      break
    }
    case 'monthly': {
      const d = parseStrictInt(day, 1, 31, '执行日期')
      if (d.error) return { error: d.error }
      const h = parseStrictInt(hour, 0, 23, '执行小时')
      if (h.error) return { error: h.error }
      const m = parseStrictInt(minute, 0, 59, '执行分钟')
      if (m.error) return { error: m.error }
      preset = { kind: 'monthly', day: d.value!, hour: h.value!, minute: m.value! }
      break
    }
  }
  return { expression: buildPresetCronExpression(preset) }
}

function initialEnvRows(job: ScheduledJob | null): EnvDraftRow[] {
  if (!job) return []
  return job.env.map((item, idx) => ({
    id: `env-init-${idx}-${item.key}`,
    key: item.key,
    value: item.secret ? '' : item.value ?? '',
    secret: item.secret,
    existingSecret: item.secret,
    action: item.secret ? 'keep' : 'replace',
  }))
}

export interface CronJobDialogProps {
  job: ScheduledJob | null
  onClose: () => void
  onSaved?: (saved: ScheduledJob) => void
}

export function CronJobDialog({ job, onClose, onSaved }: CronJobDialogProps) {
  const gateway = useGateway()
  const isEdit = job !== null
  const formId = useId()
  const nameId = useId()
  const descId = useId()
  const cronId = useId()
  const contentId = useId()
  const filePathId = useId()
  const argsId = useId()
  const workDirId = useId()
  const timeoutId = useId()
  const advancedPanelId = useId()
  const { guardProps, isImeKey } = useImeEnterGuard()

  const [name, setName] = useState(() => job?.name ?? '')
  const [description, setDescription] = useState(() => job?.description ?? '')
  const [enabled, setEnabled] = useState(() => job?.enabled ?? true)

  const [scheduleMode, setScheduleMode] = useState<ScheduleMode>(() => (job ? 'custom' : 'daily'))
  const [interval, setInterval] = useState('15')
  const [minute, setMinute] = useState('00')
  const [hour, setHour] = useState('03')
  const [weekday, setWeekday] = useState('1')
  const [day, setDay] = useState('1')
  const [schedule, setSchedule] = useState(() => job?.schedule ?? '0 3 * * *')
  const [scheduleError, setScheduleError] = useState<string | undefined>(undefined)
  const [previewNonce, setPreviewNonce] = useState(0)
  const [previewDebounce, setPreviewDebounce] = useState(false)

  const [payloadMode, setPayloadMode] = useState<CronPayloadMode>(() => job?.payload.mode ?? 'inline')
  const [runtime, setRuntime] = useState<CronRuntime>(() => job?.payload.runtime ?? 'bash')
  const [content, setContent] = useState(() => job?.payload.content ?? '')
  const [filePath, setFilePath] = useState(() => job?.payload.filePath ?? '')
  const [interpreter, setInterpreter] = useState<CronRuntime | ''>(() => job?.payload.interpreter ?? '')
  const [argsJson, setArgsJson] = useState(() => {
    const args = job?.payload.args ?? []
    return (args.length === 1 && args[0] === '') || args.some((arg) => /[\r\n]/.test(arg))
  })
  const [argsText, setArgsText] = useState(() => argsJson
    ? JSON.stringify(job?.payload.args ?? [])
    : job?.payload.args?.join('\n') ?? '')

  const [advancedOpen, setAdvancedOpen] = useState(false)
  const [runAs, setRunAs] = useState(() => job?.runAs ?? 'root')
  const [hostAccounts, setHostAccounts] = useState<string[]>(() =>
    job?.runAs && job.runAs !== 'root' ? ['root', job.runAs] : ['root'],
  )
  const [workingDir, setWorkingDir] = useState(() => job?.workingDir ?? '')
  const [timeoutSeconds, setTimeoutSeconds] = useState(() => String(job?.timeoutSeconds ?? 600))
  const [overlapPolicy, setOverlapPolicy] = useState<CronOverlapPolicy>(() => job?.overlapPolicy ?? 'skip')
  const [envRows, setEnvRows] = useState<EnvDraftRow[]>(() => initialEnvRows(job))
  const [envSeq, setEnvSeq] = useState(0)

  const [preview, setPreview] = useState<CronPreviewReport | null>(null)
  const [previewError, setPreviewError] = useState<string | undefined>(undefined)
  const [previewLoading, setPreviewLoading] = useState(false)
  const [submitError, setSubmitError] = useState<string | undefined>(undefined)
  const [submitting, setSubmitting] = useState(false)

  // 拉取宿主机账号列表，失败或不可用时安全退回 ['root']，绝不阻断表单。
  useEffect(() => {
    let cancelled = false
    const loadAccounts = async () => {
      try {
        const users = await gateway.users.list()
        if (cancelled) return
        const names = new Set<string>(['root'])
        if (job?.runAs) names.add(job.runAs)
        for (const user of users) {
          if (
            user.name &&
            user.accountType === 'regular' &&
            !user.readOnly &&
            user.uid >= 1000 &&
            user.uid <= 60000
          ) {
            names.add(user.name)
          }
        }
        setHostAccounts([...names])
      } catch {
        if (!cancelled) {
          setHostAccounts(job?.runAs && job.runAs !== 'root' ? ['root', job.runAs] : ['root'])
        }
      }
    }
    void loadAccounts()
    return () => { cancelled = true }
  }, [gateway, job?.runAs])

  // 实时预览未来 3 次触发时间：预设切换立即请求，手动输入轻微防抖。
  useEffect(() => {
    if (scheduleError) {
      setPreview(null)
      setPreviewError(scheduleError)
      setPreviewLoading(false)
      return
    }
    const trimmed = schedule.trim()
    if (!trimmed || trimmed.split(/\s+/).length !== 5) {
      setPreview(null)
      setPreviewError(trimmed ? 'Cron 表达式需为 5 个字段（分 时 日 月 周）' : undefined)
      setPreviewLoading(false)
      return
    }
    const controller = new AbortController()
    let active = true
    const runPreview = () => {
      setPreviewLoading(true)
      void gateway.cron.previewSchedule(trimmed, controller.signal).then(
        (report) => {
          if (!active || controller.signal.aborted) return
          setPreview(report)
          setPreviewError(undefined)
          setPreviewLoading(false)
        },
        (error) => {
          if (!active || controller.signal.aborted) return
          setPreview(null)
          setPreviewError(messageOf(error, 'Cron 预览失败'))
          setPreviewLoading(false)
        },
      )
    }
    const delay = previewDebounce ? 150 : 0
    if (delay === 0) {
      runPreview()
      return () => {
        active = false
        controller.abort()
      }
    }
    const timer = window.setTimeout(runPreview, delay)
    return () => {
      active = false
      window.clearTimeout(timer)
      controller.abort()
    }
  }, [gateway, schedule, scheduleError, previewDebounce, previewNonce])

  const accountItems = useMemo(
    () => hostAccounts.map((account) => ({ value: account, label: account })),
    [hostAccounts],
  )

  function applyPresetState(
    nextMode: ScheduleMode,
    nextInterval = interval,
    nextMinute = minute,
    nextHour = hour,
    nextWeekday = weekday,
    nextDay = day,
  ) {
    setScheduleMode(nextMode)
    setInterval(nextInterval)
    setMinute(nextMinute)
    setHour(nextHour)
    setWeekday(nextWeekday)
    setDay(nextDay)
    setPreviewDebounce(false)
    if (nextMode === 'custom') {
      setScheduleError(undefined)
      return
    }
    const result = resolveScheduleExpression(
      nextMode,
      nextInterval,
      nextMinute,
      nextHour,
      nextWeekday,
      nextDay,
      schedule,
    )
    if (result.expression) {
      setSchedule(result.expression)
      setScheduleError(undefined)
      setPreviewNonce((n) => n + 1)
    } else {
      setSchedule('')
      setScheduleError(result.error)
      setPreview(null)
      setPreviewError(result.error)
    }
  }

  function addEnvRow() {
    const id = `env-new-${envSeq}`
    setEnvSeq((n) => n + 1)
    setEnvRows((prev) => [
      ...prev,
      { id, key: '', value: '', secret: false, existingSecret: false, action: 'replace' },
    ])
  }

  function updateEnvRow(id: string, patch: Partial<EnvDraftRow>) {
    setEnvRows((prev) => prev.map((row) => (row.id === id ? { ...row, ...patch } : row)))
  }

  function removeEnvRow(id: string) {
    setEnvRows((prev) => prev.filter((row) => row.id !== id))
  }

  function buildValidatedInput(): { input?: ScheduledJobInput; error?: string } {
    const trimmedName = name.trim()
    if (!trimmedName) return { error: '请填写任务名称' }
    if (Array.from(trimmedName).length > 80) return { error: '任务名称不能超过 80 个字符' }
    const trimmedDesc = description.trim()
    if (Array.from(trimmedDesc).length > 500) return { error: '任务备注不能超过 500 个字符' }
    const resolvedSchedule = resolveScheduleExpression(
      scheduleMode,
      interval,
      minute,
      hour,
      weekday,
      day,
      schedule,
    )
    if (!resolvedSchedule.expression) {
      return { error: resolvedSchedule.error ?? 'Cron 表达式必须包含 5 个字段（分 时 日 月 周）' }
    }
    const trimmedCron = resolvedSchedule.expression

    let payload: CronPayload
    if (payloadMode === 'inline') {
      if (!content.trim()) return { error: '请填写内联脚本内容' }
      payload = { mode: 'inline', runtime, content }
    } else {
      const trimmedPath = filePath.trim()
      if (!trimmedPath || !trimmedPath.startsWith('/')) {
        return { error: '脚本文件路径必须是绝对路径（以 / 开头）' }
      }
      let args: string[] = []
      if (argsJson) {
        const error = '启动参数须为 JSON 字符串数组，例如 ["--name", ""]'
        try {
          const parsed: unknown = JSON.parse(argsText)
          if (!Array.isArray(parsed) || !parsed.every((arg) => typeof arg === 'string')) return { error }
          args = parsed
        } catch {
          return { error }
        }
      } else if (argsText !== '') {
        args = argsText.split('\n')
      }
      payload = {
        mode: 'file',
        filePath: trimmedPath,
        ...(interpreter ? { interpreter } : {}),
        args,
      }
    }

    const trimmedWorkDir = workingDir.trim()
    if (trimmedWorkDir && !trimmedWorkDir.startsWith('/')) {
      return { error: '工作目录必须是绝对路径（以 / 开头）' }
    }
    const parsedTimeout = Number(timeoutSeconds)
    if (!Number.isInteger(parsedTimeout) || parsedTimeout < 5 || parsedTimeout > 86400) {
      return { error: '超时时间必须是 5–86400 秒之间的整数' }
    }

    const envPatches: CronEnvPatch[] = []
    const seenKeys = new Set<string>()
    for (const row of envRows) {
      const key = row.key.trim()
      if (!key) return { error: '环境变量键名不能为空' }
      if (!ENV_KEY_PATTERN.test(key)) return { error: `环境变量键名格式非法：${key}` }
      if (seenKeys.has(key)) return { error: `环境变量键名重复：${key}` }
      seenKeys.add(key)

      if (row.existingSecret) {
        if (row.action === 'keep') {
          envPatches.push({ key, secret: true, action: 'keep' })
        } else if (row.action === 'remove') {
          envPatches.push({ key, secret: true, action: 'remove' })
        } else {
          if (!row.value) return { error: `请填写敏感环境变量 ${key} 的新值` }
          envPatches.push({ key, value: row.value, secret: true, action: 'replace' })
        }
        continue
      }

      if (row.secret && !row.value) {
        return { error: `请填写敏感环境变量 ${key} 的值` }
      }
      envPatches.push({ key, value: row.value, secret: row.secret })
    }

    return {
      input: {
        name: trimmedName,
        description: trimmedDesc,
        enabled,
        schedule: trimmedCron,
        payload,
        runAs: runAs || 'root',
        workingDir: trimmedWorkDir,
        timeoutSeconds: parsedTimeout,
        overlapPolicy,
        env: envPatches,
        ...(job ? { expectedUpdatedAt: job.updatedAt } : {}),
      },
    }
  }

  async function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (isImeKey() || submitting) return
    const { input, error } = buildValidatedInput()
    if (!input) {
      setSubmitError(error)
      return
    }
    setSubmitError(undefined)
    setSubmitting(true)
    try {
      const saved = job
        ? await useCronStore.getState().updateJob(gateway, job.id, input)
        : await useCronStore.getState().createJob(gateway, input)
      if (saved) {
        onSaved?.(saved)
        onClose()
      }
    } catch (err) {
      setSubmitError(messageOf(err, isEdit ? '保存定时任务失败' : '创建定时任务失败'))
    } finally {
      setSubmitting(false)
    }
  }

  const dialog = (
    <Dialog.Root open onOpenChange={(open) => { if (!open && !submitting) onClose() }}>
      <DialogSurface
        preventOutsideDismiss={submitting}
        aria-describedby={undefined}
        className="flex max-h-[min(90dvh,54rem)] w-[min(45rem,calc(100vw-2rem))] flex-col overflow-hidden p-0 shadow-xl"
      >
        <header className="flex shrink-0 items-center justify-between gap-3 border-b border-line px-4 py-3 sm:px-6">
          <Dialog.Title className="text-base font-semibold tracking-tight text-fg">
            {isEdit ? '编辑定时任务' : '新建定时任务'}
          </Dialog.Title>
          <DialogCloseButton disabled={submitting} tooltip={false} />
        </header>

        <form id={formId} onSubmit={handleSubmit} {...guardProps} noValidate
          className="flex min-h-0 flex-1 flex-col [&_:is(input,textarea,.ctl-select):focus-visible]:border-focus [&_:is(input,textarea,.ctl-select):focus-visible]:outline-none"
        >
          <ScrollArea label="定时任务表单正文" className="min-h-0 flex-1">
            <div className="space-y-4 px-4 py-4 sm:px-6 sm:py-5">
              <div className="grid gap-3 sm:grid-cols-2 sm:gap-4">
                <div>
                  <label htmlFor={nameId} className={DIALOG_FORM_LABEL_CLASS}>任务名称</label>
                  <Input id={nameId} value={name} maxLength={80} className="h-9"
                    onChange={(event) => setName(event.target.value)} placeholder="例如：日志与临时文件清理" />
                </div>
                <div>
                  <label htmlFor={descId} className={DIALOG_FORM_LABEL_CLASS}>任务备注</label>
                  <Input id={descId} value={description} maxLength={500} className="h-9"
                    onChange={(event) => setDescription(event.target.value)} placeholder="可选，简述任务用途" />
                </div>
              </div>

              <section aria-label="调度周期" className="space-y-3 border-t border-line pt-4 [--ctl-height:2rem]">
                <div className="flex items-center justify-between gap-3">
                  <h3 className="flex shrink-0 items-center gap-2 text-sm font-semibold text-fg">
                    <Clock aria-hidden size={16} className="text-fg-muted" />调度周期
                  </h3>
                  {scheduleMode !== 'custom' && (
                    <Badge animateChanges={false} className="font-mono">
                      <span className="sr-only">Cron 表达式</span>{schedule || '—'}
                    </Badge>
                  )}
                </div>
                <ChipGroup
                  ariaLabel="常用周期"
                  items={SCHEDULE_MODE_ITEMS}
                  value={scheduleMode}
                  onSelect={(next) => applyPresetState(next)}
                  className="flex w-full [&>div]:w-full"
                  itemClassName="flex-1 justify-center px-1 text-xs sm:px-3 sm:text-[13px]"
                />

                {scheduleMode === 'everyMinutes' && (
                  <div className="flex items-center gap-2 text-[13px] text-fg-muted">
                    每隔
                    <Input aria-label="间隔分钟" type="number" min={1} max={59} value={interval}
                      onChange={(e) => applyPresetState('everyMinutes', e.target.value)}
                      className={timeFieldClass} />
                    分钟执行一次
                  </div>
                )}

                {scheduleMode === 'hourly' && (
                  <div className="flex items-center gap-2 text-[13px] text-fg-muted">
                    每小时第
                    <Input aria-label="执行分钟" type="number" min={0} max={59} value={minute}
                      onChange={(e) => applyPresetState('hourly', interval, e.target.value)}
                      className={timeFieldClass} />
                    分执行
                  </div>
                )}

                {(scheduleMode === 'daily' || scheduleMode === 'weekly' || scheduleMode === 'monthly') && (
                  <div className="flex flex-wrap items-center gap-x-3 gap-y-2 text-[13px] text-fg-muted [--ctl-height:1.75rem]">
                    {scheduleMode === 'daily' && <span>执行时间</span>}
                    {scheduleMode === 'weekly' && (
                      <div className="w-24">
                        <SelectDropdown ariaLabel="执行星期" items={WEEKDAY_ITEMS} value={weekday} fullWidth
                          onSelect={(next) => applyPresetState('weekly', interval, minute, hour, next)} />
                      </div>
                    )}
                    {scheduleMode === 'monthly' && (
                      <div className="flex items-center gap-2">
                        每月
                        <Input aria-label="执行日期" type="number" min={1} max={31} value={day}
                          onChange={(e) => applyPresetState('monthly', interval, minute, hour, weekday, e.target.value)}
                          className={timeFieldClass} />
                        日
                      </div>
                    )}
                    <div className="flex items-center gap-2">
                      <Input aria-label="执行小时" type="number" min={0} max={23} value={hour}
                        onChange={(e) => applyPresetState(scheduleMode, interval, minute, e.target.value)}
                        className={timeFieldClass} />
                      时
                      <Input aria-label="执行分钟" type="number" min={0} max={59} value={minute}
                        onChange={(e) => applyPresetState(scheduleMode, interval, e.target.value)}
                        className={timeFieldClass} />
                      分
                    </div>
                  </div>
                )}

                {scheduleMode === 'custom' && (
                  <div>
                    <label htmlFor={cronId} className={DIALOG_FORM_LABEL_CLASS}>5 段 Cron 表达式（分 时 日 月 周）</label>
                    <Input
                      id={cronId}
                      type="text"
                      value={schedule}
                      onChange={(e) => {
                        setScheduleError(undefined)
                        setPreviewDebounce(true)
                        setSchedule(e.target.value)
                      }}
                      placeholder="0 3 * * *"
                      className="h-9 font-mono"
                    />
                  </div>
                )}

                <div aria-live="polite" className="min-h-16 rounded-xl bg-surface-raised px-3 py-2.5 text-xs">
                  {previewLoading && <p className="text-fg-muted">正在计算触发时间…</p>}
                  {!previewLoading && previewError && <p className="text-danger">{previewError}</p>}
                  {!previewLoading && preview && (
                    <>
                      <div className="flex flex-wrap justify-between gap-x-2 text-fg-muted">
                        <span>未来 3 次触发时间</span>
                        <span>{cronTimezoneLabel(preview.timezone)}</span>
                      </div>
                      <ul className="mt-1.5 grid grid-cols-3 gap-1 text-center font-mono tabular-nums text-fg sm:flex sm:justify-between">
                        {preview.nextRuns.slice(0, 3).map((time) => (
                          <li key={time}><time dateTime={time}>{formatCronTime(time, preview.timezone)}</time></li>
                        ))}
                      </ul>
                    </>
                  )}
                </div>
              </section>

              <section aria-label="执行内容" className="space-y-3 border-t border-line pt-4">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <h3 className="flex items-center gap-2 text-sm font-semibold text-fg">
                    <Terminal aria-hidden size={16} className="text-fg-muted" />执行方式
                  </h3>
                  <ChipGroup ariaLabel="执行方式" items={PAYLOAD_MODE_ITEMS} value={payloadMode}
                    onSelect={setPayloadMode} itemClassName="px-2 text-xs sm:px-3" />
                </div>

                {payloadMode === 'inline' ? (
                  <div className="rounded-xl border border-control-line bg-surface-raised has-[textarea:focus]:border-focus">
                    <div className="flex items-center justify-between gap-2 border-b border-line px-3 py-1.5">
                      <label htmlFor={contentId} className="text-xs font-medium text-fg-muted">脚本内容</label>
                      <SelectDropdown ariaLabel="运行环境" items={RUNTIME_ITEMS} value={runtime}
                        triggerClassName="focus-ring inline-flex h-7 items-center gap-2 rounded-lg px-2 text-xs font-medium text-fg hover:bg-line"
                        onSelect={setRuntime} />
                    </div>
                    <Textarea id={contentId} rows={4} value={content} spellCheck={false}
                      onChange={(e) => setContent(e.target.value)}
                      placeholder={runtime === 'bash' ? '#!/usr/bin/env bash' : '输入脚本内容'}
                      className="block h-28 rounded-t-none border-0 bg-transparent font-mono text-[13px] leading-5" />
                  </div>
                ) : (
                  <div className="grid gap-3 sm:grid-cols-[minmax(0,1fr)_15rem]">
                    <div>
                      <label htmlFor={filePathId} className={DIALOG_FORM_LABEL_CLASS}>脚本文件路径</label>
                      <Input id={filePathId} value={filePath} onChange={(e) => setFilePath(e.target.value)}
                        placeholder="/opt/scripts/backup.sh" className="h-9 font-mono" />
                    </div>
                    <div className="min-w-0">
                      <span className={DIALOG_FORM_LABEL_CLASS}>解释器（可选）</span>
                      <SelectDropdown ariaLabel="文件解释器" items={INTERPRETER_ITEMS} value={interpreter}
                        fullWidth onSelect={setInterpreter} />
                    </div>
                    <div className="sm:col-span-2">
                      <label htmlFor={argsId} className={DIALOG_FORM_LABEL_CLASS}>启动参数（{argsJson ? 'JSON 字符串数组' : '可选，每行一个，保留空行和空格'}）</label>
                      <Textarea id={argsId} rows={3} value={argsText} onChange={(e) => setArgsText(e.target.value)}
                        placeholder={argsJson ? '["--compress", ""]' : '--compress\n--retain=7'} className="block h-24 font-mono text-xs" />
                      {!argsJson && (
                        <Button unstyled type="button" className="mt-1 text-xs text-accent hover:underline"
                          onClick={() => {
                            setArgsText(JSON.stringify(argsText === '' ? [] : argsText.split('\n')))
                            setArgsJson(true)
                          }}>
                          用 JSON 编辑含换行或空字符串的参数
                        </Button>
                      )}
                    </div>
                  </div>
                )}
              </section>

              <section aria-label="高级选项" className="overflow-hidden rounded-xl border border-line">
                <Button
                  unstyled
                  type="button"
                  aria-expanded={advancedOpen}
                  aria-controls={advancedPanelId}
                  onClick={() => setAdvancedOpen((prev) => !prev)}
                  className="flex w-full items-center justify-between gap-3 px-3 py-3 text-left text-sm font-medium text-fg transition-colors hover:bg-surface-raised/60 focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-focus"
                >
                  <span className="flex shrink-0 items-center gap-2">
                    <Settings aria-hidden size={16} className="text-fg-muted" />高级选项
                  </span>
                  <span className="ml-auto truncate text-xs font-normal text-fg-muted">
                    {runAs} · {timeoutSeconds || '—'} 秒 · {CRON_OVERLAP_POLICY_LABELS[overlapPolicy]}
                  </span>
                  <ChevronDown
                    aria-hidden
                    size={14}
                    className={`shrink-0 text-fg-muted motion-safe:transition-transform ${advancedOpen ? 'rotate-180' : ''}`}
                  />
                </Button>

                {advancedOpen && (
                  <div id={advancedPanelId} className="space-y-4 border-t border-line px-4 py-4">
                    <div className="grid gap-4 sm:grid-cols-2">
                      <div>
                        <span className={DIALOG_FORM_LABEL_CLASS}>执行账号</span>
                        <SelectDropdown
                          ariaLabel="执行账号"
                          items={accountItems}
                          value={runAs}
                          fullWidth
                          mono
                          onSelect={setRunAs}
                        />
                      </div>
                      <div>
                        <span className={DIALOG_FORM_LABEL_CLASS}>防重叠策略</span>
                        <SelectDropdown
                          ariaLabel="防重叠策略"
                          items={OVERLAP_ITEMS}
                          value={overlapPolicy}
                          fullWidth
                          onSelect={setOverlapPolicy}
                        />
                      </div>
                      <div>
                        <label htmlFor={workDirId} className={DIALOG_FORM_LABEL_CLASS}>工作目录（可选）</label>
                        <Input
                          id={workDirId}
                          type="text"
                          value={workingDir}
                          onChange={(e) => setWorkingDir(e.target.value)}
                          placeholder="/opt/app"
                          className="h-9 font-mono"
                        />
                      </div>
                      <div>
                        <label htmlFor={timeoutId} className={DIALOG_FORM_LABEL_CLASS}>超时时间（秒，5–86400）</label>
                        <Input
                          id={timeoutId}
                          type="number"
                          min={5}
                          max={86400}
                          value={timeoutSeconds}
                          onChange={(e) => setTimeoutSeconds(e.target.value)}
                          className="h-9"
                        />
                      </div>
                    </div>

                    <div className="space-y-2.5">
                      <div className="flex items-center justify-between gap-2">
                        <span className="text-xs font-medium text-fg-muted">环境变量</span>
                        <Button type="button" size="sm" variant="outline" onClick={addEnvRow}>
                          <Plus aria-hidden size={13} />
                          添加变量
                        </Button>
                      </div>
                      <p className="text-xs text-fg-muted">敏感变量值建议至少 4 个字符；不足 4 字节的值不会在日志中脱敏。</p>
                      {envRows.length === 0 ? (
                        <p className="text-xs text-fg-subtle">未配置自定义环境变量。</p>
                      ) : (
                        <div className="space-y-2">
                          {envRows.map((row) => (
                            <div key={row.id} className="rounded-lg border border-line bg-surface-raised/30 p-3">
                              {row.existingSecret ? (
                                <div className="flex flex-wrap items-center gap-2">
                                  <code className="min-w-0 font-mono text-xs font-medium text-fg">{row.key}</code>
                                  <span className="text-xs text-fg-muted">已保存（密文已隐藏）</span>
                                  <div className="ml-auto w-28">
                                    <SelectDropdown
                                      ariaLabel={`${row.key} 操作`}
                                      items={SECRET_ACTION_ITEMS}
                                      value={row.action}
                                      fullWidth
                                      onSelect={(next) => updateEnvRow(row.id, { action: next, value: '' })}
                                    />
                                  </div>
                                  {row.action === 'replace' && (
                                    <Input
                                      aria-label={`${row.key} 新值`}
                                      type="password"
                                      autoComplete="new-password"
                                      value={row.value}
                                      onChange={(e) => updateEnvRow(row.id, { value: e.target.value })}
                                      placeholder="输入新密文值"
                                      className="mt-1 h-9 font-mono"
                                    />
                                  )}
                                </div>
                              ) : (
                                <div className="grid gap-2 sm:grid-cols-[minmax(0,1fr)_minmax(0,1.2fr)_auto_auto] sm:items-center">
                                  <Input
                                    aria-label="变量名"
                                    type="text"
                                    value={row.key}
                                    onChange={(e) => updateEnvRow(row.id, { key: e.target.value })}
                                    placeholder="KEY_NAME"
                                    className="h-9 font-mono"
                                  />
                                  <Input
                                    aria-label="变量值"
                                    type={row.secret ? 'password' : 'text'}
                                    autoComplete={row.secret ? 'new-password' : 'off'}
                                    value={row.value}
                                    onChange={(e) => updateEnvRow(row.id, { value: e.target.value })}
                                    placeholder={row.secret ? '密文值' : '变量值'}
                                    className="h-9 font-mono"
                                  />
                                  <div className="flex items-center gap-1.5">
                                    <ToggleSwitch
                                      compact
                                      label={`敏感变量 ${row.key || '未命名'}`}
                                      checked={row.secret}
                                      onCheckedChange={(checked) => updateEnvRow(row.id, { secret: checked })}
                                    />
                                    <span className="text-xs text-fg-muted">敏感</span>
                                  </div>
                                  <IconButton
                                    label={`移除变量 ${row.key || '未命名'}`}
                                    variant="ghost"
                                    tone="danger-hover"
                                    onPress={() => removeEnvRow(row.id)}
                                  >
                                    <Trash2 aria-hidden size={14} />
                                  </IconButton>
                                </div>
                              )}
                            </div>
                          ))}
                        </div>
                      )}
                    </div>
                  </div>
                )}
              </section>
            </div>
          </ScrollArea>

          <footer className="shrink-0 space-y-2 border-t border-line px-4 py-3 sm:px-6">
            {submitError && (
              <p role="alert" className="text-xs text-danger">
                {submitError}
              </p>
            )}
            <div className="flex flex-wrap items-center justify-end gap-2">
              <div className="mr-auto flex items-center gap-1.5">
                <ToggleSwitch compact label={isEdit ? '启用任务' : '创建后立即启用'} checked={enabled} onCheckedChange={setEnabled} />
                <span className="text-xs text-fg-muted">{isEdit ? '启用任务' : <><span className="max-[360px]:hidden">创建后</span>启用</>}</span>
              </div>
              <Button type="button" variant="outline" disabled={submitting} onClick={onClose}>
                取消
              </Button>
              <Button type="submit" variant="primary" isLoading={submitting} loadingText="保存中…">
                {isEdit ? '保存修改' : '创建任务'}
              </Button>
            </div>
          </footer>
        </form>
      </DialogSurface>
    </Dialog.Root>
  )
  return <ButtonPressFeedback value={false}>{dialog}</ButtonPressFeedback>
}
