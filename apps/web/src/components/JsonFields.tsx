import { useState } from 'react'
import { Badge } from './easyui/Badge'
import { ChevronDown } from './icons'

class JsonNumber {
  constructor(readonly source: string) {}
}

export type JsonObject = { readonly [key: string]: JsonField }
type JsonFields = JsonObject | readonly JsonField[]
export type JsonField = string | boolean | null | number | JsonNumber | JsonFields

export function isJsonArray(value: JsonFields): value is readonly JsonField[] {
  return Array.isArray(value)
}

/** 原文数值用源记号呈现，避免精度丢失。 */
export function readJsonFields(raw: string, preserveNumericSource = true): JsonFields | undefined {
  try {
    const value = JSON.parse(raw, (_key, value: unknown, context?: { source?: string }) => {
      if (typeof value !== 'number') return value
      if (context?.source === undefined && !preserveNumericSource) return value
      if (context?.source === undefined) throw new Error('无法读取 JSON 数值原文')
      return new JsonNumber(context.source)
    }) as JsonField
    return isJsonFields(value) ? value : undefined
  } catch {
    return undefined
  }
}

export function isJsonFields(value: JsonField | undefined): value is JsonFields {
  return !!value && typeof value === 'object' && !(value instanceof JsonNumber)
}

/** 部分旧回执和 MCP 文本块把完整字段数据包在字符串中。 */
export function readStructuredOutput(text: string): JsonFields | undefined {
  const source = text.trim()
  const fenced = source.match(/^```json[ \t]*\r?\n([\s\S]*?)\r?\n```$/i)
  if (fenced) return readJsonFields(fenced[1]!, false)
  if (source.startsWith('{') || source.startsWith('[')) return readJsonFields(source, false)
  if (source.startsWith('"')) {
    try {
      const decoded: unknown = JSON.parse(source)
      if (typeof decoded === 'string') return readJsonFields(decoded, false)
    } catch {
      return undefined
    }
  }
}

type FieldDisplay = { decodeOutput?: boolean }

function JsonFieldValue({ value, name, decodeOutput }: FieldDisplay & { value: JsonField; name?: string }) {
  if (value instanceof JsonNumber || typeof value === 'number') return <span className="tabular-nums">{value instanceof JsonNumber ? value.source : String(value)}</span>
  if (value === null) return <span className="text-fg-muted">未提供</span>
  if (typeof value === 'boolean') return <Badge animateChanges={false} variant="outline" className="h-5 px-2">{value ? '是' : '否'}</Badge>
  if (typeof value === 'string') {
    const fields = decodeOutput ? readStructuredOutput(value) : undefined
    if (fields) return <JsonFieldGroup value={fields} decodeOutput />
    return value ? <span className={`whitespace-pre-wrap${name === 'command' || name === 'script' ? ' font-mono' : ''}`}>{value}</span> : <span className="text-fg-muted">空文本</span>
  }
  if (name === 'argv' && isJsonArray(value) && value.length) return <JsonFieldList values={value} />
  return <JsonFieldGroup value={value} decodeOutput={decodeOutput} />
}

export type JsonFieldRow = { label: string; value: JsonField; name?: string }

export function JsonFieldRows({ rows, decodeOutput }: FieldDisplay & { rows: readonly JsonFieldRow[] }) {
  return <dl className="@container min-w-0 divide-y divide-line">
    {rows.map(({ label, value, name = label }) => <div key={name} className="grid min-w-0 gap-1 px-3 py-2 @sm:grid-cols-[minmax(0,1fr)_minmax(0,3fr)] @sm:items-baseline @sm:gap-3">
      <dt className="text-xs font-medium text-fg-muted wrap-anywhere">{label || '空字段名'}</dt>
      <dd className="min-w-0 wrap-anywhere"><JsonFieldValue value={value} name={name} decodeOutput={decodeOutput} /></dd>
    </div>)}
  </dl>
}

export function JsonFieldList({ values, label, decodeOutput }: FieldDisplay & { values: readonly JsonField[]; label?: string }) {
  return <ol aria-label={label} className="min-w-0 list-decimal space-y-1 py-1 pl-6 marker:text-fg-muted">
    {values.map((value, index) => <li key={index} className="pr-2 wrap-anywhere"><JsonFieldValue value={value} decodeOutput={decodeOutput} /></li>)}
  </ol>
}

function JsonFieldGroup({ value, decodeOutput }: FieldDisplay & { value: JsonFields }) {
  const [open, setOpen] = useState(false)
  const array = isJsonArray(value)
  const count = array ? value.length : Object.keys(value).length
  if (!count) return <span className="text-fg-muted">{array ? '无条目' : '无字段'}</span>
  return <details className="group min-w-0" onToggle={event => setOpen(event.currentTarget.open)}>
    <summary className="flex min-h-6 w-fit max-w-full cursor-pointer list-none items-center gap-1.5 rounded-md border border-line bg-surface-raised px-2 text-xs text-fg-muted hover:text-fg focus-visible:outline-2 focus-visible:outline-focus [&::-webkit-details-marker]:hidden">
      <ChevronDown size={14} aria-hidden className={`shrink-0${open ? '' : ' -rotate-90'}`} />
      {count} {array ? '个条目' : '个字段'}
    </summary>
    {open && <div className="mt-2 min-w-0 rounded-md border border-line bg-surface">
      {array ? <JsonFieldList values={value} decodeOutput={decodeOutput} /> :
        <JsonFieldRows rows={Object.entries(value).map(([label, value]) => ({ label, value }))} decodeOutput={decodeOutput} />}
    </div>}
  </details>
}
