import { render, screen, waitFor } from '@testing-library/react'
import { animate, type MotionValue } from 'framer-motion'
import { expect, it, vi } from 'vitest'
import { PillNavigation } from './PillNavigation'

// 每次弹簧停在半程，直接检查滑块两侧的实际样式，不依赖计时器或浏览器帧率。
vi.mock('framer-motion', async (importOriginal) => ({
  ...await importOriginal<typeof import('framer-motion')>(),
  animate: vi.fn((edge: MotionValue<number>) => edge.set(edge.get() / 2)),
}))

const items = [{ id: 'archive', label: '上传压缩包' }, { id: 'git', label: 'Git 仓库' }]

it('外层重排时仅在当前胶囊内横移，连续切换从半程位置接续', async () => {
  const view = (value: string, top: number) => (
    <div style={{ position: 'absolute', top, left: top }}>
      <PillNavigation items={items} value={value} />
    </div>
  )
  const { rerender } = render(view('archive', 400))
  const archive = screen.getByRole('button', { name: '上传压缩包' })
  const git = screen.getByRole('button', { name: 'Git 仓库' })
  Object.defineProperties(archive, { offsetLeft: { value: 4 }, offsetWidth: { value: 94 } })
  Object.defineProperties(git, { offsetLeft: { value: 98 }, offsetWidth: { value: 74 } })
  const indicator = () => screen.getByRole('group').querySelector<HTMLElement>('[data-easyui-indicator]')

  rerender(view('archive', 310))
  expect(animate).not.toHaveBeenCalled()
  rerender(view('git', 400))
  await waitFor(() => expect(indicator()).toHaveStyle({ left: '-47px', right: '37px' }))
  expect(indicator()).toHaveClass('inset-0')
  expect(indicator()?.style).toMatchObject({ top: '', bottom: '', transform: '' })
  rerender(view('git', 200))
  expect(animate).toHaveBeenCalledTimes(2)
  rerender(view('archive', 310))
  await waitFor(() => expect(indicator()).toHaveStyle({ left: '23.5px', right: '-18.5px' }))
})
