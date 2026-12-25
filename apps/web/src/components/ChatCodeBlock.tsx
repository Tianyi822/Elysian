import { memo, useEffect, useMemo, useState } from 'react'
import type { ReactNode } from 'react'
import type { RootContent } from 'hast'
import { Check, Copy } from './icons'
import { IconButton } from './IconButton'
import { useClipboardCopy } from './CopyButton'
import { canHighlight, codeLanguageLabel } from './codeLanguage'

type Runtime = typeof import('./codeHighlight')
const groups = {
  ops: () => import('./highlightOps'),
  web: () => import('./highlightWeb'),
  dev: () => import('./highlightDev'),
}
type Group = keyof typeof groups
const languages = new Map<string, Group>()
for (const language of 'bash sh zsh shell console shellsession dockerfile docker nginx nginxconf ini toml yaml yml json jsonc json5 diff patch'.split(' ')) languages.set(language, 'ops')
for (const language of 'javascript js jsx mjs cjs typescript ts tsx mts cts xml html xhtml rss atom xjb xsd xsl plist wsf svg css markdown md mkdown mkd'.split(' ')) languages.set(language, 'web')
for (const language of 'c h cpp cc c++ h++ hpp hh hxx cxx go golang java jsp python py gyp ipython rust rs sql powershell pwsh ps ps1'.split(' ')) languages.set(language, 'dev')

const requests = new Map<Group, Promise<Runtime>>()
function loadHighlighter(group: Group) {
  const cached = requests.get(group)
  if (cached) return cached
  const request = Promise.all([import('./codeHighlight'), groups[group]()]).then(([runtime]) => runtime).catch(error => {
    requests.delete(group)
    throw error
  })
  requests.set(group, request)
  return request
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
  const group = canHighlight(value, language) ? languages.get(language) : undefined
  const [ready, setReady] = useState<{ group: Group; runtime: Runtime }>()
  useEffect(() => {
    if (!group || ready?.group === group) return
    let active = true
    void loadHighlighter(group).then(runtime => { if (active) setReady({ group, runtime }) }, () => { /* 保留可复制原文 */ })
    return () => { active = false }
  }, [group, ready])
  return useMemo(() => {
    const tree = group && ready?.group === group && ready.runtime.highlightCode(value, language)
    return tree ? renderTokens(tree.children) : value
  }, [value, language, ready, group])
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
