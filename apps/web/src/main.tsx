import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { AppErrorBoundary, ErrorRecovery } from './app/ErrorRecovery'
import { App } from './app/App'
import { prepareGatewayEntry } from './app/prepareAppGateway'
import './styles/index.css'

const container = document.getElementById('root')
if (!container) throw new Error('找不到挂载节点 #root，请检查 index.html')

const root = createRoot(container)
void prepareGatewayEntry().then(
  gateway => root.render(
    <StrictMode>
      <AppErrorBoundary>
        <App gateway={gateway} />
      </AppErrorBoundary>
    </StrictMode>,
  ),
  () => root.render(<ErrorRecovery />),
)
