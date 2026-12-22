import { useState } from 'react'
import { isValidWebsitePort, isValidWebsiteDomain, type WebsiteAccessInput, type WebsiteProject } from '@elysian/contracts'
import { Input } from '../../components/easyui/Form'
import { SelectDropdown } from '../../components/SelectDropdown'
import { accessConfigEntryVisible, useDependencyProbeStore } from '../../stores/dependencyProbeStore'
import { useWebsitesStore } from '../../stores/websitesStore'

/** 文件仅留在本次表单，保存时读取同一次选择的证书与私钥。 */
export function useWebsiteAccess(project?: WebsiteProject, staticSite = project?.deploymentTarget === 'static') {
  const ready = useDependencyProbeStore(s => staticSite ? s.status === 'ready' && s.report?.caddy.state === 'ok' : accessConfigEntryVisible(s.report, s.status))
  const proxy = useWebsitesStore(s => s.proxyStatus)
  const available = ready && proxy.state === 'active'
  const [port, setPort] = useState('')
  const editPort = staticSite && !!project && project.accessMode === 'domain'
  const [mode, setMode] = useState(project?.accessMode ?? 'direct')
  const [domain, setDomain] = useState(project?.domain ?? '')
  const [fileVersion, setFileVersion] = useState(0)
  const [certificate, setCertificate] = useState<File>()
  const [privateKey, setPrivateKey] = useState<File>()
  const normalized = domain.trim().toLowerCase()
  const invalid = mode === 'domain' ? !isValidWebsiteDomain(normalized) : editPort && !isValidWebsitePort(Number(port))
  const blocked = !available && (staticSite || mode === 'domain' || project?.accessMode === 'domain')
  const changed = mode !== project?.accessMode || (mode === 'domain' &&
    (normalized !== project?.domain || !!certificate || !!privateKey))

  function resetFiles() {
    setFileVersion(value => value + 1)
    setCertificate(undefined)
    setPrivateKey(undefined)
  }

  async function read(): Promise<WebsiteAccessInput> {
    if (blocked) throw new Error('站点路由需要 Caddy 回收或下发，请重新检测后保存。')
    if (mode === 'direct') {
      if (invalid) throw new Error('请填写有效的直连端口')
      return editPort ? { mode, port: Number(port) } : { mode }
    }
    if (invalid) throw new Error('域名无效，请填写 www.example.com 形式')
    if (!certificate && !privateKey && project?.certificate) return { mode, domain: normalized }
    if (!certificate || !privateKey) throw new Error('请同时上传公开 CA 证书链和私钥')
    if (certificate.size > 256 * 1024 || privateKey.size > 256 * 1024) throw new Error('单个证书或私钥文件不能超过 256 KiB')
    const [certificatePem, privateKeyPem] = await Promise.all([certificate.text(), privateKey.text()])
    if (!certificatePem.trim() || !privateKeyPem.trim()) throw new Error('证书链或私钥文件为空')
    return { mode, domain: normalized, certificatePem, privateKeyPem }
  }

  return {
    available, blocked, invalid, changed, editPort, port, setPort, mode, setMode, domain, setDomain, normalized,
    fileVersion, setCertificate, setPrivateKey, resetFiles, read,
  }
}

export function WebsiteAccessFields({ access, project, disabled, onEdit }: {
  access: ReturnType<typeof useWebsiteAccess>
  project?: WebsiteProject
  disabled: boolean
  onEdit?: () => void
}) {
  const { mode, domain, invalid } = access
  return (
    <div className="space-y-3">
      <SelectDropdown ariaLabel="访问方式" items={[
        { value: 'direct', label: 'IP＋端口直连 · HTTP' },
        { value: 'domain', label: '域名访问 · HTTPS' },
      ]} value={mode} onSelect={next => {
        if (next !== mode) {
          access.setMode(next)
          access.resetFiles()
          onEdit?.()
        }
      }} fullWidth disabled={disabled} />
      {mode === 'direct' && access.editPort && <label className="block space-y-1 text-xs text-fg-muted">
        <span>直连端口 *</span>
        <Input inputMode="numeric" value={access.port} placeholder="1–65535" disabled={disabled}
          onChange={event => { access.setPort(event.target.value.replace(/\D/g, '')); onEdit?.() }} />
      </label>}
      {mode === 'domain' && <>
        <label className="block space-y-1 text-xs text-fg-muted">
          <span>访问域名 *</span>
          <Input value={domain} placeholder="www.example.com" disabled={disabled}
            onChange={event => { access.setDomain(event.target.value); onEdit?.() }} />
        </label>
        {domain && invalid && <p className="text-xs text-danger">域名格式无效</p>}
        <p className="text-xs text-fg-muted">{project?.certificate
          ? '不更换证书可留空。更换域名时，原证书必须覆盖新域名。'
          : '请上传公开 CA 签发的 PEM 证书链及配对私钥。'}</p>
        <div className="grid gap-3 sm:grid-cols-2">
          <label className="min-w-0 text-xs text-fg-muted">PEM 证书链
            <input type="file" accept=".pem,.crt,.cer" className="mt-1 block w-full" disabled={disabled}
              key={access.fileVersion} onChange={event => { access.setCertificate(event.target.files?.[0]); onEdit?.() }} />
          </label>
          <label className="min-w-0 text-xs text-fg-muted">PEM 私钥
            <input type="file" accept=".pem,.key" className="mt-1 block w-full" disabled={disabled}
              key={access.fileVersion} onChange={event => { access.setPrivateKey(event.target.files?.[0]); onEdit?.() }} />
          </label>
        </div>
      </>}
      {access.blocked && <p className="text-xs text-warning">站点路由需要 Caddy 回收或下发，通道恢复后可保存。</p>}
    </div>
  )
}
