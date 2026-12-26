import { render, screen } from '@testing-library/react'
import { lazy, Suspense } from 'react'
import { createMemoryRouter, RouterProvider } from 'react-router'
import { afterEach, expect, it, vi } from 'vitest'
import { AppErrorBoundary } from './ErrorRecovery'
import { routes } from './router'

afterEach(() => vi.restoreAllMocks())

function Broken(): never {
  throw new Error('private-file-path')
}

it('外壳渲染失败时保留手动恢复入口，隐藏错误详情', () => {
  vi.spyOn(console, 'error').mockImplementation(() => {})
  render(<AppErrorBoundary><Broken /></AppErrorBoundary>)
  expect(screen.getByRole('region', { name: '工作台加载失败' })).toBeVisible()
  expect(screen.getByRole('button', { name: '重新加载页面' })).toBeEnabled()
  expect(document.body).not.toHaveTextContent('private-file-path')
})

it.each(['/login', '/', '/agent'])('%s 加载旧分块失败时显示可恢复错误', async path => {
  vi.spyOn(console, 'error').mockImplementation(() => {})
  const BrokenChunk = lazy(async () => { throw new Error('private-chunk-url') })
  const route = path === '/agent' ? routes.find(row => row.path === '/')?.children?.find(row => row.path === 'agent')
    : routes.find(row => row.path === path)
  const router = createMemoryRouter([{ path, errorElement: route?.errorElement,
    element: <Suspense fallback={null}><BrokenChunk /></Suspense> }], { initialEntries: [path] })
  render(<RouterProvider router={router} />)
  expect(await screen.findByRole('button', { name: '重新加载页面' })).toBeVisible()
  expect(screen.getByRole('alert')).toHaveTextContent('面板正在更新')
  expect(document.body).not.toHaveTextContent('private-chunk-url')
  router.dispose()
})
