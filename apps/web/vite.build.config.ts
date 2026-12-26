import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'
import { defineConfig } from 'vite'

// 只合并登录后共同加载的模块，构建时同时校验匿名入口没有静态引用它们。
const authenticatedGroups = [
  {
    name: 'shellLayout',
    test: /\/src\/(?:app\/layout\/(?:HeaderTabs|headerAccessoryWidth|narrowViewport)|components\/(?:format|dropdownScroll|useSidebarResize)|utils\/(?:formatBytes|observeElementSize))\.tsx?$/,
  },
  {
    name: 'shellTabs',
    test: /\/src\/(?:stores\/(?:logsStore|securityStore|settingsTabStore|tabMemoryStore)|features\/settings\/settingsTabs)\.ts$/,
  },
  {
    name: 'gatewayHelpers',
    test: /\/src\/(?:utils\/(?:abortable|containerCopy|demoNotice|isDockerRuntime|panelAddress|panelNavigation|tableBatch)|adapters\/filesTransferError|contracts\/agentHttpError|terminal\/terminalCloseMessage|stores\/requestGuard)\.ts$/,
  },
]

/** 生产构建专用：不引用含 bun:sqlite 的 dev 中间件链。 */
export default defineConfig({
  plugins: [react(), tailwindcss(), {
    name: 'elysian-production-boundary',
    generateBundle(_, bundle) {
      if (process.env.ELYSIAN_DOCKER !== '1') return
      const anonymous = new Set<string>()
      function visit(name: string) {
        const file = bundle[name]
        if (file?.type !== 'chunk' || anonymous.has(name)) return
        anonymous.add(name)
        file.imports.forEach(visit)
      }
      for (const file of Object.values(bundle)) {
        if (file.type === 'chunk' && file.isEntry) visit(file.fileName)
      }
      for (const file of Object.values(bundle)) {
        if (file.type !== 'chunk') continue
        for (const id of Object.keys(file.modules)) {
          const path = id.replaceAll('\\', '/')
          if (anonymous.has(file.fileName) && authenticatedGroups.some(group => group.test.test(path))) {
            this.error('匿名入口包含登录后模块 ' + id)
          }
          if (anonymous.has(file.fileName) && /\/src\/adapters\/http\/(?!sessionHttpAdapter\.ts$|unauthorized\.ts$|requestDeadline\.ts$)/.test(path)) {
            this.error('匿名入口包含业务 HTTP 模块 ' + id)
          }
          if (/\/(?:src\/adapters\/mock|node_modules\/(?:jquery|jquery\.terminal))\//.test(path)) {
            this.error('正式构建包含演示模块 ' + id)
          }
        }
      }
    },
  }],
  build: {
    // 路由和终端库按需加载；静态资源内嵌在面板二进制中，保留单块大小警告。
    chunkSizeWarningLimit: 700,
    rolldownOptions: {
      // 按装配时机合并小模块。外壳与业务网关组只包含登录后共同加载的静态依赖。
      output: {
        codeSplitting: {
          groups: [
            { name: 'reactRuntime', test: /\/node_modules\/(?:react|react-dom|scheduler)\//, includeDependenciesRecursively: false },
            ...authenticatedGroups.map(group => ({ ...group, includeDependenciesRecursively: false })),
            { name: 'sharedIcons', test: /lucide-react\/dist\/esm\/icons\//, minShareCount: 2, includeDependenciesRecursively: false },
            { name: 'sharedContracts', test: /packages\/foundation\/contracts\//, minShareCount: 2, includeDependenciesRecursively: false },
          ],
        },
      },
      // jquery.terminal 解析扩展命令参数的内部 eval（jquery.terminal.js:7022）：CommandTerminal
      // 已用 escape_brackets 转义全部方括号并关闭 invokeMethods/exec，该求值路径运行时不可达；
      // 项目约定不维护第三方补丁，构建期按来源压制这条警告。
      onLog(level, log, defaultHandler) {
        if (log.code === 'EVAL' && log.id?.includes('jquery.terminal')) return
        defaultHandler(level, log)
      },
    },
  },
  define: {
    'import.meta.env.ELYSIAN_BUILD_COMMIT': JSON.stringify(process.env.ELYSIAN_BUILD_COMMIT ?? ''),
    'import.meta.env.ELYSIAN_DOCKER': JSON.stringify(process.env.ELYSIAN_DOCKER ?? ''),
  },
})
