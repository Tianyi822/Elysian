import { render, screen } from '@testing-library/react'
import * as Tooltip from '@radix-ui/react-tooltip'
import { MemoryRouter } from 'react-router'
import { beforeEach, describe, expect, it } from 'vitest'
import type { WebsiteProject } from '@elysian/contracts'
import { GatewayProvider } from '../../adapters/GatewayProvider'
import { createMockGateway } from '../../adapters/mock/gateway'
import { useWebsitesStore } from '../../stores/websitesStore'
import { WebsiteDetailSheet } from './WebsiteDetailSheet'

const project: WebsiteProject = { id: 'p', kind: 'html', deploymentTarget: 'static', name: 'docs', pid: null, containerId: null,
  port: null, runtimeVersion: null, rootDir: '/srv/wwwroot/docs', runState: 'running', accessMode: 'domain',
  domain: 'docs.example.com', routeApplied: true, certificate: { issuer: '公开 CA', notAfter: '2027-01-01T00:00:00.000Z', fingerprint256: 'AA', applied: true },
  expiryAt: null, note: null, category: 'development', deployCommand: null, gitUrl: null,
  traffic: { todayMb: 0, totalGb: 0 } }

beforeEach(() => useWebsitesStore.setState({ detailTarget: undefined, detailLogs: undefined, detailLogsLoading: false }))

function renderSheet() {
  return render(<Tooltip.Provider><GatewayProvider gateway={createMockGateway({ eventStream: 'memory', eventIntervalMs: 60_000 })}>
    <MemoryRouter initialEntries={['/websites']}><WebsiteDetailSheet /></MemoryRouter>
  </GatewayProvider></Tooltip.Provider>)
}

describe('网站详情', () => {
  it('静态域名站显示路由和证书，隐藏容器与独立端口', () => {
    useWebsitesStore.setState({ detailTarget: project, detailLogs: ['Caddy 路由已启用'] })
    renderSheet()
    expect(screen.queryByText('PID')).toBeNull()
    expect(screen.queryByText('端口')).toBeNull()
    expect(screen.getByText('访问日志')).toBeInTheDocument()
    expect(screen.queryByText('部署命令')).toBeNull()
    expect(screen.getByText('域名 HTTPS')).toBeInTheDocument()
    expect(screen.getByText(/已下发 · 有效至/)).toBeInTheDocument()
    expect(screen.getByText('Caddy 路由已启用')).toBeInTheDocument()
  })

  it('直连项目不显示域名证书', () => {
    useWebsitesStore.setState({ detailTarget: { ...project, port: 8088, accessMode: 'direct', domain: null, certificate: null, routeApplied: false } })
    renderSheet()
    expect(screen.getAllByText(/IP＋端口直连/).length).toBeGreaterThan(0)
    expect(screen.queryByText(/已下发 · 有效至/)).not.toBeInTheDocument()
  })
})
