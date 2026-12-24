import type { PanelRelease } from '@elysian/contracts'
import type { ReactNode } from 'react'
import Markdown, { type Components } from 'react-markdown'
import { ExternalLink } from '../../components/icons'

function Heading({ children }: { children?: ReactNode }) {
  return <h4 className="mt-3 text-sm font-semibold text-fg first:mt-0">{children}</h4>
}

// 发版说明来自上游。禁用 HTML 和图片请求，链接只允许显式打开 HTTPS 地址。
const components: Components = {
  h1: Heading, h2: Heading, h3: Heading, h4: Heading, h5: Heading, h6: Heading,
  p: ({ children }) => <p className="whitespace-pre-line">{children}</p>,
  ul: ({ children }) => <ul className="list-disc space-y-1.5 pl-5 marker:text-fg-subtle">{children}</ul>,
  ol: ({ children, start }) => <ol start={start} className="list-decimal space-y-1.5 pl-5">{children}</ol>,
  strong: ({ children }) => <strong className="font-semibold text-fg">{children}</strong>,
  blockquote: ({ children }) => <blockquote className="border-l-2 border-control-line pl-3">{children}</blockquote>,
  hr: () => <hr className="my-4 border-line" />,
  pre: ({ children }) => <pre className="rounded-xl border border-line bg-surface p-3 whitespace-pre-wrap">{children}</pre>,
  code: ({ children }) => <code className="rounded bg-surface px-1 py-0.5 text-[0.8125rem] text-fg">{children}</code>,
  img: ({ alt }) => alt || null,
  a: ({ href, children }) => href?.startsWith('https://') ? (
    <a className="rounded-sm text-accent-fg underline-offset-4 hover:underline focus-visible:outline-2 focus-visible:outline-focus"
      href={href} target="_blank" rel="noopener noreferrer">
      {children}<ExternalLink aria-hidden size={12} className="ml-1 inline align-baseline" />
    </a>
  ) : children,
}

export function PanelReleaseNotes({ release }: { release: PanelRelease }) {
  const notes = release.notes.trim().replaceAll('\r\n', '\n')
  // 附注标签生成的首行与版本标题重复，仅在确有正文时省去这一行。
  const title = `${release.tag} 发版说明\n`
  if (!notes) return <p className="text-sm text-fg-muted">暂无发版说明</p>
  return (
    <div className="flex min-w-0 flex-col gap-2 wrap-anywhere text-sm leading-6 text-fg-muted">
      <Markdown skipHtml components={components}>{notes.startsWith(title) ? notes.slice(title.length) : notes}</Markdown>
    </div>
  )
}
