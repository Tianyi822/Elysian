import { afterEach, expect, it } from 'vitest'
import { createMockWebsiteDeployments } from './websiteDeploymentsMock'
import { getWebsiteProjects, resetWebsitesData } from './websitesData'

afterEach(resetWebsitesData)

it.each(['list', 'task'] as const)('演示部署由首次 %s 读取推进，后续查询不会重复创建项目', async first => {
  const api = createMockWebsiteDeployments()
  const source = await api.git({ url: 'https://example.com/docs.git', mode: 'source' })
  const task = await api.submit({
    requestId: 'deploy-docs', sourceId: source.id, name: 'docs', port: 8080, access: { mode: 'direct' },
    config: { candidateId: 'html', target: 'static', command: '', skipTests: false },
  })
  expect(task.state).toBe('queued')
  const completed = first === 'list' ? (await api.list())[0] : await api.task(task.id)
  expect(completed).toMatchObject({ id: task.id, state: 'succeeded', projectStatus: 'present' })
  expect(await api.task(task.id)).toEqual(completed)
  expect(await api.list()).toEqual([completed])
  expect(getWebsiteProjects()).toMatchObject([{ id: completed?.projectId, runState: 'running' }])
})
