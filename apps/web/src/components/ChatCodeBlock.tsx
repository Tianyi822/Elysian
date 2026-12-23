import { memo, useEffect, useMemo, useState } from 'react'
import type { ReactNode } from 'react'
import type { RootContent } from 'hast'
import { Check, Copy } from './icons'
import { IconButton } from './IconButton'
import { useClipboardCopy } from './CopyButton'
import { canHighlight, codeLanguageLabel } from './codeLanguage'

type Runtime = typeof import('./codeHighlight')
let loaded: Runtime | undefined
let loading: Promise<Runtime> | undefined

function loadHighlighter() {
  loading ??= import('./codeHighlight').then(runtime => (loaded = runtime)).catch(error => {
    loading = undefined
    throw error
  })
  return loading
}

function renderTokens(nodes: readonly RootContent[]): ReactNode {
  return nodes.map((node, index) => {
    if (node.type === 'text') return node.value
    if (node.type !== 'element') return null
    const classes = node.properties.className
    return <span key={index} className={Array.isArray(classes) ? classes.join(' ') : undefined}>{renderTokens(node.children)}</span>
  })
}

export const HighlightedCode = memo(function HighlightedCode({ value, language }: { value: string; language: string }) {
  const [runtime, setRuntime] = useState(loaded)
  const enabled = canHighlight(value, language) && codeLanguageLabel(language) !== '纯文本'
  useEffect(() => {
    if (runtime || !enabled) return
    let active = true
    void loadHighlighter().then(result => { if (active) setRuntime(result) }, () => { /* 保留可复制原文 */ })
    return () => { active = false }
  }, [enabled, runtime, language])
  return useMemo(() => {
    const tree = enabled && runtime?.highlightCode(value, language)
    return tree ? renderTokens(tree.children) : value
  }, [value, language, runtime, enabled])
})

/** 已完成的代码块不随后续流式文字重新着色或挂载。 */
export const ChatCodeBlock = memo(function ChatCodeBlock({ value, language }: { value: string; language: string }) {
  const { copied, copy, error } = useClipboardCopy({ notify: false })

  return <div className="chat-code-block">
    <div className="chat-code-toolbar">
      <span className="chat-code-language">{codeLanguageLabel(language)}</span>
      <IconButton label={copied ? '已复制代码' : '复制代码'} variant="ghost" tooltipSide="top" onPress={() => void copy(value, '代码')}>
        {copied ? <Check size={14} aria-hidden /> : <Copy size={14} aria-hidden />}
      </IconButton>
    </div>
    {error && <p role="alert" className="px-4 text-xs text-danger">{error}</p>}
    <pre className="hover-scrollbar" tabIndex={0}><code className={language ? `language-${language}` : undefined}><HighlightedCode value={value} language={language} /></code></pre>
  </div>
})
