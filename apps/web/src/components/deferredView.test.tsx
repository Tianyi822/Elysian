import { useState } from 'react'
import { act, fireEvent, render, screen } from '@testing-library/react'
import { expect, it, vi } from 'vitest'
import { deferredView } from './deferredView'

it('共享模块只下载一次，失败后可在原地重试', async () => {
  const load = vi.fn(async () => ({ title }: { title: string }) => <p>{title}</p>)
    .mockRejectedValueOnce(new Error('断网'))
  const View = deferredView(load)
  render(<><View title="第一个" /><View title="第二个" /></>)
  const retry = await screen.findAllByRole('button', { name: '重试' })
  expect(load).toHaveBeenCalledOnce()
  fireEvent.click(retry[0]!)
  expect(await screen.findByText('第一个')).toBeInTheDocument()
  expect(screen.getByText('第二个')).toBeInTheDocument()
  expect(load).toHaveBeenCalledTimes(2)
})

it('关闭加载窗口后迟到的模块不会再次打开，下一次使用新参数', async () => {
  let finish!: () => void
  const pending = new Promise<void>(resolve => { finish = resolve })
  const View = deferredView(async () => {
    await pending
    return ({ title }: { title: string }) => <p>{title}</p>
  })
  function Page() {
    const [title, setTitle] = useState('旧会话')
    return <><button onClick={() => setTitle('新会话')}>打开</button>
      {title && <View closeLoading={() => setTitle('')} title={title} />}</>
  }
  render(<Page />)
  fireEvent.click(screen.getByRole('button', { name: '关闭' }))
  await act(async () => { finish() })
  expect(screen.queryByText('旧会话')).toBeNull()
  fireEvent.click(screen.getByRole('button', { name: '打开' }))
  expect(screen.getByText('新会话')).toBeInTheDocument()
})
