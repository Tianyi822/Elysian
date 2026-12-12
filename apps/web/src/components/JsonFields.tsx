import { useState } from 'react'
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

/** 原文数值用源记号呈现，避免精度丢失。无法核对数值时由调用方显示原文。 */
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

export function JsonFieldValue({ value, name, technical = true }: { value: JsonField; name?: string; technical?: boolean }) {
  if (value instanceof JsonNumber || typeof value === 'number') return <span className="font-mono tabular-nums">{value instanceof JsonNumber ? value.source : String(value)}</span>
  if (!technical) {
    if (value === null) return <span className="text-fg-muted">未提供</span>
    if (typeof value === 'boolean') return <span>{value ? '是' : '否'}</span>
    if (typeof value === 'string') return value ? <span className="whitespace-pre-wrap">{value}</span> : <span className="text-fg-muted">空文本</span>
  }
  if (value === null || typeof value === 'boolean') return <code>{String(value)}</code>
  if (typeof value === 'string') {
    return <code className="whitespace-pre-wrap">{name === 'command' || name === 'script' || name === 'content' ? value || '""' : JSON.stringify(value)}</code>
  }
  if (technical && name === 'argv' && isJsonArray(value) && value.length > 0) {
    return <ol className="list-decimal space-y-1 pl-5 marker:text-fg-muted">{value.map((argument, index) => <li key={index}><JsonFieldValue value={argument} /></li>)}</ol>
  }
  return <JsonFieldGroup value={value} technical={technical} />
}

function JsonFieldGroup({ value, technical }: { value: JsonFields; technical: boolean }) {
  const [open, setOpen] = useState(false)
  const array = isJsonArray(value)
  const entries = Object.entries<JsonField>(value)
  if (entries.length === 0) return technical ? <code>{array ? '[]' : '{}'}</code> : <span className="text-fg-muted">{array ? '无条目' : '无字段'}</span>
  return <details className="group min-w-0" onToggle={event => setOpen(event.currentTarget.open)}>
    <summary className="flex w-fit max-w-full cursor-pointer list-none items-center gap-1 rounded text-fg-muted hover:text-fg focus-visible:outline-2 focus-visible:outline-focus [&::-webkit-details-marker]:hidden">
      <ChevronDown size={14} aria-hidden className="shrink-0 -rotate-90 group-open:rotate-0" />
      {array ? '数组' : '对象'} · {entries.length} 项
    </summary>
    {open && <dl className="mt-1 space-y-1 border-l border-line pl-2 text-xs">
      {entries.map(([name, field]) => <div key={name} className="min-w-0">
        <dt className="font-mono text-fg-muted wrap-anywhere">{!technical && array ? `第 ${Number(name) + 1} 项` : name || '""'}</dt>
        <dd className="min-w-0 wrap-anywhere"><JsonFieldValue value={field} name={name} technical={technical} /></dd>
      </div>)}
    </dl>}
  </details>
}
