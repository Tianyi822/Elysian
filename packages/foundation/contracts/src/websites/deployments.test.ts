import { describe, expect, it } from 'vitest'
import { WEBSITE_DEPLOYMENT_STATE_LABELS, websiteHealthError, websiteDeploymentIsActive } from './deployments'
import type { WebsiteSource, WebsiteRelease } from './deployments'

describe('部署流程共享契约', () => {
  it('所有任务状态有中文标签，等待配置不当成执行中', () => {
    expect(Object.keys(WEBSITE_DEPLOYMENT_STATE_LABELS)).toEqual(['queued', 'building', 'awaiting-config', 'publishing', 'succeeded', 'failed', 'cancelled', 'interrupted', 'unknown'])
    for (const state of ['queued', 'building', 'publishing'] as const) expect(websiteDeploymentIsActive(state)).toBe(true)
    for (const state of ['awaiting-config', 'failed', 'cancelled', 'interrupted', 'unknown', 'succeeded'] as const) expect(websiteDeploymentIsActive(state)).toBe(false)
  })
  it('HTTP 就绪检查仅接受站内路径和有效的响应条件', () => {
    const check = { mode: 'http', path: '/health?ready=1', expectedStatus: 204, timeoutSeconds: 30 } as const
    expect(websiteHealthError(check)).toBeUndefined()
    expect(websiteHealthError({ mode: 'tcp' })).toBeUndefined()
    for (const path of ['http://example.org', '//example.org', '/%2Foutside', '/%zz', '/health#abc', '/check?x=%0a']) {
      expect(websiteHealthError({ ...check, path })).toBeDefined()
    }
    for (const expectedStatus of [199, 500, 200.5]) expect(websiteHealthError({ ...check, expectedStatus })).toBeDefined()
    for (const timeoutSeconds of [4, 121, 5.5]) expect(websiteHealthError({ ...check, timeoutSeconds })).toBeDefined()
  })
  it('来源仅记录实际提交，发布版本分别记录构建和运行版本', () => {
    const source: WebsiteSource = { id: 'source', type: 'git', name: 'app', mode: 'source', state: 'ready', commit: 'fixed-commit', gitUrl: 'https://example.org/app.git', createdAt: '2026-10-01', expiresAt: '2026-10-02' }
    const release: WebsiteRelease = { id: 'release', sourceId: source.id, directory: '/srv/app', createdAt: '2026-10-01', target: 'static', buildVersion: '22.19.0', buildImage: 'node:22.19.0', spaFallback: true }
    expect(JSON.stringify(source)).not.toContain('token')
    expect(release.runtimeImage).toBeUndefined()
    expect(release.containerId).toBeUndefined()
  })
})
