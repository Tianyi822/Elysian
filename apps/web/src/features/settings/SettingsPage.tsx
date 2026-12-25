import { Navigate, useSearchParams } from 'react-router'
import { useAgentExtensionsStore } from '../../stores/agentExtensionsStore'
import { useEffect, useState } from 'react'
import { useSessionStore } from '../../stores/sessionStore'
import { RequireArea } from '../../app/RequireArea'
import { SETTINGS_TABS, useSettingsTab, type SettingsTab } from './settingsTabs'
import { deferredView } from '../../components/deferredView'

const PanelMaintenanceSettings = deferredView(() => import('./PanelMaintenanceSettings').then(m => m.PanelMaintenanceSettings))
const ModelSettingsSection = deferredView(() => import('./ModelSettingsSection').then(m => m.ModelSettingsSection))
const AccountSecuritySettings = deferredView(() => import('./AccountSecuritySettings').then(m => m.AccountSecuritySettings))
const ExtensionSettingsSection = deferredView(() => import('./ExtensionSettingsSection').then(m => m.ExtensionSettingsSection))

/** 访问过的页签保持挂载：保存表单草稿，维护任务切换页签后继续轮询。 */
export function SettingsPage() {
  const { tab } = useSettingsTab()
  const [params] = useSearchParams()
  useEffect(() => {
    const unsubscribe = useSessionStore.subscribe((state, previous) => {
      if (state.phase !== previous.phase && state.phase !== 'authed') { useAgentExtensionsStore.getState().reset() }
    })
    return () => { unsubscribe(); useAgentExtensionsStore.getState().reset() }
  }, [])
  const [visited, setVisited] = useState<ReadonlySet<SettingsTab>>(() => new Set([tab]))
  useEffect(() => { setVisited((current) => current.has(tab) ? current : new Set([...current, tab])) }, [tab])
  if (params.get('tab') === 'execution' || params.get('tab') === 'grants') return <Navigate to="/agent" replace />
  return <div className="min-w-0">
    {SETTINGS_TABS.map((item) => (visited.has(item.value) || tab === item.value) ? (
      <div key={item.value} className={tab === item.value ? 'block' : 'hidden'}>
        {item.value === 'models' ? <RequireArea area="agent" title="模型配置"><ModelSettingsSection active={tab === 'models'} /></RequireArea> : null}
        {item.value === 'mcp' || item.value === 'skills' ? <RequireArea area="agent" title={item.label}><ExtensionSettingsSection kind={item.value} active={tab === item.value} /></RequireArea> : null}
        {item.value === 'account' ? <AccountSecuritySettings /> : null}
        {item.value === 'maintenance' ? <div className="max-w-3xl space-y-5"><PanelMaintenanceSettings /></div> : null}
      </div>
    ) : null)}
  </div>
}
