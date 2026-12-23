import * as Tooltip from '@radix-ui/react-tooltip'
import { domAnimation, LazyMotion } from 'framer-motion'
import { RouterProvider } from 'react-router'
import { GatewayProvider } from '../adapters/GatewayProvider'
import type { ElysianGateway } from '../contracts/adapters'
import { browserRouter } from './router'
import { RoutedThemeProvider } from './theme/ThemeProvider'

export function App({ gateway }: { gateway: ElysianGateway }) {
  return (
    <RoutedThemeProvider router={browserRouter}>
      {/* 折叠侧栏里图标是唯一线索，提示要来得快：400ms 会被当成「没有提示」。 */}
      <Tooltip.Provider delayDuration={150}>
        <GatewayProvider gateway={gateway}>
          <LazyMotion features={domAnimation}>
            <RouterProvider router={browserRouter} />
          </LazyMotion>
        </GatewayProvider>
      </Tooltip.Provider>
    </RoutedThemeProvider>
  )
}
