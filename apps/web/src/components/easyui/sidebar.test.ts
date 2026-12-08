import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'

const css = readFileSync('src/components/easyui/sidebar.css', 'utf8')
/** 1440px 起的宽屏档位。jsdom 不套用外部样式表，这里直接核对样式表原文。 */
const wide = css.split('@media (min-width: 1440px) {')[1]!

function declaration(styles: string, selector: string, property: string): string | undefined {
  const pattern = selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
  const body = styles.match(new RegExp(`${pattern} \\{([^}]*)\\}`))?.[1]
  return body?.match(new RegExp(`(?:^|;)\\s*${property}:\\s*([^;]+);`))?.[1]
}

const px = (value: string | undefined) => Number(value?.replace('px', ''))

describe('主导航行距', () => {
  const rowGap = declaration(css.split('@media')[0]!, '.sidebar-rail > .sidebar-row-group', 'row-gap')

  it('桌面与手机抽屉共用 8px 行距', () => {
    expect(rowGap).toBe('8px')
  })

  it('宽屏底部各段之间的间距不小于导航行距', () => {
    const sectionGap = declaration(wide, '.desktop-navigation .sidebar-rail > :not(:last-child)', 'margin-block-end')
    expect(px(sectionGap)).toBeGreaterThanOrEqual(px(rowGap))
  })
})
