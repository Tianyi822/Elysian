import type { WebsiteProject, WebsiteProjectKind, WebsiteAccessInput } from './websites.ts'

/** 来源不含认证凭据；Git 实际提交在准备完成后固定。 */
export type WebsiteSource = {
  id: string; type: 'archive' | 'git'; mode: 'source' | 'artifact'
  state: 'preparing' | 'ready' | 'failed' | 'interrupted'; name: string
  gitUrl?: string; ref?: string; commit?: string
  createdAt: string; expiresAt: string; error?: string
  report?: WebsiteAnalysisReport
}
export type WebsiteBuildTool = 'javac' | 'maven' | 'gradle' | 'npm' | 'pnpm' | 'yarn' | 'bun' | 'go' | 'pip' | 'uv' | 'poetry' | 'static' | 'artifact'
export type WebsiteDeploymentTarget = 'service' | 'static'
export type WebsiteProjectCandidate = {
  id: string; directory: string; kind: WebsiteProjectKind; tool: WebsiteBuildTool
  toolVersion?: string; wrapper: boolean; entries: readonly string[]
  testSteps: readonly string[]; buildSteps: readonly string[]
  artifacts: readonly string[]; suggestedCommand: string; warnings: readonly string[]
  requiredVersion?: string
}
export function websiteSourceMatchesProject(project: WebsiteProject | undefined, kind: WebsiteProjectKind, mode: WebsiteSource['mode']): boolean {
  return !project || project.kind === kind
    || (project.deploymentTarget === 'static' && project.kind === 'node' && kind === 'html' && mode === 'artifact')
}

export type WebsiteAnalysisReport = { candidates: readonly WebsiteProjectCandidate[]; warnings: readonly string[] }
export type WebsiteHealthCheck =
  | { mode: 'tcp' }
  | { mode: 'http'; path: string; expectedStatus: number; timeoutSeconds: number }

export function websiteHealthError(check?: WebsiteHealthCheck): string | undefined {
  if (!check || check.mode === 'tcp') return
  if (check.mode !== 'http') return '就绪检查仅支持 TCP 和 HTTP'
  const { path, expectedStatus, timeoutSeconds } = check
  if (typeof path !== 'string' || !path.startsWith('/') || /^\/(?:\/|%2f)/i.test(path)
    || /[\\#\s]|%0[ad0]|%5c|%(?![\da-f]{2})/i.test(path) || new TextEncoder().encode(path).length > 1024) {
    return '请填写以单个 / 开头的站内检查路径'
  }
  if (!Number.isInteger(expectedStatus) || expectedStatus < 200 || expectedStatus > 499) return '期望状态码须为 200–499 之间的整数'
  if (!Number.isInteger(timeoutSeconds) || timeoutSeconds < 5 || timeoutSeconds > 120) return 'HTTP 检查超时须为 5–120 秒之间的整数'
}

/** 所有自定义步骤仅在一次性非特权构建容器内执行。 */
export type WebsiteBuildConfig = {
  spaFallback?: boolean
  healthCheck?: WebsiteHealthCheck
  candidateId: string; buildVersion?: string; runtimeVersion?: string
  toolVersion?: string; entry?: string; artifact?: string
  target: WebsiteDeploymentTarget; command: string; skipTests: boolean
  testSteps?: readonly string[]; buildSteps?: readonly string[]
}
export type WebsiteDeploymentInput = {
  sourceId: string; projectId?: string; requestId: string
  name: string; port?: number; note?: string; access: WebsiteAccessInput
  config: WebsiteBuildConfig
}
export type WebsiteDeploymentState = 'queued' | 'building' | 'awaiting-config' | 'publishing' | 'succeeded' | 'failed' | 'cancelled' | 'interrupted' | 'unknown'
export const WEBSITE_DEPLOYMENT_STATE_LABELS: Record<WebsiteDeploymentState, string> = {
  queued: '等待构建', building: '测试与构建', 'awaiting-config': '等待补充配置', publishing: '发布与就绪检查',
  succeeded: '部署成功', failed: '部署失败', cancelled: '已取消', interrupted: '重启中断', unknown: '清理或恢复结果未确认',
}
export type WebsiteRelease = {
  spaFallback?: boolean
  healthCheck?: WebsiteHealthCheck
  id: string; createdAt: string; sourceId: string; commit?: string
  directory: string; target: WebsiteDeploymentTarget
  buildImage?: string; runtimeImage?: string | null; buildVersion?: string; runtimeVersion?: string
  command?: string | null; containerId?: string | null; containerName?: string | null
}
export type WebsiteDeploymentTask = {
  readonly projectStatus?: 'present' | 'deleted' | 'not-created'
  id: string; sourceId: string; projectId?: string; name: string; port?: number
  state: WebsiteDeploymentState; stage: string; createdAt: string; updatedAt: string
  config: WebsiteBuildConfig; buildImage?: string; runtimeImage?: string
  error?: string; testResult: 'pending' | 'passed' | 'failed' | 'absent' | 'skipped' | 'unknown'
  phases?: readonly { name: string; result: 'passed' | 'failed' | 'cancelled' | 'skipped' | 'awaiting-config'; durationMs: number }[]
  artifacts?: readonly string[]; suggestedCommand?: string; release?: WebsiteRelease
}
export type WebsiteDeploymentLogs = { lines: readonly string[]; next: number; total: number }
export type WebsiteGitSourceInput = { url: string; ref?: string; token?: string; mode: 'source' | 'artifact' }
export function websiteDeploymentIsActive(state: WebsiteDeploymentState): boolean {
  return state === 'queued' || state === 'building' || state === 'publishing'
}
