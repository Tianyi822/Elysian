import { registerSessionCleanup } from './sessionCleanup'
import { captureAuthGeneration } from '../utils/authGeneration'
import type {
  WebsiteCategory,
  WebsiteAccessInput,
  WebsiteProject,
  WebsiteProjectCreateInput,
  WebsiteProjectKind,
  WebsiteProxyStatus,
} from '@elysian/contracts'
import { create } from 'zustand'
import type { ElysianGateway } from '../contracts/adapters'
import { isDockerRuntime } from '../utils/isDockerRuntime'
import { demoNoticeSuffix } from '../utils/demoNotice'
import { useMessageStore } from './messageStore'
import { notifyFirewallPortSync } from './firewallPortNotice'
import { messageOf } from '../utils/errorMessage'
import { withBusyId, withoutBusyId } from './busyIds'
import { createRequestGuard } from './requestGuard'

const NOTICE_SUFFIX = demoNoticeSuffix(isDockerRuntime(), '演示数据，刷新后还原')

type WebsitesStatus = 'idle' | 'loading' | 'ready' | 'error'

type WebsitesState = {
  status: WebsitesStatus
  errorMessage: string | undefined
  projects: readonly WebsiteProject[]
  /** 反向代理通道状态：unavailable 或 active 且 detail 非空时面板渲染横幅。 */
  proxyStatus: WebsiteProxyStatus
  /** 搜索按项目名称与备注匹配，单列表卡片直接消费。 */
  search: string
  /** 「全部分类」筛选：all 表示不过滤。 */
  category: WebsiteCategory | 'all'
  /** 刷新走静默重载：不闪整页加载态，只锁刷新按钮一拍。 */
  refreshing: boolean
  /** 「重新下发反向代理配置」按钮的忙碌态：动作进行中禁用并转圈。 */
  reconciling: boolean
  saving: boolean
  createDialogOpen: boolean
  settingsTarget: WebsiteProject | undefined
  removeTarget: WebsiteProject | undefined
  /** 详情抽屉的当前项目；运行日志懒加载，打开抽屉才拉取。 */
  detailTarget: WebsiteProject | undefined
  detailLogs: readonly string[] | undefined
  detailLogsLoading: boolean
  detailLogsError?: string
  busyProjectIds: readonly string[]
  clearDisplay: () => void
  load: (gateway: ElysianGateway, options?: { silent?: boolean }) => Promise<void>
  /** 等待终态之后的项目快照，期间保持成功卡片或锁定正在切换的版本。 */
  syncingProjectIds: readonly string[]
  refreshAfterDeployment: (gateway: ElysianGateway, projectIds: readonly string[]) => void
  /** 域级对账：从登记全量重新下发反向代理配置，成功后刷新列表与通道状态。 */
  reconcileProxy: (gateway: ElysianGateway) => Promise<void>
  setSearch: (search: string) => void
  setCategory: (category: WebsiteCategory | 'all') => void
  openCreate: () => void
  closeCreate: () => void
  /** 类型由表单选择后传进来：单列表不再按页签隐含类型。 */
  createProject: (
    gateway: ElysianGateway,
    kind: WebsiteProjectKind,
    input: WebsiteProjectCreateInput,
  ) => Promise<boolean>
  saveAccess: (gateway: ElysianGateway, projectId: string, access: WebsiteAccessInput) => Promise<WebsiteProject | undefined>
  settingsError?: string
  openSettings: (project: WebsiteProject) => void
  closeSettings: () => void
  saveSettings: (
    gateway: ElysianGateway,
    projectId: string,
    input: { note: string | null; expiryAt: string | null; command?: string | null },
  ) => Promise<boolean>
  openRemove: (project: WebsiteProject) => void
  closeRemove: () => void
  removeProject: (gateway: ElysianGateway, project: WebsiteProject) => Promise<void>
  setRunning: (gateway: ElysianGateway, project: WebsiteProject, running: boolean) => Promise<void>
  openDetail: (gateway: ElysianGateway, project: WebsiteProject) => Promise<void>
  closeDetail: () => void
  /** 详情抽屉的刷新按钮：目标项目仍在屏上时重新拉取日志。 */
  reloadDetailLogs: (gateway: ElysianGateway) => Promise<void>
}

function notify(message: string, tone: 'success' | 'danger' = 'success'): void {
  useMessageStore.getState().notify({ message, tone })
}

const initialDisplay = {
  status: 'idle',
  errorMessage: undefined,
  projects: [],
  // 还未读取时不显示反向代理横幅。
  proxyStatus: { state: 'active', detail: null },
  search: '',
  category: 'all',
  refreshing: false,
  reconciling: false,
  saving: false,
  createDialogOpen: false,
  settingsTarget: undefined,
  settingsError: undefined,
  removeTarget: undefined,
  detailTarget: undefined,
  detailLogs: undefined,
  detailLogsLoading: false,
  detailLogsError: undefined,
  busyProjectIds: [],
  syncingProjectIds: [],
} as const

export const useWebsitesStore = create<WebsitesState>((set, get) => {
  const mutations = createRequestGuard()
  let pendingLoad: { gateway: ElysianGateway; auth: number; snapshot: readonly WebsiteProject[]; proxy: WebsiteProxyStatus; promise: Promise<void> } | undefined
  let detailSequence = 0
  let pendingDetail: { projectId: string; auth: number; promise: Promise<void> } | undefined
  /**
   * 拉取一个项目的运行日志。响应回来时抽屉可能已关闭或换了项目：
   * 只有本项目仍是当前详情时才落状态，避免慢响应串台。
   */
  function pullDetailLogs(gateway: ElysianGateway, projectId: string): Promise<void> {
    const auth = captureAuthGeneration()
    if (pendingDetail?.projectId === projectId && pendingDetail.auth === auth) return pendingDetail.promise
    const sequence = ++detailSequence
    const operation = { projectId, auth, promise: Promise.resolve() }
    pendingDetail = operation
    const current = () => sequence === detailSequence && auth === captureAuthGeneration() && get().detailTarget?.id === projectId
    operation.promise = (async () => {
      try {
        const logs = await gateway.websites.logs(projectId)
        if (current()) set({ detailLogs: logs, detailLogsLoading: false, detailLogsError: undefined })
      } catch (error) {
        if (!current()) return
        const message = messageOf(error, '日志加载失败')
        set({ detailLogsLoading: false, detailLogsError: message })
        notify(message, 'danger')
      } finally { if (pendingDetail === operation) pendingDetail = undefined }
    })()
    return operation.promise
  }

  return {
    ...initialDisplay,

    clearDisplay() {
      mutations.invalidate()
      pendingLoad = undefined
      pendingDetail = undefined
      detailSequence += 1
      set(initialDisplay)
    },

    load(gateway, options) {
      const auth = captureAuthGeneration()
      if (pendingLoad?.gateway === gateway && pendingLoad.auth === auth && pendingLoad.snapshot === get().projects && pendingLoad.proxy === get().proxyStatus) {
        if (!options?.silent) set({ refreshing: true })
        return pendingLoad.promise
      }
      const hadData = get().status === 'ready'
      const operation = { gateway, auth, snapshot: get().projects, proxy: get().proxyStatus, promise: Promise.resolve() }
      pendingLoad = operation
      const current = () => pendingLoad === operation && auth === captureAuthGeneration()
      set({ status: hadData ? 'ready' : 'loading', refreshing: !options?.silent, errorMessage: undefined })
      operation.promise = (async () => {
        try {
          const { projects, proxy } = await gateway.websites.list()
          if (current() && operation.snapshot === get().projects && operation.proxy === get().proxyStatus) {
            const { detailTarget, settingsTarget } = get()
            set({
              status: 'ready', projects, proxyStatus: proxy, syncingProjectIds: [],
              detailTarget: detailTarget && projects.find(project => project.id === detailTarget.id),
              settingsTarget: settingsTarget && projects.find(project => project.id === settingsTarget.id),
            })
          } else if (current() && get().syncingProjectIds.length) {
            // 并发的项目操作改变了快照，旧结果不能覆盖它，重新获取新版本。
            void get().load(gateway, { silent: true })
          }
        } catch (error) {
          if (!current()) return
          const message = messageOf(error, '网站数据读取失败')
          set({ status: hadData ? 'ready' : 'error', errorMessage: message })
          if (hadData) notify(message, 'danger')
        } finally {
          if (pendingLoad === operation) {
            pendingLoad = undefined
            if (auth === captureAuthGeneration()) set({ refreshing: false })
          }
        }
      })()
      return operation.promise
    },

    refreshAfterDeployment(gateway, projectIds) {
      // 部署前发出的列表和日志请求不包含最新版本，不能复用或覆盖本轮结果。
      pendingLoad = undefined
      set(state => ({ syncingProjectIds: [...new Set([...state.syncingProjectIds, ...projectIds])] }))
      void get().load(gateway, { silent: true })
      const target = get().detailTarget
      if (target && projectIds.includes(target.id)) {
        pendingDetail = undefined
        void get().reloadDetailLogs(gateway)
      }
    },

    async reconcileProxy(gateway) {
      if (get().reconciling) return
      const current = mutations.capture()
      set({ reconciling: true })
      try {
        const proxy = await gateway.websites.reconcileProxy()
        if (!current()) return
        set({ proxyStatus: proxy })
        notify('反向代理配置已重新下发')
        // 路由事实要等下一次列表读取：成功后静默刷新一次，横幅随之下线。
        await get().load(gateway, { silent: true })
      } catch (error) {
        if (current()) notify(messageOf(error, '反向代理配置下发失败'), 'danger')
      } finally {
        if (current()) set({ reconciling: false })
      }
    },

    setSearch(search) {
      set({ search })
    },

    setCategory(category) {
      set({ category })
    },

    openCreate() {
      set({ createDialogOpen: true })
    },

    closeCreate() {
      set({ createDialogOpen: false, saving: false })
    },

    async createProject(gateway, kind, input) {
      if (get().saving) return false
      const current = mutations.capture()
      set({ saving: true })
      try {
        const { project: created, firewallPort } = await gateway.websites.create(kind, input)
        if (!current()) return false
        set((state) => ({ projects: [...state.projects, created], createDialogOpen: false, saving: false }))
        notify(`项目 ${created.name} 已添加${NOTICE_SUFFIX}`)
        notifyFirewallPortSync(firewallPort)
        return true
      } catch (error) {
        if (!current()) return false
        set({ saving: false })
        notify(messageOf(error, '添加失败'), 'danger')
        return false
      }
    },

    async saveAccess(gateway, projectId, access) {
      const busyProjectIds = withBusyId(get().busyProjectIds, projectId)
      if (!busyProjectIds) throw new Error('项目正在执行其他操作')
      const current = mutations.capture()
      set({ busyProjectIds })
      try {
        const { project: updated, firewallPort } = await gateway.websites.setAccess(projectId, access)
        if (!current()) return
        set((state) => ({
          projects: state.projects.map((project) => project.id === projectId ? updated : project),
          detailTarget: state.detailTarget?.id === projectId ? updated : state.detailTarget,
          settingsTarget: state.settingsTarget?.id === projectId ? updated : state.settingsTarget,
        }))
        notify(`项目 ${updated.name} 的访问配置已保存${NOTICE_SUFFIX}`)
        notifyFirewallPortSync(firewallPort)
        await get().load(gateway, { silent: true })
        if (!current()) return
        return get().projects.find((project) => project.id === projectId) ?? updated
      } catch (error) {
        if (current()) throw error
      } finally {
        if (current()) set((state) => ({ busyProjectIds: withoutBusyId(state.busyProjectIds, projectId) }))
      }
    },

    openSettings(project) {
      set({ settingsTarget: project, settingsError: undefined })
    },

    closeSettings() {
      set({ settingsTarget: undefined, saving: false })
    },

    async saveSettings(gateway, projectId, input) {
      if (get().saving) return false
      const current = mutations.capture()
      set({ saving: true, settingsError: undefined })
      try {
        const updated = await gateway.websites.update(projectId, input)
        if (!current()) return false
        set((state) => ({
          projects: state.projects.map((project) => (project.id === updated.id ? updated : project)),
          settingsTarget: updated,
          saving: false,
        }))
        notify(`项目 ${updated.name} 已修改${NOTICE_SUFFIX}`)
        return true
      } catch (error) {
        if (!current()) return false
        set({ saving: false, settingsError: messageOf(error, '保存失败') })
        notify(messageOf(error, '保存失败'), 'danger')
        return false
      }
    },

    openRemove(project) {
      set({ removeTarget: project })
    },

    closeRemove() {
      set({ removeTarget: undefined })
    },

    async removeProject(gateway, project) {
      const busyProjectIds = withBusyId(get().busyProjectIds, project.id)
      if (!busyProjectIds) return
      const current = mutations.capture()
      set({ busyProjectIds })
      try {
        await gateway.websites.remove(project.id)
        if (!current()) return
        set((state) => ({
          projects: state.projects.filter((item) => item.id !== project.id),
          removeTarget: undefined,
          busyProjectIds: withoutBusyId(state.busyProjectIds, project.id),
        }))
        notify(`项目 ${project.name} 已删除${NOTICE_SUFFIX}`)
      } catch (error) {
        if (!current()) return
        set((state) => ({ busyProjectIds: withoutBusyId(state.busyProjectIds, project.id) }))
        notify(messageOf(error, '删除失败'), 'danger')
      }
    },

    // 乐观更新：状态先翻再等 adapter 确认，失败回滚并报危险通知。
    async setRunning(gateway, project, running) {
      const busyProjectIds = withBusyId(get().busyProjectIds, project.id)
      if (!busyProjectIds) return
      const current = mutations.capture()
      const previous = project
      const optimistic: WebsiteProject = {
        ...project,
        runState: running ? 'running' : 'stopped',
        pid: running ? project.pid : null,
      }
      set((state) => ({
        busyProjectIds,
        projects: state.projects.map((item) => (item.id === project.id ? optimistic : item)),
      }))
      try {
        const confirmed = await gateway.websites.setRunning(project.id, running)
        if (!current()) return
        set((state) => ({
          projects: state.projects.map((item) => (item.id === confirmed.id ? confirmed : item)),
          busyProjectIds: withoutBusyId(state.busyProjectIds, project.id),
        }))
        notify(`项目 ${project.name} 已${running ? '启动' : '停止'}${NOTICE_SUFFIX}`)
      } catch (error) {
        if (!current()) return
        set((state) => ({
          projects: state.projects.map((item) => (item.id === previous.id ? previous : item)),
          busyProjectIds: withoutBusyId(state.busyProjectIds, project.id),
        }))
        notify(messageOf(error, '操作失败'), 'danger')
      }
    },

    async openDetail(gateway, project) {
      // 换详情换一批日志：旧日志与旧 loading 都是上一个抽屉的上下文，一并清空。
      detailSequence += 1; pendingDetail = undefined
      set({ detailTarget: project, detailLogs: undefined, detailLogsLoading: true, detailLogsError: undefined })
      await pullDetailLogs(gateway, project.id)
    },

    closeDetail() {
      detailSequence += 1; pendingDetail = undefined
      set({ detailTarget: undefined, detailLogs: undefined, detailLogsLoading: false, detailLogsError: undefined })
    },

    async reloadDetailLogs(gateway) {
      const target = get().detailTarget
      if (!target) return
      // 刷新不清旧日志：旧内容留在屏上，只有 loading 在转。
      set({ detailLogsLoading: true, detailLogsError: undefined })
      await pullDetailLogs(gateway, target.id)
    },
  }
})

registerSessionCleanup({ id: 'websitesStore', clear: () => useWebsitesStore.getState().clearDisplay() })
