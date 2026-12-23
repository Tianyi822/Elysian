import { ContainerViewSwitch } from '../features/container/ContainerViewSwitch'
import { LogsTabSwitch } from '../features/logs/LogsTabSwitch'
import { SecurityTabSwitch } from '../features/security/SecurityTabSwitch'
import { SettingsTabSwitch } from '../features/settings/SettingsTabSwitch'

/** 只随登录后的外壳装配，路由表仅持有插槽名。 */
export const headerAccessories = {
  docker: ContainerViewSwitch,
  logs: LogsTabSwitch,
  security: SecurityTabSwitch,
  settings: SettingsTabSwitch,
} as const
