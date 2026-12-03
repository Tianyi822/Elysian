import { PANEL_PORT } from '@elysian/contracts'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'
import { defineConfig } from 'vite'
import { elysianEventsVitePlugin } from './src/adapters/sse/mockEventsPlugin.vite.ts'

/** 后端 API 服务的契约端口，与 Rust 的 default_ports 一致。 */
export const API_PORT = 48101

/** 宿主机直跑后端时的回环代理目标。 */
export const DEFAULT_API_ORIGIN = `http://127.0.0.1:${API_PORT}`

/** Docker 开发栈配置共享网络上的后端地址。 */
const apiOrigin = process.env.ELYSIAN_API_ORIGIN ?? DEFAULT_API_ORIGIN
const realMetrics = process.env.ELYSIAN_DOCKER === '1' || Boolean(process.env.ELYSIAN_API_ORIGIN)

/**
 * Host 允许名单：写请求的 Host 头必须解析到名单内的本机地址。Origin 与 Host 互相一致
 * 挡不住 DNS rebinding（攻击域名两头上自身一致），名单把可写的访问面钉死在本机回环；
 * 后端同源守卫有对应的回环地址检查，两道防线是
 * 一个显式决定，不依赖平台默认。
 */
const ALLOWED_HOSTNAMES: readonly string[] = ['127.0.0.1', 'localhost', '[::1]']

/**
 * dev 与 preview 共享的 API 代理配置。必须用对象形式且不设 changeOrigin——vite 对字符串简写
 * 强制包一层 changeOrigin:true（改写 Host 头，转发后 Origin 与 Host 不一致，server 同源守卫
 * 将 403 拒掉全部写请求），对象形式才保持原 Host 头。
 * 终端与 docker 是 WebSocket，需额外设 ws:true 才代理升级请求；数据库 SQL 会话已退役，
 * /api/databases 只有普通 HTTP 请求。
 * 前端独立演示用 Vite mock 提供历史与 SSE，连接真实后端时这两条路径由代理转发。
 */
const apiProxy = {
  '/api/agent': { target: apiOrigin },
  '/api/panel': { target: apiOrigin },
  '/api/health': { target: apiOrigin },
  '/api/security': { target: apiOrigin, timeout: 65_000, proxyTimeout: 65_000 },
  // 与 memory 采样共用同前缀：探测自身受 3s/5s 超时约束，走常规代理时限。
  '/api/platform': { target: apiOrigin },
  '/api/auth': { target: apiOrigin },
  '/api/files': { target: apiOrigin },
  '/api/logs': { target: apiOrigin },
  '/api/docker': { target: apiOrigin, ws: true },
  '/api/container-apps': { target: apiOrigin },
  '/api/databases': { target: apiOrigin },
  '/api/websites': { target: apiOrigin },
  '/api/terminals': { target: apiOrigin, ws: true },
  ...(realMetrics ? {
    '/api/events': { target: apiOrigin },
    '/api/resources/history': { target: apiOrigin },
  } : {}),
}

export default defineConfig({
  plugins: [
    react(),
    tailwindcss(),
    ...(realMetrics ? [] : [elysianEventsVitePlugin()]),
  ],
  define: {
    'import.meta.env.ELYSIAN_BUILD_COMMIT': JSON.stringify(process.env.ELYSIAN_BUILD_COMMIT ?? ''),
    'import.meta.env.ELYSIAN_DOCKER': JSON.stringify(process.env.ELYSIAN_DOCKER ?? ''),
  },
  server: {
    // 面板端口取契约的 PANEL_PORT（唯一权威，compose 端口发布同值）：
    // 它同时是防火墙规则配置的禁区与保底放行端口，三处必须一起变。
    port: PANEL_PORT,
    // 本地原生 dev 只监听 localhost：工作台与无鉴权端点不暴露给局域网；容器编排（ELYSIAN_DOCKER=1）
    // 需要绑 0.0.0.0 才能被宿主机经端口映射访问（compose 只发布到宿主回环）。
    host: process.env.ELYSIAN_DOCKER === '1' ? true : undefined,
    // Host 校验与 server 端守卫共用同一份名单：防 DNS rebinding 是本项目的显式决定，不依赖平台默认。
    allowedHosts: [...ALLOWED_HOSTNAMES],
    watch: process.env.ELYSIAN_DOCKER === '1' ? { usePolling: true } : undefined,
    proxy: apiProxy,
  },
  preview: {
    proxy: apiProxy,
  },
})
