import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'
import { defineConfig } from 'vite'

/** 生产构建专用：不引用含 bun:sqlite 的 dev 中间件链。 */
export default defineConfig({
  plugins: [react(), tailwindcss(), {
    name: 'elysian-production-boundary',
    generateBundle(_, bundle) {
      if (process.env.ELYSIAN_DOCKER !== '1') return
      for (const file of Object.values(bundle)) {
        if (file.type !== 'chunk') continue
        for (const id of Object.keys(file.modules)) {
          if (/\/(?:src\/adapters\/mock|node_modules\/(?:jquery|jquery\.terminal))\//.test(id.replaceAll('\\', '/'))) {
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
      // jquery.terminal 解析扩展命令参数的内部 eval（jquery.terminal.js:7022）：CommandTerminal
      // 已用 escape_brackets 转义全部方括号并关闭 invokeMethods/exec，该求值路径运行时不可达；
      // 项目约定不维护第三方补丁，构建期按来源压制这条警告。
      onLog(level, log, defaultHandler) {
        if (log.code === 'EVAL' && log.id?.includes('jquery.terminal')) return
        defaultHandler(level, log)
      },
      output: {
        // 聊天/Wiki 的语法高亮独立为异步块，登录页不下载。
        advancedChunks: {
          groups: [
            { name: 'highlight', test: /node_modules[\\/](?:highlight\.js|lowlight)[\\/]/ },
          ],
        },
      },
    },
  },
  define: {
    'import.meta.env.ELYSIAN_BUILD_COMMIT': JSON.stringify(process.env.ELYSIAN_BUILD_COMMIT ?? ''),
    'import.meta.env.ELYSIAN_DOCKER': JSON.stringify(process.env.ELYSIAN_DOCKER ?? ''),
  },
})
