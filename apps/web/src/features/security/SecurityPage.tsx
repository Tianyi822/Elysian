import { useEffect } from 'react'
import { useSearchParams } from 'react-router'
import { SECURITY_TABS, useSecurityStore, type SecurityTab } from '../../stores/securityStore'
import { FirewallPanel } from './FirewallPanel'
import { SshPanel } from './SshPanel'
import { UsersPanel } from './UsersPanel'

/** 安全区页面：按顶栏页签渲染对应面板。 */
export function SecurityPage() {
  const [query, setQuery] = useSearchParams()
  const storedTab = useSecurityStore((s) => s.tab)
  const requestedTab = SECURITY_TABS.find(item => item.value === query.get('tab'))?.value
  useEffect(() => {
    if (!requestedTab) return
    useSecurityStore.getState().setTab(requestedTab as SecurityTab)
    setQuery(current => {
      if (!current.has('tab')) return current
      const updated = new URLSearchParams(current)
      updated.delete('tab')
      return updated
    }, { replace: true })
  }, [requestedTab, setQuery])
  const tab = requestedTab ?? storedTab

  if (tab === 'ssh') {
    return <SshPanel />
  }
  if (tab === 'users') {
    return <UsersPanel />
  }
  return <FirewallPanel />
}
