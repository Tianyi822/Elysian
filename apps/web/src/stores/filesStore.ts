import { registerSessionCleanup } from './sessionCleanup'
import { captureAuthGeneration } from '../utils/authGeneration'
import { create } from 'zustand'
import type { FileEntry, FileSearchResult } from '@elysian/contracts'
import type { ElysianGateway, FilePermissionInput } from '../contracts/adapters'
import { isDockerRuntime } from '../utils/isDockerRuntime'
import { demoNoticeSuffix, MOCK_ACTION_NOTE } from '../utils/demoNotice'
import { useMessageStore, type MessageTone } from './messageStore'
import { FileTransferError, isFileUploadConflict } from '../adapters/filesTransferError'
import { messageOf } from '../utils/errorMessage'
import { createRequestGuard } from './requestGuard'

/**
 * 动作完成提示的演示标注：Docker 运行时动作已真实执行（cp/mv/tar/chmod 落到容器内
 * 文件系统），不再带标注；宿主机本地开发（内存演示）保留。括号形态追加在句子末尾，
 * 只用这一个来源。
 */
const MOCK_SUFFIX = demoNoticeSuffix(isDockerRuntime(), MOCK_ACTION_NOTE)
const SIZE_REQUEST_CONCURRENCY = 4

/** 剪贴板里暂存的条目与意图：copy 粘贴出副本，move 粘贴后源条目移除。 */
export type FilesClipboard = {
  path: string
  intent: 'copy' | 'move'
}

export type FileUploadItem = {
  name: string
  sizeBytes: number
  status: 'queued' | 'checking' | 'conflict' | 'uploading' | 'complete' | 'skipped' | 'error' | 'cancelled'
  progress: number
  errorMessage?: string
  replacing?: boolean
}

export type FilesUpload = {
  targetPath: string
  items: readonly FileUploadItem[]
  busy: boolean
  conflictIndex?: number
}

export type FilesDownload = {
  path: string
  name: string
  directory: boolean
  status: 'preparing' | 'started' | 'error' | 'cancelled'
  errorMessage?: string
}

export type FilesState = {
  status: 'idle' | 'loading' | 'ready' | 'error'
  /** 当前呈现（或加载失败）的目录，归一化后的绝对路径。 */
  path: string
  entries: readonly FileEntry[]
  errorMessage?: string
  /** 已算出的目录总大小（字节），按目录绝对路径记录；换目录不清，刷新即回种子。 */
  sizes: Record<string, number>
  sizeErrors: Record<string, string | undefined>
  /** 正在统计大小的目录路径。 */
  computingPaths: readonly string[]
  /** 文件剪贴板：只存内存，粘贴一次即清空，刷新即回空。 */
  clipboard?: FilesClipboard
  /** 搜索关键词；空串表示未在搜索，界面呈现当前目录列表。 */
  searchKeyword: string
  searchResults: readonly FileSearchResult[]
  searching: boolean
  /** 同一目录的重新列举在途：旧列表留在屏上，只由它驱动刷新按钮。 */
  refreshing: boolean
  clearDisplay(): void
  load(gateway: ElysianGateway, path: string, options?: { silent?: boolean }): Promise<void>
  computeSizes(gateway: ElysianGateway, paths: readonly string[]): Promise<string[]>
  copyToClipboard(path: string): void
  moveToClipboard(path: string): void
  clearClipboard(): void
  paste(gateway: ElysianGateway, destDirPath: string): Promise<void>
  /** 重命名：名称校验与重名错误抛给调用方（对话框行内展示），成功后刷新并通知。 */
  rename(gateway: ElysianGateway, path: string, newName: string): Promise<void>
  compress(gateway: ElysianGateway, path: string): Promise<void>
  /** 应用权限与所有者：非法模式与空所有者的错误抛给调用方（对话框行内展示）。 */
  applyPermission(gateway: ElysianGateway, path: string, input: FilePermissionInput): Promise<void>
  /** 全树搜索：空关键词即清空结果回到目录列表；连续输入按次序号丢弃过期结果。 */
  search(gateway: ElysianGateway, keyword: string): Promise<void>
  /** 清空搜索：导航离开搜索态（进入某个结果、上一级等）时调用。 */
  clearSearch(): void
  download?: FilesDownload
  upload?: FilesUpload
  downloadEntry(gateway: ElysianGateway, path: string, entry: FileEntry): Promise<void>
  cancelDownload(): void
  dismissDownload(): void
  uploadFiles(gateway: ElysianGateway, targetPath: string, files: readonly File[]): Promise<void>
  decideUploadConflict(overwrite: boolean): void
  cancelUpload(): void
  dismissUpload(): void
}

/**
 * 文件管理页的界面状态。目录路径的真源是路由（files/*），
 * 这里只保存「这个目录的列举结果」；连续双击产生的并发加载按次序号丢弃过期结果。
 * 目录大小不在列举里给出，按需经 computeSizes 求和，结果按路径缓存。
 */
export const useFilesStore = create<FilesState>((set, get, store) => {
  const requests = createRequestGuard()
  let loadSequence = 0
  let pendingLoad: { gateway: ElysianGateway; path: string; auth: number; promise: Promise<void> } | undefined
  let searchSequence = 0
  let sizeGeneration = 0
  let sizeAuth = captureAuthGeneration()
  let downloadSequence = 0
  let downloadController: AbortController | undefined
  let uploadController: AbortController | undefined
  let resolveConflict: ((decision: 'upload' | 'skip' | 'cancel') => void) | undefined

  const reload = async (gateway: ElysianGateway) => {
    pendingLoad = undefined
    await get().load(gateway, get().path, { silent: true })
  }

  const notify = (message: string, tone: MessageTone = 'success') => {
    useMessageStore.getState().notify({ tone, message })
  }

  const invalidateSizes = () => {
    ++sizeGeneration
    set({ sizes: {}, sizeErrors: {}, computingPaths: [] })
  }
  const syncSizeAuth = (auth: number) => {
    if (auth === sizeAuth) return
    sizeAuth = auth
    invalidateSizes()
  }

  return {
    status: 'idle',
    path: '/',
    entries: [],
    sizes: {},
    sizeErrors: {},
    computingPaths: [],
    clipboard: undefined,
    searchKeyword: '',
    searchResults: [],
    searching: false,
    refreshing: false,
    download: undefined,
    upload: undefined,
    clearDisplay() {
      requests.invalidate()
      ++loadSequence
      pendingLoad = undefined
      ++sizeGeneration
      sizeAuth = captureAuthGeneration()
      downloadController?.abort()
      downloadController = undefined
      uploadController?.abort()
      uploadController = undefined
      resolveConflict?.('cancel')
      resolveConflict = undefined
      set(store.getInitialState())
    },
    load(gateway, path, options) {
      const auth = captureAuthGeneration()
      syncSizeAuth(auth)
      if (pendingLoad?.gateway === gateway && pendingLoad.path === path && pendingLoad.auth === auth) {
        if (!options?.silent) set({ refreshing: true })
        return pendingLoad.promise
      }
      const sequence = ++loadSequence
      const inPlace = get().status === 'ready' && get().path === path
      const operation = { gateway, path, auth, promise: Promise.resolve() }
      pendingLoad = operation
      const current = () => sequence === loadSequence && auth === captureAuthGeneration()
      set(inPlace ? { refreshing: !options?.silent, errorMessage: undefined } : { status: 'loading', path, entries: [], refreshing: false, errorMessage: undefined })
      operation.promise = (async () => {
        try {
          const entries = await gateway.files.list(path)
          if (current()) set({ status: 'ready', entries, refreshing: false })
        } catch (error) {
          if (current()) set({ status: inPlace ? 'ready' : 'error', refreshing: false, errorMessage: messageOf(error, '读取目录内容失败') })
        } finally { if (pendingLoad === operation) pendingLoad = undefined }
      })()
      return operation.promise
    },
    async computeSizes(gateway, paths) {
      const auth = captureAuthGeneration()
      syncSizeAuth(auth)
      const generation = sizeGeneration
      const { computingPaths, sizes } = get()
      const alreadyPending = new Set(computingPaths)
      const pending = [...new Set(paths)].filter((path) => sizes[path] === undefined && !alreadyPending.has(path))
      if (!pending.length) return []
      set({ computingPaths: [...computingPaths, ...pending] })
      const current = () => generation === sizeGeneration && auth === captureAuthGeneration()
      let next = 0
      const succeeded: string[] = []
      const calculate = async () => {
        while (current() && next < pending.length) {
          const path = pending[next++]!
          let total: number | undefined
          let message: string | undefined
          try {
            total = await gateway.files.size(path)
          } catch (error) {
            message = error instanceof Error && error.message ? error.message : '未知错误'
          }
          if (!current()) return
          set((state) => {
            const sizeErrors = { ...state.sizeErrors }
            if (message !== undefined) sizeErrors[path] = message
            else delete sizeErrors[path]
            return {
              computingPaths: state.computingPaths.filter((item) => item !== path),
              sizeErrors,
              sizes: total === undefined ? state.sizes : { ...state.sizes, [path]: total },
            }
          })
          if (message !== undefined) notify(`统计目录大小失败（${path}）：${message}`, 'danger')
          else succeeded.push(path)
        }
      }
      await Promise.all(Array.from({ length: Math.min(SIZE_REQUEST_CONCURRENCY, pending.length) }, calculate))
      return current() ? succeeded : []
    },
    copyToClipboard(path) {
      set({ clipboard: { path, intent: 'copy' } })
      notify(`已复制，去目标目录后点「粘贴」即生成副本${MOCK_SUFFIX}`)
    },
    moveToClipboard(path) {
      set({ clipboard: { path, intent: 'move' } })
      notify(`已就绪移动，去目标目录后点「粘贴」即移过去${MOCK_SUFFIX}`)
    },
    clearClipboard() {
      set({ clipboard: undefined })
    },
    async paste(gateway, destDirPath) {
      const { clipboard } = get()
      if (!clipboard) return
      const current = requests.capture()
      const verb = clipboard.intent === 'copy' ? '复制' : '移动'
      try {
        const entry = clipboard.intent === 'copy'
          ? await gateway.files.copyEntry(clipboard.path, destDirPath)
          : await gateway.files.moveEntry(clipboard.path, destDirPath)
        if (!current()) return
        notify(`已${verb}为 ${entry.name}${MOCK_SUFFIX}`)
        set({ clipboard: undefined })
      } catch (error) {
        if (current()) notify(`${verb}失败：${messageOf(error)}`, 'danger')
      } finally {
        if (current()) await reload(gateway)
      }
    },
    async rename(gateway, path, newName) {
      const current = requests.capture()
      const renamed = await gateway.files.renameEntry(path, newName)
      if (!current()) return
      await reload(gateway)
      if (current()) notify(`已重命名为 ${renamed.name}${MOCK_SUFFIX}`)
    },
    async compress(gateway, path) {
      const current = requests.capture()
      try {
        const archive = await gateway.files.compressEntry(path)
        if (current()) notify(`已压缩为 ${archive.name}${MOCK_SUFFIX}`)
      } catch (error) {
        if (current()) notify(`压缩失败：${messageOf(error)}`, 'danger')
      } finally {
        if (current()) await reload(gateway)
      }
    },
    async applyPermission(gateway, path, input) {
      const current = requests.capture()
      await gateway.files.chmod(path, input)
      if (!current()) return
      await reload(gateway)
      if (current()) notify(
        `已把权限改为 ${input.mode}、所有者改为 ${input.owner}${input.recursive ? '（含子目录）' : ''}${MOCK_SUFFIX}`,
      )
    },
    async search(gateway, keyword) {
      const current = requests.capture()
      const sequence = ++searchSequence
      set({ searchKeyword: keyword })
      if (!keyword.trim()) {
        if (!current() || sequence !== searchSequence) return
        set({ searchResults: [], searching: false })
        return
      }
      set({ searching: true })
      try {
        const results = await gateway.files.search(keyword)
        if (!current() || sequence !== searchSequence) return
        set({ searchResults: results, searching: false })
      } catch (error) {
        if (!current() || sequence !== searchSequence) return
        set({ searchResults: [], searching: false })
        notify(`搜索失败：${messageOf(error)}`, 'danger')
      }
    },
    clearSearch() {
      set({ searchKeyword: '', searchResults: [], searching: false })
    },
    async downloadEntry(gateway, path, entry) {
      downloadController?.abort()
      const current = requests.capture()
      const sequence = ++downloadSequence
      const controller = new AbortController()
      downloadController = controller
      set({ download: { path, name: entry.name, directory: entry.kind === 'directory', status: 'preparing' } })
      const fail = (error: Error) => {
        if (!current() || sequence !== downloadSequence || controller.signal.aborted) return
        if (get().download?.status === 'error' && get().download?.errorMessage === error.message) return
        set((state) => ({ download: state.download && { ...state.download, status: 'error', errorMessage: error.message } }))
        notify(`下载失败：${error.message}`, 'danger')
      }
      try {
        const download = await gateway.files.prepareDownload(path, controller.signal)
        if (!current() || controller.signal.aborted || sequence !== downloadSequence) return
        set((state) => ({ download: state.download && { ...state.download, name: download.name, status: 'started' } }))
        notify(`已开始下载 ${download.name}，请在浏览器中查看下载进度。`, 'info')
        gateway.files.startDownload(download, (error) => {
          if (!current()) return
          if (sequence === downloadSequence && get().download) fail(error)
          else notify(`下载失败：${error.message}`, 'danger')
        })
      } catch (error) {
        fail(error instanceof Error ? error : new Error('准备下载失败'))
      }
    },
    cancelDownload() {
      if (get().download?.status !== 'preparing') return
      downloadController?.abort()
      ++downloadSequence
      set((state) => ({ download: state.download && { ...state.download, status: 'cancelled' } }))
      notify('已取消准备下载。', 'info')
    },
    dismissDownload() {
      if (get().download?.status === 'preparing') get().cancelDownload()
      set({ download: undefined })
    },
    async uploadFiles(gateway, targetPath, files) {
      if (get().upload?.busy || files.length === 0) return
      const current = requests.capture()
      const controller = new AbortController()
      const active = () => current() && !controller.signal.aborted
      uploadController = controller
      set({ upload: { targetPath, busy: true, items: files.map((file) => ({ name: file.name, sizeBytes: file.size, progress: 0, status: 'queued' })) } })
      const updateItem = (index: number, patch: Partial<FileUploadItem>) => {
        set((state) => ({ upload: state.upload && { ...state.upload, items: state.upload.items.map((item, i) => i === index ? { ...item, ...patch } : item) } }))
      }
      let attemptedUpload = false
      let sessionExpired = false
      try {
        for (const [index, file] of files.entries()) {
          if (!active()) break
          let changed = false
          try {
            while (active()) {
              updateItem(index, { status: 'checking', progress: 0, errorMessage: undefined })
              const check = await gateway.files.checkUpload(targetPath, file.name, file.size, controller.signal)
              if (!active()) break
              if (check.state === 'replace' || changed) {
                if (changed) notify('上传目标已发生变化，请重新确认。', 'warning')
                updateItem(index, { status: 'conflict', replacing: check.state === 'replace', errorMessage: changed ? '目标已发生变化，请重新确认。' : undefined })
                const decision = await new Promise<'upload' | 'skip' | 'cancel'>((resolve) => {
                  resolveConflict = resolve
                  set((state) => ({ upload: state.upload && { ...state.upload, conflictIndex: index } }))
                })
                if (!current()) break
                resolveConflict = undefined
                set((state) => ({ upload: state.upload && { ...state.upload, conflictIndex: undefined } }))
                if (decision === 'cancel' || controller.signal.aborted) break
                if (decision === 'skip') {
                  updateItem(index, { status: 'skipped', errorMessage: undefined })
                  break
                }
              }
              updateItem(index, { status: 'uploading', errorMessage: undefined })
              attemptedUpload = true
              try {
                await gateway.files.uploadFile(targetPath, file, check, check.state === 'replace', {
                  signal: controller.signal,
                  onProgress: (progress) => {
                    if (active()) updateItem(index, { progress })
                  },
                })
                if (current()) updateItem(index, { status: 'complete', progress: 100 })
                break
              } catch (error) {
                if (active() && isFileUploadConflict(error)) {
                  changed = true
                  continue
                }
                throw error
              }
            }
          } catch (error) {
            if (active()) updateItem(index, { status: 'error', errorMessage: messageOf(error, '上传失败') })
            if (error instanceof FileTransferError && error.status === 401) {
              sessionExpired = true
              break
            }
          }
        }
      } finally {
        if (current()) {
          resolveConflict = undefined
          uploadController = undefined
          set((state) => ({ upload: state.upload && {
            ...state.upload,
            busy: false,
            conflictIndex: undefined,
            items: state.upload.items.map((item) => ['queued', 'checking', 'conflict', 'uploading'].includes(item.status)
              ? { ...item, status: 'cancelled', errorMessage: item.status === 'uploading' ? '传输已取消，请刷新确认目标文件状态。' : undefined }
              : item),
          } }))
          const items = get().upload?.items ?? []
          const failures = items.filter((item) => item.status === 'error')
          const complete = items.filter((item) => item.status === 'complete').length
          if (failures.length) notify(`上传完成 ${complete} / ${items.length} 个文件；${failures.map((item) => `${item.name}：${item.errorMessage ?? '上传失败'}`).join('；')}`, 'danger')
          else notify(controller.signal.aborted ? `上传已取消，已上传 ${complete} / ${items.length} 个文件，请刷新确认文件状态。` : `已上传 ${complete} / ${items.length} 个文件`, controller.signal.aborted ? 'info' : 'success')
          // 即使最后一项失败或取消，先前成功及结果不确定的项仍需要回读。
          if (attemptedUpload) {
            invalidateSizes()
            if (!sessionExpired) {
              const keyword = get().searchKeyword
              await Promise.all([reload(gateway), keyword.trim() ? get().search(gateway, keyword) : Promise.resolve()])
            }
          }
        }
      }
    },
    decideUploadConflict(overwrite) {
      resolveConflict?.(overwrite ? 'upload' : 'skip')
    },
    cancelUpload() {
      uploadController?.abort()
      resolveConflict?.('cancel')
    },
    dismissUpload() {
      if (!get().upload?.busy) set({ upload: undefined })
    },
  }
})

registerSessionCleanup({ id: 'filesStore', clear: () => useFilesStore.getState().clearDisplay() })
