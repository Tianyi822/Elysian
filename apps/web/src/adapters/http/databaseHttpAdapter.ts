import { withRequestDeadline } from './requestDeadline'
import * as parse from './databaseResponses'
import type { DatabaseInstance } from '@elysian/contracts'
import type { DatabaseAdapter, DatabaseCreateInput, DatabaseCreateResult } from '../../contracts/adapters'
import { captureAuthGeneration } from '../../utils/authGeneration'
import { fetchWithSession, reportUnauthorized, reportUnauthorizedStatus } from './unauthorized'
import { parseFirewallPortSync } from './firewallHttpAdapter'

const BASE = '/api/databases'

/** 从 Content-Disposition 解析文件名（attachment; filename="xxx.sqlite"）；缺失或畸形时回退到 id。 */
export function sqliteDownloadName(disposition: string | null, fallbackId: string): string {
  const match = /filename\*?=(?:UTF-8'')?"?([^";]+)"?/i.exec(disposition ?? '')
  return match?.[1]?.trim() || `${fallbackId}.sqlite`
}

function request<T>(path: string, decode: (value: unknown) => T, init?: RequestInit, base = BASE, timeout?: number): Promise<T> {
  const write = !!init?.method && init.method !== 'GET' && !path.endsWith('/reveal')
  return withRequestDeadline(init, async bounded => {
    const response = await fetchWithSession(base + path, {
      ...bounded, headers: { ...(bounded.body ? { 'Content-Type': 'application/json' } : {}), ...bounded.headers },
      cache: 'no-store',
    })
    if (reportUnauthorized(response)) throw new Error('登录状态已失效，请重新登录')
    if (!response.ok) {
      const body: unknown = await response.json().catch(() => null)
      const detail = body && typeof body === 'object' && 'error' in body && typeof body.error === 'string' ? body.error : undefined
      throw new Error(detail || `数据库请求失败（${response.status}）`)
    }
    try {
      // SQLite 删除清理完成后返回 200 空主体，只有该核对入口接受这种回执。
      const raw = await response.text()
      const body: unknown = response.status === 204 || (raw === '' && response.status === 200 && path.startsWith('/sqlite/') && path.endsWith('/reconcile'))
        ? undefined : JSON.parse(raw)
      return decode(body)
    } catch (error) {
      if (write) throw uncertain()
      if (error instanceof SyntaxError) throw new Error('数据库响应格式无效')
      throw error
    }
  }, timeout)
}

function uncertain() { return new Error('数据库回执无效，操作结果尚未确认，请刷新核实后再决定是否重试') }
function matching<T extends { id: string }>(row: T, id: string) {
  if (row.id !== id) throw uncertain()
  return row
}

function acknowledge(body: unknown) {
  if (body !== undefined && parse.object(body).ok !== true) throw uncertain()
}

export function createHttpDatabaseAdapter(): DatabaseAdapter {
  return {
    list: () => request('/', body => parse.rows(body, parse.container)),
    listSqlite: () => request('/sqlite', body => parse.rows(body, parse.sqlite)),
    async sqliteFileCount(signal) {
      const body = await request('/sqlite/file-count', parse.object, { signal })
      const count = body?.count
      if (typeof count !== 'number' || !Number.isSafeInteger(count) || count < 0) {
        throw new Error('SQLite 文件数响应格式无效')
      }
      return count
    },
    async create(input: DatabaseCreateInput, onProgress): Promise<DatabaseCreateResult> {
      if (input.kind === 'file') {
        if (input.origin === 'created') return { instance: await request('/sqlite', parse.sqlite, { method: 'POST', body: JSON.stringify({ name: input.name }) }), firewallPort: null }
        if (!input.file) throw new Error('请选择实际 SQLite 文件')
        const instance = await new Promise<DatabaseInstance>((resolve, reject) => {
          const xhr = new XMLHttpRequest()
          const generation = captureAuthGeneration()
          xhr.open('POST', `${BASE}/sqlite/import?name=${encodeURIComponent(input.name)}`)
          xhr.setRequestHeader('Content-Type', 'application/octet-stream')
          xhr.upload.onprogress = (event) => { if (event.lengthComputable) onProgress?.(Math.round(event.loaded / event.total * 100)) }
          xhr.onerror = () => reject(new Error('SQLite 文件上传失败'))
          xhr.onload = () => {
            if (reportUnauthorizedStatus(xhr.status, generation)) {
              reject(new Error('登录状态已失效，请重新登录'))
              return
            }
            const success = xhr.status >= 200 && xhr.status < 300
            try {
              const body: unknown = JSON.parse(xhr.responseText)
              if (success) resolve(parse.sqlite(body))
              else {
                const detail = parse.object(body).error
                reject(new Error(typeof detail === 'string' ? detail : 'SQLite 文件上传失败'))
              }
            } catch { reject(success ? uncertain() : new Error('SQLite 文件上传失败')) }
          }
          xhr.send(input.file)
        })
        return { instance, firewallPort: null }
      }
      if (!input.versionTag || !input.imageId) throw new Error('请选择数据库镜像版本')
      return request('/database-instances', value => {
        const body = parse.object(value)
        const instance = parse.container(body.instance)
        if (instance.engine !== input.engine) throw uncertain()
        return { instance, firewallPort: parseFirewallPortSync(body.firewallPort ?? null) }
      }, { method: 'POST', body: JSON.stringify({
        engine: input.engine, versionTag: input.versionTag, containerName: input.containerName, imageId: input.imageId,
        accessScope: input.accessScope, hostPort: input.hostPort, confirmPublic: input.confirmPublic,
      }) }, '/api/docker', 30 * 60_000)
    },
    async removeSqlite(id) {
      await request(`/sqlite/${encodeURIComponent(id)}`, acknowledge, { method: 'DELETE', body: JSON.stringify({ confirm: 'DELETE_SQLITE_FILE' }) })
    },
    adopt: (id, credentials) => request(`/${encodeURIComponent(id)}/adopt`, value => matching(parse.container(value), id), { method: 'POST', body: JSON.stringify(credentials) }),
    async releaseAdoption(id) {
      await request(`/${encodeURIComponent(id)}/adoption`, acknowledge, { method: 'DELETE' })
    },
    async removeContainer(id, volumeName) {
      await request(`/containers/${encodeURIComponent(id)}/database-data`, acknowledge, { method: 'DELETE', body: JSON.stringify({ confirm: 'DELETE_CONTAINER_AND_DATA', volumeName }) }, '/api/docker')
    },
    createLogical: (id, input) => request(`/${encodeURIComponent(id)}/logical-databases`, value => parse.logicalTask(value, id, undefined, input.requestId), { method: 'POST', body: JSON.stringify(input) }, BASE, 120_000),
    removeLogical: (id, logicalId) => request(`/${encodeURIComponent(id)}/logical-databases/${encodeURIComponent(logicalId)}`, acknowledge, { method: 'DELETE', body: JSON.stringify({ confirm: 'DELETE_LOGICAL_DATABASE' }) }, BASE, 120_000),
    resetPassword: (id, logicalId) => request(`/${encodeURIComponent(id)}/${logicalId ? `logical-databases/${encodeURIComponent(logicalId)}` : 'admin'}/password-reset`, acknowledge, { method: 'POST' }, BASE, 120_000),
    listLogicalTasks: (id, requestId, signal) => request(`/${encodeURIComponent(id)}/logical-database-tasks${requestId ? `?${new URLSearchParams({ requestId })}` : ''}`, value => parse.rows(value, row => parse.logicalTask(row, id, undefined, requestId)), { signal }),
    reconcileLogical: (id, taskId) => request(`/${encodeURIComponent(id)}/logical-database-tasks/${encodeURIComponent(taskId)}/reconcile`, value => parse.logicalTask(value, id, taskId), { method: 'POST' }, BASE, 120_000),
    reveal: (id, target) => {
      const query = target
        ? `?${new URLSearchParams({ database: target.database, username: target.username }).toString()}`
        : ''
      return request(`/${encodeURIComponent(id)}/reveal${query}`, parse.credentials, { method: 'POST' })
    },
    reconcile: (id) => request(`/${encodeURIComponent(id)}/reconcile`, value => matching(parse.container(value), id), { method: 'POST' }),
    reconcileSqlite: (id) => request(`/sqlite/${encodeURIComponent(id)}/reconcile`, value => value === undefined ? undefined : matching(parse.sqlite(value), id), { method: 'POST' }),
    async forget(id) { await request(`/${encodeURIComponent(id)}/registration`, acknowledge, { method: 'DELETE' }) },
    async forgetSqlite(id) { await request(`/sqlite/${encodeURIComponent(id)}/registration`, acknowledge, { method: 'DELETE' }) },
    /**
     * 下载一致性 SQLite 快照。用 fetch 取 blob 触发下载而不是 `<a href>` 导航：
     * 导航下载够不到 401 拦截，会话过期时会把错误 JSON 当文件保存；演示文件很小，
     * blob 常驻内存可忽略，换回「401 有明确中文反馈」。
     */
    async downloadSqlite(id) {
      const auth = captureAuthGeneration()
      const url = `${BASE}/sqlite/${encodeURIComponent(id)}/download`
      let response: Response
      try {
        response = await fetchWithSession(url)
      } catch {
        throw new Error('SQLite 下载失败：面板服务不可达')
      }
      if (!response.ok) {
        if (reportUnauthorized(response)) throw new Error('登录状态已失效，请重新登录')
        throw new Error('SQLite 下载失败')
      }
      const blob = await response.blob()
      if (auth !== captureAuthGeneration()) throw new Error('登录状态已变更，请重新下载')
      const objectUrl = URL.createObjectURL(blob)
      try {
        const link = document.createElement('a')
        link.href = objectUrl
        link.download = sqliteDownloadName(response.headers.get('Content-Disposition'), id)
        document.body.append(link)
        link.click()
        link.remove()
      } finally {
        URL.revokeObjectURL(objectUrl)
      }
    },
  }
}
