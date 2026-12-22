import * as Dialog from '@radix-ui/react-dialog'
import { useState } from 'react'
import type { WebsiteProject } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { Button } from '../../components/Button'
import { ChipGroup } from '../../components/ChipGroup'
import { DialogCloseButton } from '../../components/DialogSurface'
import { Input } from '../../components/easyui/Form'
import { ScrollArea } from '../../components/ScrollArea'
import { useDependencyProbeStore } from '../../stores/dependencyProbeStore'
import { useMessageStore } from '../../stores/messageStore'
import { useWebsitesStore } from '../../stores/websitesStore'
import { captureAuthGeneration } from '../../utils/authGeneration'
import { messageOf } from '../../utils/errorMessage'
import { useWebsiteAccess, WebsiteAccessFields } from './WebsiteAccessFields'

function statusLabel(project: WebsiteProject) {
  if (project.accessMode === 'direct') return 'IP＋端口直连'
  if (!project.routeApplied || !project.certificate?.applied) return '待下发'
  return project.runState === 'stopped' ? '路由和证书已下发，项目未运行' : '路由和证书已下发'
}

export function WebsitesSettingsDialog({ project }: { project: WebsiteProject }) {
  const gateway = useGateway()
  const error = useWebsitesStore(s => s.settingsError)
  const saving = useWebsitesStore(s => s.saving)
  const closeSettings = useWebsitesStore(s => s.closeSettings)
  const saveSettings = useWebsitesStore(s => s.saveSettings)
  const saveAccess = useWebsitesStore(s => s.saveAccess)
  const load = useWebsitesStore(s => s.load)
  const proxy = useWebsitesStore(s => s.proxyStatus)
  const report = useDependencyProbeStore(s => s.report)
  const rechecking = useDependencyProbeStore(s => s.rechecking)
  const recheck = useDependencyProbeStore(s => s.recheck)

  const [tab, setTab] = useState<'basic' | 'access'>('basic')
  const [note, setNote] = useState(project.note ?? '')
  const [expiryDate, setExpiryDate] = useState(project.expiryAt?.slice(0, 10) ?? '')
  const [command, setCommand] = useState(project.deployCommand ?? '')
  const access = useWebsiteAccess(project)
  const [accessError, setAccessError] = useState<string>()
  const [result, setResult] = useState<WebsiteProject>()
  const [savingAccess, setSavingAccess] = useState(false)
  const busy = saving || savingAccess
  const service = project.kind !== 'html' && project.deploymentTarget !== 'static'
  const basic = tab === 'basic'

  function clearFeedback() {
    setAccessError(undefined)
    setResult(undefined)
  }

  async function submitAccess() {
    if (busy || !access.changed || access.blocked) return
    const auth = captureAuthGeneration()
    const current = () => auth === captureAuthGeneration() && useWebsitesStore.getState().settingsTarget?.id === project.id
    setSavingAccess(true)
    clearFeedback()
    try {
      const input = await access.read()
      if (!current()) return
      const updated = await saveAccess(gateway, project.id, input)
      if (!updated || !current()) return
      setResult(updated)
      access.setMode(updated.accessMode)
      access.setDomain(updated.domain ?? '')
      access.resetFiles()
    } catch (cause) {
      if (!current()) return
      const message = messageOf(cause, '访问配置保存失败')
      setAccessError(message)
      useMessageStore.getState().notify({ tone: 'danger', message })
    } finally {
      if (current()) setSavingAccess(false)
    }
  }

  function submitBasic() {
    void saveSettings(gateway, project.id, {
      note: note.trim() || null, expiryAt: expiryDate || null,
      ...(service ? { command: command.trim() } : {}),
    })
  }

  return (
    <Dialog.Root open onOpenChange={next => { if (!next && !busy) closeSettings() }}>
      <Dialog.Portal>
        <Dialog.Overlay className="fixed inset-0 z-50 bg-overlay" />
        <Dialog.Content aria-describedby={undefined}
          onPointerDownOutside={event => event.preventDefault()}
          onInteractOutside={event => event.preventDefault()}
          className="fixed left-1/2 top-1/2 z-[55] flex max-h-[calc(100dvh-2rem)] w-[min(34rem,calc(100vw-2rem))] -translate-x-1/2 -translate-y-1/2 flex-col overflow-hidden panel-surface shadow-2xl">
          <div className="shrink-0 space-y-3 border-b border-line px-5 py-4">
            <div className="flex items-center justify-between gap-3">
              <Dialog.Title className="min-w-0 text-base font-semibold wrap-anywhere">设置项目 {project.name}</Dialog.Title>
              <DialogCloseButton tooltip={false} disabled={busy} />
            </div>
            <ChipGroup ariaLabel="项目设置" value={tab} onSelect={setTab} disabled={busy}
              items={[{ value: 'basic', label: '基础设置' }, { value: 'access', label: '访问设置' }]} />
          </div>
          <ScrollArea label="项目设置表单">
            <div hidden={!basic} className="space-y-4 p-5 text-xs text-fg-muted">
              <label className="block space-y-1">
                <span>备注</span>
                <Input disabled={busy} value={note} onChange={event => setNote(event.target.value)} placeholder="选填，说明这个项目的用途" />
              </label>
              <div>
                <label className="block space-y-1">
                  <span>到期时间</span>
                  <Input type="date" disabled={busy} value={expiryDate} onChange={event => setExpiryDate(event.target.value)} />
                </label>
                <p className="mt-1 text-fg-subtle">清空日期表示长期有效。</p>
              </div>
              {service && <div>
                <label className="block space-y-1">
                  <span>容器启动命令</span>
                  <Input disabled={busy} value={command} onChange={event => setCommand(event.target.value)} />
                </label>
                <p className="mt-1 text-fg-subtle">修改命令会重建容器，运行中的项目会短暂停机。服务需监听容器内的 0.0.0.0。</p>
              </div>}
              {error && <p role="alert" className="text-danger">{error}</p>}
            </div>
            <div hidden={basic} className="space-y-4 p-5 text-xs leading-5 text-fg-muted">
              <div className="flex flex-wrap items-center justify-between gap-2">
                {access.available ? <span>Caddy 管理通道已连接</span> : <>
                  <span className="text-warning">Caddy 管理通道异常，{proxy.detail || report?.caddy.detail || '请重新检测'}</span>
                  <Button variant="outline" type="button" disabled={busy} isLoading={rechecking}
                    onClick={() => void recheck(gateway).then(fresh => fresh && load(gateway))}>重新检测</Button>
                </>}
              </div>
              <WebsiteAccessFields access={access} project={project} disabled={busy} onEdit={clearFeedback} />
              {project.certificate && <p>当前证书有效至 {project.certificate.notAfter.slice(0, 10)}</p>}
              {access.mode !== project.accessMode && <p className="text-warning">{service ? '切换访问方式需要重建容器，运行中的项目会短暂停机。' : '保存后将切换 Caddy 路由，原访问地址将失效。'}</p>}
              <div className="space-y-1 rounded-lg border border-line p-3 wrap-anywhere">
                <p>当前访问状态 · {statusLabel(project)}</p>
                {access.mode === 'direct' ? <>
                  <p className="text-fg">http://服务器IP:{project.port ?? access.port} → {project.name} {service ? '容器' : '静态目录'}</p>
                  <p>宿主端口 {project.port ?? access.port} 将绑定所有网卡，并在防火墙中开放。请核对公网 IP 和端口可达性。</p>
                </> : <>
                  <p className="text-fg">https://{access.normalized || '域名'} → Caddy → {project.name} {service ? '容器' : '静态目录（无独立端口）'}</p>
                  <p>请核对公网 IP、DNS 指向和宿主 Caddy 的 80/443 端口。</p>
                </>}
              </div>
              {accessError && <p role="alert" className="text-danger">{accessError}</p>}
              {result && <p role="status" className="text-success">已保存，{statusLabel(result)}。{result.accessMode === 'domain' && '请在证书到期前重新上传。'}</p>}
            </div>
          </ScrollArea>
          <div className="flex shrink-0 items-center justify-end gap-2 border-t border-line px-5 py-3">
            <Button variant="outline" type="button" disabled={busy} onClick={closeSettings}>取消</Button>
            {basic ? <Button type="button" isLoading={saving} onClick={submitBasic}>保存修改</Button>
              : <Button type="button" isLoading={savingAccess} disabled={!access.changed || access.invalid || access.blocked}
                onClick={() => void submitAccess()}>保存访问配置</Button>}
          </div>
        </Dialog.Content>
      </Dialog.Portal>
    </Dialog.Root>
  )
}
