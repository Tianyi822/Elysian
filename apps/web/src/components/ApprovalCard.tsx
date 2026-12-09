import { useMemo, useState, type ReactNode } from 'react'
import type { AgentOperation } from '@elysian/contracts'
import { useIsPresent } from 'framer-motion'
import { Button } from './Button'
import { useClipboardCopy } from './CopyButton'
import { SmoothAccordion, type AccordionItem } from './easyui/SmoothAccordion'
import { Check, ChevronDown, Copy } from './icons'

const databaseTitles = new Map([
  ['database_instance_create', '创建数据库实例'],
  ['database_provision', '部署数据库'],
  ['database_logical_delete', '永久删除逻辑库及专属账号'],
  ['database_instance_delete', '永久删除数据库实例及数据卷'],
])
const databaseFields = [
  ['instanceName', '实例名称'], ['engine', '数据库引擎'], ['version', '版本'],
  ['database', '逻辑库名'], ['username', '专属用户名'], ['instance', '指定实例 ID'],
  ['id', '实例 ID'], ['logicalId', '逻辑库登记 ID'],
  ['newInstance', '强制新建实例'], ['resourceTier', '资源档位'],
  ['networkScope', '访问范围'], ['hostPort', '宿主机端口'],
] as const
const networkScopes = new Map([
  ['container-network', '容器网络内'], ['localhost', '仅宿主回环'], ['any-host', '任意主机'],
])
const resourceTiers = new Map([['small', '小型'], ['medium', '中型'], ['large', '大型']])

function databaseTitle(operation?: AgentOperation) {
  return operation?.capability.source === 'builtin' ? databaseTitles.get(operation.capability.name) : undefined
}

export function ApprovalCard({ title, operation, targetLabel, children }: {
  title: string; operation?: AgentOperation; targetLabel?: string; children: ReactNode
}) {
  const action = databaseTitle(operation)
  return <section aria-label={`权限申请 ${action ?? title}`} className="min-w-0 space-y-3.5 rounded-[14px] border border-line bg-surface p-3 sm:p-4">
    <header className="space-y-1">
      <h3 className="text-base leading-snug font-semibold wrap-anywhere">{action ?? title}</h3>
      {action && <code className="block text-xs text-fg-muted wrap-anywhere">{title}</code>}
      {targetLabel && <p className="text-sm text-fg-muted wrap-anywhere">目标：{targetLabel}</p>}
    </header>
    {children}
  </section>
}

class JsonNumber {
  constructor(readonly source: string) {}
}

type Value = string | boolean | null | JsonNumber | Value[] | { [key: string]: Value }
type Field = { name: string; label: string; value: Value; technical?: boolean }

function readParameters(raw: string): Record<string, Value> | undefined {
  try {
    const value: unknown = JSON.parse(raw, (_key, value: unknown, context?: { source?: string }) => {
      if (typeof value !== 'number') return value
      // Approval must display the source token without rounding it to a JS number.
      if (context?.source === undefined) throw new Error('JSON number source unavailable')
      return new JsonNumber(context.source)
    })
    if (value && typeof value === 'object' && !Array.isArray(value) && !(value instanceof JsonNumber)) return value as Record<string, Value>
  } catch {
    // The original is also the fallback for legacy or malformed data.
  }
}

function parameterFields(values: Record<string, Value>, database: boolean): Field[] {
  if (!database) return Object.entries(values).map(([name, value]) => ({ name, label: name, value, technical: true }))
  const known = new Set<string>(databaseFields.map(([name]) => name))
  const fields = databaseFields.filter(([name]) => Object.hasOwn(values, name)).map(([name, label]) => {
    let value = values[name]!
    if (name === 'networkScope' && typeof value === 'string') value = networkScopes.get(value) ?? value
    if (name === 'resourceTier' && typeof value === 'string') value = resourceTiers.get(value) ?? value
    if (name === 'newInstance' && typeof value === 'boolean') value = value ? '是' : '否'
    return { name, label, value }
  })
  return [...fields, ...Object.entries(values).filter(([name]) => name !== 'requestId' && !known.has(name))
    .map(([name, value]) => ({ name, label: name, value, technical: true }))]
}

function ParameterValue({ value, name, technical = true }: { value: Value; name?: string; technical?: boolean }) {
  if (value instanceof JsonNumber) return <span className="font-mono tabular-nums">{value.source}</span>
  if (value === null || typeof value === 'boolean') return <code>{String(value)}</code>
  if (typeof value === 'string') {
    if (!technical) return value || <code>""</code>
    return <code className="whitespace-pre-wrap">{name === 'command' || name === 'script' || name === 'content' ? value || '""' : JSON.stringify(value)}</code>
  }
  if (name === 'argv' && Array.isArray(value) && value.length > 0) {
    return <ol className="list-decimal space-y-1 pl-5 marker:text-fg-muted">{value.map((argument, index) => <li key={index}><ParameterValue value={argument} /></li>)}</ol>
  }
  return <ParameterGroup value={value} />
}

function ParameterGroup({ value }: { value: Value[] | Record<string, Value> }) {
  const [open, setOpen] = useState(false)
  const entries = Object.entries(value)
  if (entries.length === 0) return <code>{Array.isArray(value) ? '[]' : '{}'}</code>
  return <details className="group min-w-0" onToggle={event => setOpen(event.currentTarget.open)}>
    <summary className="flex w-fit max-w-full cursor-pointer list-none items-center gap-1 rounded text-fg-muted hover:text-fg focus-visible:outline-2 focus-visible:outline-focus [&::-webkit-details-marker]:hidden">
      <ChevronDown size={14} aria-hidden className="shrink-0 -rotate-90 group-open:rotate-0" />
      {Array.isArray(value) ? '数组' : '对象'} · {entries.length} 项
    </summary>
    {open && <dl className="mt-1 space-y-1 border-l border-line pl-2 text-xs">
      {entries.map(([name, field]) => <div key={name} className="min-w-0">
        <dt className="font-mono text-fg-muted wrap-anywhere">{name || '""'}</dt>
        <dd className="min-w-0 wrap-anywhere"><ParameterValue value={field} name={name} /></dd>
      </div>)}
    </dl>}
  </details>
}

function OriginalParameters({ raw }: { raw: string }) {
  const isPresent = useIsPresent()
  const { copied, copy, error } = useClipboardCopy()
  return <div inert={!isPresent} className="space-y-2">
    <pre aria-label="完整操作参数" tabIndex={0} className="hover-scrollbar max-h-48 overflow-auto rounded-lg bg-(--t-code-bg) px-3 py-2 font-mono text-xs leading-relaxed whitespace-pre-wrap text-[color:var(--t-code-fg)] wrap-anywhere focus-visible:outline-2 focus-visible:outline-focus">{raw}</pre>
    <Button type="button" variant="outline" size="sm" onClick={() => void copy(raw, '原始 JSON')}
      leftIcon={copied ? <Check size={13} aria-hidden /> : <Copy size={13} aria-hidden />}>
      {copied ? '已复制原始 JSON' : '复制原始 JSON'}
    </Button>
    {error && <p role="status" className="text-xs text-danger">{error}</p>}
  </div>
}

export function ApprovalDetails({ operation, runtimeDetails }: { operation?: AgentOperation; runtimeDetails?: ReactNode }) {
  const raw = operation?.argumentsJson
  const values = useMemo(() => raw === undefined ? undefined : readParameters(raw), [raw])
  const database = !!databaseTitle(operation)
  const fields = values ? parameterFields(values, database) : []
  const description = operation?.capability.source === 'builtin' ? operation.capability.description : undefined
  const items: AccordionItem[] = []
  if (raw !== undefined) items.push({ id: 'raw-parameters', title: '原始 JSON', content: <OriginalParameters raw={raw} /> })
  if (description || runtimeDetails) items.push({
    id: 'operation-details', title: operation ? '操作详情' : '运行环境与授权详情',
    content: <div className="space-y-3 wrap-anywhere">
      {description && <div className="space-y-1">
        <p className="font-medium text-fg">操作说明</p>
        <p className="whitespace-pre-wrap">{description}</p>
      </div>}
      {runtimeDetails}
    </div>,
  })

  return <>
    {values && <section aria-label="操作参数" className="@container min-w-0 space-y-1.5">
      <h4 className="text-sm font-medium">操作参数</h4>
      {fields.length ? <dl className={`grid min-w-0 gap-x-5 rounded-lg bg-surface-raised px-3 py-1 text-sm ${database ? 'grid-cols-2' : ''}`}>
        {fields.map(({ name, label, value, technical }) => <div key={name} className={database
          ? `grid min-w-0 items-baseline gap-x-2 py-1.5 @lg:grid-cols-[minmax(0,1fr)_minmax(0,1.4fr)] ${technical || name === 'instance' ? 'col-span-2' : ''}`
          : 'grid min-w-0 grid-cols-[minmax(0,1fr)_minmax(0,2fr)] items-baseline gap-2 py-1.5'}>
          <dt className={`text-xs text-fg-muted wrap-anywhere ${technical ? 'font-mono' : ''}`}>{label || '""'}</dt>
          <dd className="min-w-0 wrap-anywhere"><ParameterValue value={value} name={name} technical={technical ?? false} /></dd>
        </div>)}
      </dl> : <p className="text-xs text-fg-muted">{Object.keys(values).length ? '完整参数见原始 JSON。' : '无操作参数。'}</p>}
    </section>}
    {!!items.length && <SmoothAccordion items={items} allowMultiple defaultOpen={raw !== undefined && !values ? ['raw-parameters'] : []} className="rounded-lg" />}
  </>
}
