import { canHighlight } from './codeLanguage'
import { createLowlight } from 'lowlight'
import bash from 'highlight.js/lib/languages/bash'
import c from 'highlight.js/lib/languages/c'
import cpp from 'highlight.js/lib/languages/cpp'
import css from 'highlight.js/lib/languages/css'
import diff from 'highlight.js/lib/languages/diff'
import dockerfile from 'highlight.js/lib/languages/dockerfile'
import go from 'highlight.js/lib/languages/go'
import ini from 'highlight.js/lib/languages/ini'
import java from 'highlight.js/lib/languages/java'
import javascript from 'highlight.js/lib/languages/javascript'
import json from 'highlight.js/lib/languages/json'
import markdown from 'highlight.js/lib/languages/markdown'
import nginx from 'highlight.js/lib/languages/nginx'
import powershell from 'highlight.js/lib/languages/powershell'
import python from 'highlight.js/lib/languages/python'
import rust from 'highlight.js/lib/languages/rust'
import shell from 'highlight.js/lib/languages/shell'
import sql from 'highlight.js/lib/languages/sql'
import typescript from 'highlight.js/lib/languages/typescript'
import xml from 'highlight.js/lib/languages/xml'
import yaml from 'highlight.js/lib/languages/yaml'
import type { Root } from 'hast'

const highlighter = createLowlight({ bash, c, cpp, css, diff, dockerfile, go, ini, java, javascript, json, markdown, nginx, powershell, python, rust, shell, sql, typescript, xml, yaml })
/** 限制单次流式更新的着色工作量，未知语言和异常均保留完整原文。 */
export function highlightCode(value: string, language: string): Root | null {
  if (!canHighlight(value, language) || !highlighter.registered(language)) return null
  try {
    return highlighter.highlight(language, value)
  } catch {
    return null
  }
}
