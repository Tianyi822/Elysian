import { useEffect, useRef, useState } from 'react'
import { mediaQuery } from '../../utils/mediaQuery'

let words: Intl.Segmenter | undefined
let wordsConstructor: typeof Intl.Segmenter | undefined
function* segments(text: string): Generator<{ segment: string }> {
  if (typeof Intl.Segmenter === 'function') {
    let consumed = 0
    try {
      let segmenter = words
      if (!segmenter || wordsConstructor !== Intl.Segmenter) {
        segmenter = new Intl.Segmenter(undefined, { granularity: 'word' })
        words = segmenter
        wordsConstructor = Intl.Segmenter
      }
      for (const item of segmenter.segment(text)) {
        consumed += item.segment.length
        yield item
      }
      return
    } catch {
      words = undefined
      wordsConstructor = undefined
      text = text.slice(consumed)
    }
  }
  // 分词器缺失、构造失败或分词抛错时仍按完整 Unicode 码点推进，不拆坏代理对。
  for (const segment of text) yield { segment }
}

/** 按词块消化增量，约 40ms 更新一批；积压越多越快，不给完整历史添加打字动画。 */
export function useSmoothedText(text: string, animate: boolean) {
  const [shown, setShown] = useState(animate ? '' : text)
  const current = useRef(shown)
  const target = useRef(text)
  const frame = useRef<number | undefined>(undefined)
  const previous = useRef(0)
  useEffect(() => () => {
    if (frame.current !== undefined) cancelAnimationFrame(frame.current)
    frame.current = undefined
  }, [])

  useEffect(() => {
    target.current = text
    const media = mediaQuery('(prefers-reduced-motion: reduce)')
    const display = (value: string) => { current.current = value; setShown(value) }
    if (!animate || media?.matches || !text) {
      if (frame.current !== undefined) cancelAnimationFrame(frame.current)
      frame.current = undefined
      previous.current = 0
      display(text)
      return
    }
    if (!text.startsWith(current.current)) display('')
    const tick = (time: number) => {
      frame.current = undefined
      const value = target.current
      if (media?.matches) { display(value); return }
      if (time - previous.current >= 40) {
        const rest = value.slice(current.current.length)
        const count = Math.max(8, Math.ceil(rest.length * 0.4))
        let next = ''
        for (const { segment } of segments(rest)) {
          next += segment
          if (next.length >= count) break
        }
        display(current.current + next)
        previous.current = time
      }
      if (current.current !== value) frame.current = requestAnimationFrame(tick)
    }
    if (current.current !== text && frame.current === undefined) frame.current = requestAnimationFrame(tick)
  }, [text, animate])

  // 撤回或替换的快照不可在下一帧前继续显示旧内容。
  return !animate || !text ? text : text.startsWith(shown) ? shown : ''
}
