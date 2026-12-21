import { deploymentPending } from '../../stores/websiteDeploymentsStore'
import type { WebsiteCategory, WebsiteDeploymentTask, WebsiteProject } from '@elysian/contracts'

/*
 * 网站列表的过滤。纯函数：不碰 store、不发请求，
 * 面板把筛选条件交给它，拿回当前筛选下要呈现的卡片列表。
 */

export type WebsitesFilter = {
  category: WebsiteCategory | 'all'
  search: string
}

/** 分类 + 搜索叠加过滤；搜索对名称与备注做大小写不敏感的子串匹配。 */
export function filterWebsiteProjects(
  projects: readonly WebsiteProject[],
  filter: WebsitesFilter,
): readonly WebsiteProject[] {
  const keyword = filter.search.trim().toLowerCase()
  return projects.filter((project) => {
    if (filter.category !== 'all' && project.category !== filter.category) return false
    if (!keyword) return true
    return (
      project.name.toLowerCase().includes(keyword) ||
      (project.note ?? '').toLowerCase().includes(keyword)
    )
  })
}

/** 任务按创建时间倒序。发布阶段可能已分配 ID，但项目还未登记。 */
export function projectDeployments(
  projects: readonly WebsiteProject[],
  tasks: readonly WebsiteDeploymentTask[],
  dismissed: readonly string[],
  syncingProjectIds: readonly string[],
) {
  const ids = new Set(projects.map(project => project.id))
  const names = new Set(projects.map(project => project.name))
  // 服务端时间戳只有秒精度。同秒重试时优先保留活动任务。
  const pendingNames = new Set(tasks.filter(task => task.projectStatus !== 'deleted' && deploymentPending(task)).map(task => task.name))
  const updates = new Map<string, WebsiteDeploymentTask>()
  const temporary: WebsiteDeploymentTask[] = []
  const history: WebsiteDeploymentTask[] = []
  for (const task of tasks) {
    if (task.projectStatus === 'deleted') {
      history.push(task)
      if (!pendingNames.has(task.name)) names.add(task.name)
      continue
    }
    if (task.projectId && ids.has(task.projectId)) {
      if (deploymentPending(task)) updates.set(task.projectId, task)
      continue
    }
    history.push(task)
    // 同名重试只展示最新一次失败，过去的尝试仍可在历史中查阅。
    if (!deploymentPending(task) && pendingNames.has(task.name)) continue
    const failed = task.state === 'failed' || task.state === 'interrupted'
    const syncing = task.state === 'succeeded' && task.projectId && syncingProjectIds.includes(task.projectId)
    if (!names.has(task.name) && (deploymentPending(task) || syncing || (failed && task.projectStatus !== 'present' && !dismissed.includes(task.id)))) {
      temporary.push(task)
    }
    names.add(task.name)
  }
  return { updates, temporary, history }
}
