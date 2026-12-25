// 首屏主题：保存的偏好优先，登录页默认深色，其余页面默认跟随系统。
// 在样式生效之前同步写到 html 上，避免闪一帧错的主题；外置为静态脚本以配合严格 CSP（script-src 'self'）。
// 格式与校验规则的唯一权威是 src/app/theme/themePreferences.ts。
;(() => {
  let stored = null
  try {
    const parsed = JSON.parse(localStorage.getItem('elysian.ui-preferences') || '')
    if (parsed && parsed.version === 1 && (parsed.theme === 'light' || parsed.theme === 'dark')) {
      stored = parsed.theme
    }
  } catch {
    // 无效偏好使用当前页面的默认主题。
  }
  const login = /^\/login\/*$/i.test(document.location?.pathname ?? '')
  let fallback = 'dark'
  try {
    if (!login && typeof matchMedia === 'function' && matchMedia('(prefers-color-scheme: light)').matches) fallback = 'light'
  } catch { /* 读取不到系统偏好时使用深色。 */ }
  document.documentElement.dataset.theme = stored ?? fallback
})()
