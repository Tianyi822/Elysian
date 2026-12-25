import { canHighlight } from './codeLanguage'
import { createLowlight } from 'lowlight'
import type { Root } from 'hast'

const highlighter = createLowlight()
export const registerLanguages = highlighter.register

/** 限制单次流式更新的着色工作量，未知语言和异常均保留完整原文。 */
export function highlightCode(value: string, language: string): Root | null {
  if (!canHighlight(value, language) || !highlighter.registered(language)) return null
  try {
    return highlighter.highlight(language, value)
  } catch {
    return null
  }
}
