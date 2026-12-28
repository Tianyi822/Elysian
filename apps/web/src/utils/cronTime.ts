const formatters = new Map<string, Intl.DateTimeFormat | null>()
const fixedOffset = /^[+-]\d{2}:\d{2}$/

// CST 等缩写可能指向多个地区，不能交给浏览器猜测。
function namedFormatter(zone: string): Intl.DateTimeFormat | null {
  if (zone !== 'UTC' && !zone.includes('/')) return null
  let formatter = formatters.get(zone)
  if (formatter === undefined) {
    try {
      formatter = new Intl.DateTimeFormat('sv-SE', {
        timeZone: zone, year: 'numeric', month: '2-digit', day: '2-digit',
        hour: '2-digit', minute: '2-digit', second: '2-digit', timeZoneName: 'longOffset',
      })
    } catch {
      formatter = null
    }
    formatters.set(zone, formatter)
  }
  return formatter
}

export function cronTimezoneLabel(zone: string): string {
  return fixedOffset.test(zone) ? `UTC${zone}` : namedFormatter(zone) ? zone : '服务器本地时间'
}

/** 未命名时区与旧审批按各自 RFC 3339 偏移显示，避免按浏览器时区重算。 */
export function formatCronTime(iso: string | null | undefined, timezone = ''): string {
  if (!iso) return '—'
  const timestamp = Date.parse(iso)
  if (!Number.isFinite(timestamp)) return iso
  const formatter = namedFormatter(timezone)
  if (formatter) return formatter.format(timestamp)

  const offset = fixedOffset.test(timezone) ? timezone : iso.endsWith('Z') ? '+00:00' : iso.slice(-6)
  if (!fixedOffset.test(offset)) return iso
  const minutes = (Number(offset.slice(1, 3)) * 60 + Number(offset.slice(4))) * (offset[0] === '-' ? -1 : 1)
  const wall = new Date(timestamp + minutes * 60_000).toISOString().slice(0, 19).replace('T', ' ')
  return `${wall} GMT${minutes === 0 ? '' : offset.replace('-', '−')}`
}
