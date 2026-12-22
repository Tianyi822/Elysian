import { randomId } from '../../utils/randomId'
import { CancelDeployment, DeploymentHistory, DeploymentStatus, type OpenDeployment } from './WebsiteDeploymentViews'
import * as Dialog from '@radix-ui/react-dialog'
import { ChipGroup } from '../../components/ChipGroup'
import { useEffect, useMemo, useRef, useState } from 'react'
import { WEBSITE_DEPLOYMENT_STATE_LABELS, WEBSITE_PROJECT_KIND_LABELS, isValidWebsiteProjectName, isValidWebsitePort, parseProjectNameFromGitUrl, websiteDeploymentIsActive, websiteHealthError, websiteSourceMatchesProject } from '@elysian/contracts'
import type { WebsiteSource, WebsiteBuildConfig, WebsiteDeploymentTask, WebsiteProject, WebsiteRuntimeCatalogReport } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { useWebsitesStore } from '../../stores/websitesStore'
import { deploymentCancellable, useWebsiteDeploymentsStore } from '../../stores/websiteDeploymentsStore'
import { useWebsiteAccess, WebsiteAccessFields } from './WebsiteAccessFields'
import { DialogCloseButton } from '../../components/DialogSurface'
import { AnimatedFileUpload } from '../../components/easyui/AnimatedFileUpload'
import { Input, RadioGroup, Textarea } from '../../components/easyui/Form'
import { Stepper } from '../../components/easyui/Stepper'
import { ScrollArea } from '../../components/ScrollArea'
import { SelectDropdown } from '../../components/SelectDropdown'
import { ToggleSwitch } from '../../components/ToggleSwitch'
import { useSilentPolling } from '../../components/useSilentPolling'
import { useMessageStore } from '../../stores/messageStore'
import { Button } from '../../components/Button'
import { messageOf } from '../../utils/errorMessage'
import { captureAuthGeneration } from '../../utils/authGeneration'

const DEPLOYMENT_STEPS = [{ title: '项目来源' }, { title: '项目配置' }, { title: '执行进度' }]
const ARCHIVE_EXTENSIONS = ['.zip', '.tar.gz', '.tgz']
const PACKAGE_MODES = [
  { value: 'source', label: '源码（测试并构建）' },
  { value: 'artifact', label: '已构建产物（跳过测试与构建）' },
] as const
const BUTTON = 'rounded-lg border border-control-line bg-surface-raised px-3 py-2 text-xs font-medium text-fg hover:border-fg-subtle disabled:cursor-not-allowed disabled:opacity-50'
const TOOL_LABEL: Record<string, string> = { javac: '普通 Java · JDK', maven: 'Maven', gradle: 'Gradle', npm: 'npm', pnpm: 'pnpm', yarn: 'Yarn', bun: 'Bun', go: 'Go Modules', pip: 'Python / pip', uv: 'Python / uv', poetry: 'Python / Poetry', static: '静态目录', artifact: '已构建产物' }
const TEST_LABEL = { pending: '等待测试', passed: '测试与检查已通过', failed: '测试失败，请查看日志', unknown: '测试结果未确认', absent: '未发现测试', skipped: '已明确跳过测试' }
const TOOL_DEFAULT: Record<string, string> = { maven: '3.9.11', gradle: '8.14.3', pnpm: '10.17.1', yarn: '1.22.22', bun: '1.2.22', uv: '0.8.22', poetry: '2.2.1' }
const initialConfig: WebsiteBuildConfig = { candidateId: '', target: 'service', command: '', skipTests: false }
function errorOf(error: unknown) { return messageOf(error, '部署操作失败') }
function configurationWarning(source: WebsiteSource | undefined, candidateId: string) {
  const warnings = [...(source?.report?.warnings ?? []), ...(source?.report?.candidates.find((candidate) => candidate.id === candidateId)?.warnings ?? [])]
  return [...new Set(warnings)].join('\n')
}

/** 仅在项目配置完成后提交，进度页从服务端恢复，补充配置沿用原任务。 */
export function WebsitesCreateDialog({ project, existingTask, retry, history, onOpenTask, onClose }: {
  project?: WebsiteProject
  existingTask?: WebsiteDeploymentTask
  retry?: boolean
  history?: readonly WebsiteDeploymentTask[]
  onOpenTask?: OpenDeployment
  onClose?: () => void
} = {}) {
  const gateway = useGateway()
  const api = gateway.websites.deployment
  const close = onClose ?? useWebsitesStore.getState().closeCreate
  const [auth] = useState(captureAuthGeneration)
  const currentSession = () => auth === captureAuthGeneration()
  const [step, setStep] = useState(existingTask ? 3 : 1)
  const [sourceType, setSourceType] = useState<'archive' | 'git'>('archive')
  const [mode, setMode] = useState<'source' | 'artifact'>('source')
  const [file, setFile] = useState<File>()
  const [url, setUrl] = useState(project?.gitUrl ?? '')
  const [gitRef, setGitRef] = useState('')
  const [token, setToken] = useState('')
  const [source, setSource] = useState<WebsiteSource>()
  const [config, setConfig] = useState<WebsiteBuildConfig>(existingTask?.config ?? initialConfig)
  const [catalog, setCatalog] = useState<WebsiteRuntimeCatalogReport>()
  const [catalogError, setCatalogError] = useState<string>()
  const [catalogLoading, setCatalogLoading] = useState(false)
  const [catalogAttempt, setCatalogAttempt] = useState(0)
  const [name, setName] = useState(project?.name ?? existingTask?.name ?? '')
  const [port, setPort] = useState(project?.port ?? existingTask?.port ?? 8080)
  const [note, setNote] = useState(project?.note ?? '')
  const [advanced, setAdvanced] = useState(false)
  const [customTests, setCustomTests] = useState('')
  const [customBuild, setCustomBuild] = useState('')
  const [submitted, setSubmitted] = useState<WebsiteDeploymentTask | undefined>(existingTask)
  const task = useWebsiteDeploymentsStore(state => state.tasks.find(row => row.id === submitted?.id)) ?? submitted
  const cancelling = useWebsiteDeploymentsStore(state => !!task && state.cancelling.includes(task.id))
  const [retrying, setRetrying] = useState(!!retry)
  const [logError, setLogError] = useState<string>()
  const [logs, setLogs] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string>()
  const [requestId, setRequestId] = useState(() => randomId())
  const abort = useRef<AbortController | null>(null)
  const offset = useRef(0)
  const submitting = useRef(false)
  const candidate = source?.report?.candidates.find((entry) => entry.id === config.candidateId)
  const runtimeKind = candidate?.kind === 'html' ? undefined : candidate?.kind
  const entries = runtimeKind ? catalog?.catalog[runtimeKind] ?? [] : []
  const staticSite = config.target === 'static'
  const access = useWebsiteAccess(project, staticSite)
  const needsPort = !staticSite || access.mode === 'direct'
  const needsCatalog = !!runtimeKind && (!staticSite || source?.mode === 'source')
  const showCatalog = step === 2 && needsCatalog

  useEffect(() => () => abort.current?.abort(), [])
  useEffect(() => {
    if (!showCatalog) return
    const controller = new AbortController()
    setCatalogLoading(true)
    void gateway.websites.runtimeCatalog(controller.signal).then((report) => { if (!controller.signal.aborted) { setCatalog(report); setCatalogError(undefined) } }).catch((e: unknown) => { if (!controller.signal.aborted) setCatalogError(errorOf(e)) }).finally(() => { if (!controller.signal.aborted) setCatalogLoading(false) })
    return () => controller.abort()
  }, [gateway, catalogAttempt, showCatalog])
  // 历史日志的读取与来源有效期无关。只有重新配置才需要重新获取来源。
  useEffect(() => {
    if (!retrying || !submitted || !api || auth !== captureAuthGeneration()) return
    const controller = new AbortController()
    const current = () => !controller.signal.aborted && auth === captureAuthGeneration()
    void api.source(submitted.sourceId, controller.signal).then(prepared => {
      if (!current()) return
      if (prepared.state !== 'ready' || !prepared.report) throw new Error(prepared.error || '项目来源不可用')
      setSource(prepared)
      setMode(prepared.mode)
      setSourceType(prepared.type)
      setUrl(prepared.gitUrl ?? '')
      setConfig(submitted.config)
      setGitRef(prepared.ref ?? '')
      setCustomTests(submitted.config.testSteps?.join('\n') ?? '')
      setCustomBuild(submitted.config.buildSteps?.join('\n') ?? '')
      setAdvanced(!!(submitted.config.testSteps || submitted.config.buildSteps || submitted.config.skipTests))
      setStep(2)
      setError(undefined)
    }).catch((cause: unknown) => {
      if (!current()) return
      setSource(undefined)
      setStep(1)
      setError(errorOf(cause) + '。项目来源保留 24 小时，请重新提供源码或已构建产物。')
    }).finally(() => {
      if (!current()) return
      setSubmitted(undefined)
      setRetrying(false)
      setRequestId(randomId())
      setLogs('')
      setLogError(undefined)
      offset.current = 0
    })
    return () => controller.abort()
  }, [retrying, submitted, api, auth])
  useEffect(() => {
    if (!candidate || !showCatalog) return
    setConfig((previous) => ({ ...previous, buildVersion: previous.buildVersion || entries[0]?.version, runtimeVersion: staticSite ? undefined : previous.runtimeVersion || project?.runtimeVersion || entries[0]?.version }))
  }, [candidate?.id, catalog, project?.runtimeVersion, showCatalog, staticSite]) // 版本目录回填，不回填启动命令
  const taskId = task?.id
  const taskReadScope = useMemo(() => [gateway, api, submitted], [gateway, api, submitted])
  useSilentPolling(async signal => {
    if (!taskId || !api || !currentSession()) return false
    try {
      const previous = useWebsiteDeploymentsStore.getState().tasks.find(row => row.id === taskId)
      const [latest, batch] = await Promise.all([api.task(taskId), api.logs(taskId, offset.current)])
      if (signal.aborted || !currentSession()) return false
      const store = useWebsiteDeploymentsStore.getState()
      if (previous === store.tasks.find(row => row.id === taskId)) store.put(latest, gateway)
      setLogError(undefined)
      if (batch.next > offset.current) { setLogs((text) => (text + batch.lines.join('')).slice(-128_000)); offset.current = batch.next }
      return deploymentCancellable(latest) || batch.next < batch.total
    } catch (e) {
      if (!currentSession()) return false
      if (!signal.aborted) setLogError(errorOf(e))
    }
  }, { intervalMs: 2000, enabled: step === 3 && !!taskId && !!api && !retrying, immediate: true, pauseOnHidden: false, scope: taskReadScope })

  const patch = (values: Partial<WebsiteBuildConfig>) => setConfig((old) => ({ ...old, ...values }))
  const patchHealth = (change: Partial<{ path: string; expectedStatus: number; timeoutSeconds: number }>) => {
    if (config.healthCheck?.mode === 'http') patch({ healthCheck: { ...config.healthCheck, ...change } })
  }
  const chooseCandidate = (id: string, prepared = source) => {
    const c = prepared?.report?.candidates.find((entry) => entry.id === id)
    setConfig({ healthCheck: project?.currentRelease?.healthCheck, candidateId: id, target: project?.deploymentTarget ?? (c?.kind === 'html' ? 'static' : 'service'), spaFallback: project?.spaFallback, command: '', skipTests: false, entry: c?.entries.length === 1 ? c.entries[0] : '', toolVersion: c?.toolVersion || TOOL_DEFAULT[c?.tool ?? ''] })
  }
  const acceptSource = (prepared: WebsiteSource) => {
    if (prepared.state !== 'ready' || !prepared.report) throw new Error(prepared.error || '项目来源未准备完成')
    setSource(prepared); setStep(2); setRequestId(randomId())
    setAdvanced(false)
    setCustomTests('')
    setCustomBuild('')
    if (!name) setName(prepared.type === 'git' ? parseProjectNameFromGitUrl(prepared.gitUrl ?? url) ?? prepared.name : prepared.name.replace(/\.(?:zip|tar\.gz)$/i, ''))
    const candidates = prepared.report.candidates.filter(entry => websiteSourceMatchesProject(project, entry.kind, prepared.mode))
    if (candidates.length === 1) chooseCandidate(candidates[0]!.id, prepared)
    else setConfig(initialConfig)
    if (project && !candidates.length) setError('更新版本需要与当前项目相同的运行环境，请重新选择来源。')
  }
  const selectArchive = (files: File[]) => {
    const archive = files[0]
    let problem: string | undefined
    if (files.length > 1) problem = '请一次选择一个项目压缩包'
    else if (archive && !ARCHIVE_EXTENSIONS.some(ext => archive.name.toLowerCase().endsWith(ext))) problem = '请选择 ZIP、tar.gz 或 tgz 压缩包'
    else if (archive && archive.size > 512 * 1024 * 1024) problem = '压缩包不能超过 512 MiB'
    setFile(problem ? undefined : archive)
    setError(problem)
  }
  const prepare = async () => {
    if (!currentSession() || busy || abort.current) return
    if (!api) { setError('部署接口尚未接入'); return }
    if (sourceType === 'archive' && !file) { setError(error ?? '请选择 ZIP、tar.gz 或 tgz 压缩包'); return }
    const controller = new AbortController(); abort.current = controller; setBusy(true); setError(undefined)
    const current = () => !controller.signal.aborted && currentSession()
    try {
      let prepared = sourceType === 'archive' ? await api.archive(file!, mode, controller.signal) : await api.git({ url: url.trim(), ref: gitRef.trim() || undefined, token: token || undefined, mode }, controller.signal)
      if (!current()) return
      setToken(''); setSource(prepared)
      while (prepared.state === 'preparing') {
        await new Promise<void>((resolve, reject) => { const cancelled = () => { clearTimeout(timer); reject(new Error('来源准备已取消')) }; const timer = window.setTimeout(() => { controller.signal.removeEventListener('abort', cancelled); resolve() }, 2000); controller.signal.addEventListener('abort', cancelled, { once: true }) })
        if (!current()) return
        prepared = await api.source(prepared.id, controller.signal)
        if (!current()) return
        setSource(prepared)
      }
      acceptSource(prepared)
    } catch (e) { if (current()) setError(errorOf(e)) } finally {
      if (currentSession()) setBusy(false)
      abort.current = null
    }
  }
  const deploy = async () => {
    if (submitting.current || busy || !currentSession() || !api) return
    if (task?.state === 'awaiting-config') {
      const artifact = task.artifacts?.length === 1 ? task.artifacts[0] : config.artifact?.trim()
      if (task.artifacts?.length && !task.artifacts.includes(artifact ?? '')) { setError('请选择构建产物'); return }
      if (!artifact) { setError('请选择或填写部署产物'); return }
      if (config.target === 'service' && !config.command.trim()) { setError('请填写容器启动命令或采用建议'); return }
      return submit(() => api.resume(task.id, {
        ...task.config, artifact, entry: config.entry?.trim(), command: config.command.trim(),
      }))
    }
    if (step !== 2 || task) return
    if (!source || !candidate || !websiteSourceMatchesProject(project, candidate.kind, source.mode)) { setError('请选择识别出的项目目录'); return }
    if (!isValidWebsiteProjectName(name.trim())) { setError('项目名称需为 1-64 个字符，不能包含路径字符'); return }
    if (needsPort && !isValidWebsitePort(port)) { setError('端口需为 1-65535 的整数'); return }
    if (config.target === 'service' && !config.command.trim() && !(candidate.kind === 'java' && source.mode === 'source')) { setError('请填写容器启动命令或采用建议'); return }
    if (!staticSite && candidate.entries.length > 1 && !config.entry) { setError('请选择项目入口'); return }
    const healthError = websiteHealthError(config.healthCheck)
    if (healthError) { setError(healthError); return }
    const chosen = {
      ...config, artifact: config.artifact?.trim(), command: staticSite ? '' : config.command.trim(),
      runtimeVersion: staticSite ? undefined : config.runtimeVersion,
      entry: staticSite ? undefined : config.entry,
      spaFallback: staticSite ? config.spaFallback : undefined,
      healthCheck: staticSite && config.healthCheck?.mode !== 'http' ? undefined : config.healthCheck,
      testSteps: advanced && customTests.trim() ? customTests.split('\n').filter(line => line.trim()) : undefined,
      buildSteps: advanced && customBuild.trim() ? customBuild.split('\n').filter(line => line.trim()) : undefined,
    }
    return submit(async () => {
      const input = project
        ? project.accessMode === 'direct' ? { mode: 'direct' as const } : { mode: 'domain' as const, domain: project.domain ?? '' }
        : await access.read()
      if (!currentSession()) throw new Error('当前会话已失效')
      return api.submit({
        sourceId: source.id, projectId: project?.id, requestId, name: name.trim(), port: needsPort ? port : undefined,
        note: note.trim() || undefined, access: input, config: chosen,
      })
    })
  }
  async function submit(start: () => Promise<WebsiteDeploymentTask>) {
    submitting.current = true
    setBusy(true)
    setError(undefined)
    try {
      const started = await start()
      if (!currentSession()) return
      setSubmitted(started)
      setConfig(started.config)
      useWebsiteDeploymentsStore.getState().put(started, gateway)
      setStep(3)
      access.resetFiles()
      useMessageStore.getState().notify({ tone: 'info', message: task ? '部署任务已继续' : `已提交项目 ${started.name} 的部署任务` })
    } catch (e) {
      if (!currentSession()) return
      setError(errorOf(e))
      useMessageStore.getState().notify({ tone: 'danger', message: errorOf(e) })
    } finally {
      submitting.current = false
      if (currentSession()) setBusy(false)
    }
  }
  const closeDialog = () => { abort.current?.abort(); if (currentSession() && source?.state === 'preparing') void api?.discardSource(source.id).catch(() => {}); close() }
  const waiting = task?.state === 'awaiting-config'
  const canRetry = task && (task.state === 'failed' || task.state === 'interrupted' || task.state === 'cancelled')
    && task.config.candidateId !== 'rollback' && task.projectStatus !== 'deleted'
    && (!!project || !task.projectId || task.projectStatus === 'not-created')
  const archiveError = step === 1 && sourceType === 'archive' && !file ? error : undefined
  const configuration = step === 2
  const warnings = configuration ? configurationWarning(source, config.candidateId) : ''
  const label = (id: string, text: string, children: React.ReactNode) => <div className="space-y-1"><label htmlFor={id} className="block text-xs font-medium text-fg-muted">{text}</label>{children}</div>
  const runtimeSelect = (field: 'buildVersion' | 'runtimeVersion', title: string) => <div className="space-y-1"><p id={`deploy-${field}-label`} className="text-xs font-medium text-fg-muted">{title}</p><SelectDropdown ariaLabel={title} items={entries.map((entry) => ({ value: entry.version, label: entry.version }))} value={config[field] ?? ''} fallbackLabel={catalogLoading ? '正在加载版本…' : '请选择精确版本'} onSelect={(value) => patch({ [field]: value })} fullWidth disabled={busy} search={{ ariaLabel: `搜索${title}`, placeholder: '搜索版本号（包含历史补丁）' }} /></div>

  return <Dialog.Root open onOpenChange={(open) => { if (!open) closeDialog() }}><Dialog.Portal>
    <Dialog.Overlay className="fixed inset-0 z-50 bg-overlay" />
    <Dialog.Content aria-describedby="deployment-description" onOpenAutoFocus={(event) => { event.preventDefault(); document.getElementById('deployment-description')?.focus() }} onPointerDownOutside={(e) => e.preventDefault()} onInteractOutside={(e) => e.preventDefault()} className="fixed left-1/2 top-1/2 z-[55] flex max-h-[calc(100dvh-2rem)] w-[min(38rem,calc(100vw-2rem))] -translate-x-1/2 -translate-y-1/2 flex-col overflow-hidden panel-surface shadow-2xl">
      <div className="flex shrink-0 items-center justify-between gap-3 px-4 pt-4 sm:px-5">
        <Dialog.Title className="min-w-0 text-base font-semibold wrap-anywhere">{existingTask && task ? `部署记录 · ${task.name}` : project ? `更新版本 · ${project.name}` : '添加项目'}</Dialog.Title>
        <DialogCloseButton />
      </div>
      <div className="shrink-0 border-b border-line px-2 py-3 sm:px-5">
        <Stepper ariaLabel="部署步骤" steps={DEPLOYMENT_STEPS} current={step - 1} className="auto-cols-fr"
          currentStatus={step === 3 && task ? WEBSITE_DEPLOYMENT_STATE_LABELS[task.state] : undefined}
          completed={step === 3 && task?.state === 'succeeded'}
          failed={step === 3 && (task?.state === 'failed' || task?.state === 'interrupted')} />
      </div>
      <ScrollArea label="部署表单" key={step}>
        <div className="space-y-4 p-4 sm:p-5">
          <Dialog.Description id="deployment-description" tabIndex={-1} className="text-xs leading-5 text-fg-muted">{step === 3 ? '任务记录与日志保留 30 天。' : '获取项目后确认配置。静态网站由宿主机 Caddy 托管。源码构建、Git 获取和动态服务需要 Docker。'}</Dialog.Description>
          {step === 1 && <>
            <ChipGroup ariaLabel="项目来源" value={sourceType} disabled={busy}
              onSelect={next => { if (next !== sourceType) { setError(undefined); setSourceType(next) } }}
              items={[{ value: 'archive', label: '上传压缩包' }, { value: 'git', label: 'Git 仓库' }]} />
            {sourceType === 'archive' ? (
              <AnimatedFileUpload id="deploy-archive" label="项目压缩包" accept={ARCHIVE_EXTENSIONS.join(',')}
                file={file} error={archiveError} disabled={busy} onFilesSelected={selectArchive}
                dropTitle={file ? '点击或拖入新压缩包以替换' : '拖入项目压缩包，或点击选择文件'}
                dropSubtitle="支持 ZIP、tar.gz、tgz，最大 512 MiB" />
            ) : <>
              {label('deploy-git', 'Git 地址（HTTPS）', <Input id="deploy-git" value={url} disabled={busy} placeholder="https://github.com/org/repo.git" onChange={(e) => setUrl(e.target.value)} />)}
              {label('deploy-ref', '分支、标签或提交（可选）', <Input id="deploy-ref" value={gitRef} disabled={busy} placeholder="留空使用远端默认分支" onChange={(e) => setGitRef(e.target.value)} />)}
              {label('deploy-token', '私有仓库令牌（可选）', <Input id="deploy-token" type="password" autoComplete="off" value={token} disabled={busy} placeholder="仅用于本次拉取，不保存或写入日志" onChange={(e) => setToken(e.target.value)} />)}
            </>}
            <div className="space-y-1.5">
              <p className="text-xs font-medium text-fg-muted">包内容</p>
              <RadioGroup name="deploy-mode" ariaLabel="包内容" options={PACKAGE_MODES} value={mode} onChange={setMode} disabled={busy} />
            </div>
            <p className="text-xs leading-5 text-fg-subtle">{sourceType === 'archive' && '解压后最多 2 GiB、10 万个条目。'}项目来源保留 24 小时。</p>
            {history && onOpenTask && <details className="border-t border-line pt-3">
              <summary className="cursor-pointer text-sm font-medium">最近部署记录</summary>
              <div className="mt-2 space-y-2">
                <p className="text-xs text-fg-muted">这里保留 30 天内尚未创建成功或已删除项目的记录。已有项目的记录可在详情中查看。</p>
                <DeploymentHistory tasks={history} onOpen={onOpenTask} disabled={busy} />
              </div>
            </details>}
            {busy && <p role="status" className="text-xs text-fg-muted">{sourceType === 'git' ? '正在拉取并识别项目…' : '正在上传、解压并识别项目…'}</p>}
          </>}
          {configuration && <>
            {source?.commit && <p className="break-all text-xs text-fg-muted">已固定提交：{source.commit}</p>}
            {warnings && <p role="status" className="whitespace-pre-line text-xs leading-5 text-warning wrap-anywhere">{warnings}</p>}
            <SelectDropdown ariaLabel="项目目录与构建工具" items={(source?.report?.candidates ?? []).filter(entry => websiteSourceMatchesProject(project, entry.kind, source?.mode ?? mode)).map((c) => ({ value: c.id, label: `${c.directory} · ${WEBSITE_PROJECT_KIND_LABELS[c.kind]} · ${TOOL_LABEL[c.tool]}` }))} value={config.candidateId} fallbackLabel="请选择项目目录与构建工具" onSelect={chooseCandidate} fullWidth disabled={busy} />
            {candidate && <>
              {label('deploy-name', '项目名称 *', <Input id="deploy-name" value={name} disabled={busy || !!project} onChange={(e) => setName(e.target.value)} placeholder="如 订单中心-api" />)}
              {runtimeKind && source?.mode === 'source' && runtimeSelect('buildVersion', candidate.kind === 'java' ? '构建 JDK 版本' : '构建运行时版本')}
              {(candidate.kind === 'node' || candidate.kind === 'html') && <SelectDropdown ariaLabel="部署目标" items={candidate.kind === 'html' ? [{ value: 'static', label: '静态网站 · Caddy' }] : [{ value: 'service', label: 'Node 服务' }, { value: 'static', label: '静态网站 · Caddy' }]} value={config.target} onSelect={(target) => patch({ target, artifact: '', command: '', healthCheck: undefined, spaFallback: undefined })} fullWidth disabled={busy || !!project} />}
              {runtimeKind && config.target === 'service' && runtimeSelect('runtimeVersion', candidate.kind === 'java' ? '运行 JRE 版本' : '运行时版本')}
              {staticSite && <div className="space-y-2 text-xs text-fg-muted">
                <div className="flex items-center justify-between gap-2">
                  <span>单页应用</span>
                  <ToggleSwitch label="单页应用" checked={!!config.spaFallback} disabled={busy} onCheckedChange={spaFallback => patch({ spaFallback })} />
                </div>
                <p>开启后，未匹配的页面导航返回首页，缺失的资源和 API 仍返回 404。</p>
                {access.mode === 'domain' && <p>域名共用 Caddy 的 HTTPS 端口，无需独立端口。</p>}
                {!access.available && <p role="alert" className="text-warning">请先恢复 Caddy 管理通道。</p>}
              </div>}
              {candidate.requiredVersion && <p className="text-xs text-fg-muted">项目声明版本要求：{candidate.requiredVersion}</p>}
              {!staticSite && (candidate.entries.length > 0 ? <SelectDropdown ariaLabel="项目入口或主类" items={candidate.entries.map((entry) => ({ value: entry, label: entry }))} value={config.entry ?? ''} fallbackLabel="请选择入口（多个入口必须选择）" onSelect={(entry) => patch({ entry })} fullWidth disabled={busy} /> : label('deploy-entry', candidate.kind === 'java' ? '主类（非可执行 JAR 必填）' : '项目入口（可选）', <Input id="deploy-entry" value={config.entry ?? ''} disabled={busy} onChange={(e) => patch({ entry: e.target.value })} placeholder={candidate.kind === 'java' ? '如 com.example.Main' : '无法自动识别时补充入口'} />))}
              {source?.mode === 'source' && <div className="rounded-lg border border-line p-3 text-xs"><p>测试：{candidate.testSteps.length ? candidate.testSteps.join(' → ') : '未发现测试'}</p><p className="mt-2">构建：{candidate.buildSteps.join(' → ') || '无需构建'}</p><p className="mt-2">构建工具：{TOOL_LABEL[candidate.tool]}{candidate.wrapper ? ' · 项目 Wrapper' : ''}{config.toolVersion ? ` ${config.toolVersion}` : ''}</p></div>}
              {label('deploy-artifact', '产物位置（可选）', <Input id="deploy-artifact" value={config.artifact ?? ''} onChange={(e) => patch({ artifact: e.target.value })} placeholder={candidate.artifacts.join(' / ') || '自动查找；多产物时暂停等待选择'} disabled={busy} />)}
              {needsPort && label('deploy-port', '端口 *', <Input id="deploy-port" inputMode="numeric" value={port} disabled={busy || !!project} onChange={(e) => setPort(Number(e.target.value.replace(/\D/g, '')))} />)}
              {config.target === 'service' && <>
                {label('deploy-command', '启动命令 *', <Input id="deploy-command" value={config.command} disabled={busy} placeholder={candidate.suggestedCommand || '填写项目实际启动命令；Java 可在构建后确认'} onChange={(e) => patch({ command: e.target.value })} />)}
                {candidate.suggestedCommand && <Button variant="outline" type="button" className={BUTTON} disabled={busy} onClick={() => patch({ command: candidate.suggestedCommand })}>采用建议</Button>}
                <p className="text-xs text-fg-subtle">服务需监听容器内的 0.0.0.0:{port}；启动命令作为参数执行。普通 JAR 根据清单、主类与依赖确定启动方式。</p>
              </>}
              <fieldset className="space-y-2" disabled={busy}>
                <legend className="text-xs font-medium text-fg-muted">就绪检查</legend>
                {staticSite ? <>
                  <p className="text-xs text-fg-muted">始终核对 Caddy 路由和首页内容。</p>
                  <div className="flex items-center justify-between gap-2 text-sm">
                    <span>追加 HTTP 检查</span>
                    <ToggleSwitch label="追加 HTTP 检查" checked={config.healthCheck?.mode === 'http'} disabled={busy}
                      onCheckedChange={enabled => patch({ healthCheck: enabled ? { mode: 'http', path: '/', expectedStatus: 200, timeoutSeconds: 30 } : undefined })} />
                  </div>
                </> : <SelectDropdown ariaLabel="就绪检查方式" items={[{ value: 'tcp', label: 'TCP 端口检查' }, { value: 'http', label: 'HTTP 检查' }]}
                  value={config.healthCheck?.mode ?? 'tcp'} fullWidth disabled={busy}
                  onSelect={mode => patch({ healthCheck: mode === 'http' ? { mode, path: '/', expectedStatus: 200, timeoutSeconds: 30 } : { mode: 'tcp' } })} />}
                {config.healthCheck?.mode === 'http' ? <>
                  {label('health-path', '检查路径', <Input id="health-path" value={config.healthCheck.path} placeholder="/health"
                    onChange={e => patchHealth({ path: e.target.value })} />)}
                  <div className="grid gap-2 sm:grid-cols-2">
                    {label('health-status', '期望状态码（200–499）', <Input id="health-status" inputMode="numeric" value={config.healthCheck.expectedStatus || ''}
                      onChange={e => patchHealth({ expectedStatus: Number(e.target.value.replace(/\D/g, '')) })} />)}
                    {label('health-timeout', '超时秒数（5–120）', <Input id="health-timeout" inputMode="numeric" value={config.healthCheck.timeoutSeconds || ''}
                      onChange={e => patchHealth({ timeoutSeconds: Number(e.target.value.replace(/\D/g, '')) })} />)}
                  </div>
                  <p className="text-xs text-fg-subtle">{staticSite ? '通过 Caddy' : '通过容器内部端口'}请求指定路径，更新时检查失败会自动恢复上一版本。</p>
                </> : !staticSite && <p className="text-xs text-fg-subtle">仅确认 TCP 端口可连接，HTTP 响应异常也可能通过检查。</p>}
                {project && <p className="text-xs text-warning">切换版本时可能短暂中断访问。</p>}
              </fieldset>
              {!project && (access.available || access.mode === 'domain') && <WebsiteAccessFields access={access} disabled={busy} />}
              {label('deploy-note', '备注（可选）', <Input id="deploy-note" value={note} onChange={(e) => setNote(e.target.value)} disabled={busy} />)}
              {source?.mode === 'source' && candidate.kind !== 'html' && <>
                <Button variant="link" type="button" className="text-xs text-fg-muted underline underline-offset-4" aria-expanded={advanced} onClick={() => setAdvanced((old) => !old)}>高级构建配置</Button>
                {advanced && <div className="space-y-3">
                  <div className="flex items-center justify-between gap-3 text-sm">
                    <span>明确跳过测试（将记录跳过原因）</span>
                    <ToggleSwitch label="明确跳过测试（将记录跳过原因）" checked={config.skipTests} onCheckedChange={skipTests => patch({ skipTests })} disabled={busy} />
                  </div>
                  {!candidate.wrapper && TOOL_DEFAULT[candidate.tool] && label('deploy-tool', '构建工具精确版本', <Input id="deploy-tool" value={config.toolVersion ?? ''} onChange={(e) => patch({ toolVersion: e.target.value })} />)}
                  {label('deploy-tests', '自定义测试步骤（每行一个命令）', <Textarea id="deploy-tests" value={customTests} onChange={(e) => setCustomTests(e.target.value)} placeholder="留空使用识别出的测试" />)}
                  {label('deploy-build', '自定义构建步骤（每行一个命令）', <Textarea id="deploy-build" value={customBuild} onChange={(e) => setCustomBuild(e.target.value)} placeholder="留空使用识别出的构建步骤" />)}
                  <p className="text-xs text-fg-subtle">步骤只在该任务的非特权构建容器内执行，默认 2 CPU / 2 GiB，20 分钟超时。</p>
                </div>}
              </>}
            </>}
          </>}
          {step === 3 && task && <>
            <DeploymentStatus task={task} />
            {task.state === 'unknown' && <div className="space-y-2">
              <p role="alert" className="text-sm text-warning">请查看错误和日志。面板重启后会再次核实路由、容器清理及版本恢复结果，确认前已暂停该项目的变更。</p>
              <Button type="button" variant="outline" onClick={() => void useWebsiteDeploymentsStore.getState().load(gateway)}>刷新核实结果</Button>
            </div>}
            {!!task.phases?.length && <ul aria-label="部署阶段" className="space-y-1 text-xs">
              {task.phases.map((phase, i) => <li className="flex justify-between gap-2" key={i}>
                <span>{phase.name}</span>
                <span className={phase.result === 'failed' ? 'text-danger' : 'text-fg-muted'}>
                  {{ passed: '完成', failed: '失败', skipped: '跳过', cancelled: '取消', 'awaiting-config': '需补充配置' }[phase.result]} · {phase.durationMs} ms
                </span>
              </li>)}
            </ul>}
            {waiting && <div className="space-y-3">
              {task.artifacts?.length ? <SelectDropdown ariaLabel="部署产物" items={task.artifacts.map(artifact => ({ value: artifact, label: artifact }))}
                value={task.artifacts.length === 1 ? task.artifacts[0]! : config.artifact ?? ''}
                fallbackLabel="请选择构建产物" onSelect={artifact => patch({ artifact })} fullWidth disabled={busy} />
                : label('deploy-artifact', '工作区内的产物路径 *', <Input id="deploy-artifact" value={config.artifact ?? ''} disabled={busy} onChange={event => patch({ artifact: event.target.value })} />)}
              {config.target === 'service' && <>
                {label('deploy-entry', '项目入口或主类（可选）', <Input id="deploy-entry" value={config.entry ?? ''} disabled={busy} onChange={event => patch({ entry: event.target.value })} />)}
                {label('deploy-command', '启动命令 *', <Input id="deploy-command" value={config.command} disabled={busy} onChange={event => patch({ command: event.target.value })} />)}
                {task.suggestedCommand && <Button variant="outline" type="button" disabled={busy} onClick={() => patch({ command: task.suggestedCommand })}>采用建议</Button>}
              </>}
            </div>}
            <p className="text-xs text-fg-muted">{task.testResult === 'failed' && !task.phases?.length ? '测试或构建未完成，请查看日志' : TEST_LABEL[task.testResult]}</p>
            {task.buildImage && <p className="break-all text-xs text-fg-muted">构建镜像：{task.buildImage}</p>}
            {task.runtimeImage && <p className="break-all text-xs text-fg-muted">运行镜像：{task.runtimeImage}</p>}
            {task.error && <p role="alert" className="text-xs text-danger">{task.error}</p>}
            {logError && <p role="alert" className="text-xs text-danger">{logError}</p>}
            <pre role="log" aria-label="部署日志" tabIndex={0} className="max-h-64 overflow-auto whitespace-pre-wrap break-all rounded-lg border border-line bg-surface p-3 font-mono text-xs text-fg-muted">{logs || '等待任务日志…'}</pre>
            {websiteDeploymentIsActive(task.state) && <p className="text-xs text-fg-subtle">关闭窗口后任务仍会在后台继续。可从项目卡片查看进度，刷新页面不会重复提交。</p>}
          </>}
          {error && !archiveError && <p role="alert" className="text-xs text-danger">{error}</p>}
          {showCatalog && catalog?.stale && <p role="status" className="text-xs text-warning">{catalog.detail || '使用已获取的版本目录缓存'} · 缓存时间 {new Date(catalog.fetchedAt).toLocaleString()}</p>}
          {showCatalog && catalogError && <div role="alert" className="text-xs text-danger">{catalogError}<Button variant="outline" type="button" className={`${BUTTON} ml-2`} onClick={() => setCatalogAttempt((old) => old + 1)}>重试版本目录</Button></div>}
        </div>
      </ScrollArea>
      <div className="flex shrink-0 flex-wrap justify-end gap-2 border-t border-line px-4 py-3 empty:hidden sm:px-5">
        {step === 1 && busy && <Button variant="outline" type="button" className={BUTTON} onClick={() => { abort.current?.abort(); if (source?.id) void api?.discardSource(source.id).catch(() => {}) }}>取消准备</Button>}
        {step === 1 && <Button variant="primary" type="button" isLoading={busy} disabled={!api} onClick={() => void prepare()}>{busy ? '准备中…' : '获取并识别'}</Button>}
        {step === 2 && <>
          <Button variant="outline" type="button" disabled={busy} onClick={() => {
            setError(undefined)
            access.resetFiles()
            setStep(1)
          }}>返回来源</Button>
          <Button variant="primary" type="button" isLoading={busy} loadingText="正在提交…"
            disabled={!candidate || access.blocked || (needsCatalog && !catalog)} onClick={() => void deploy()}>
            {project ? '更新版本' : '添加并部署'}
          </Button>
        </>}
        {step === 3 && waiting && <Button variant="primary" type="button" disabled={cancelling} isLoading={busy} onClick={() => void deploy()}>保存并继续</Button>}
        {step === 3 && task && deploymentCancellable(task) && <CancelDeployment task={task} disabled={busy} />}
        {step === 3 && canRetry && <Button variant="outline" type="button" isLoading={retrying} onClick={() => setRetrying(true)}>重新配置</Button>}
      </div>
    </Dialog.Content>
  </Dialog.Portal></Dialog.Root>
}
