const encoder = new TextEncoder()
const MAX_HIGHLIGHT_BYTES = 64 * 1024

const languageLabels: Readonly<Record<string, string>> = {
  bash: 'Bash', sh: 'Bash', zsh: 'Bash',
  c: 'C', cpp: 'C++', 'c++': 'C++',
  css: 'CSS', diff: 'Diff', patch: 'Diff',
  dockerfile: 'Dockerfile', docker: 'Dockerfile',
  go: 'Go', golang: 'Go', ini: 'INI', toml: 'TOML',
  java: 'Java', javascript: 'JavaScript', js: 'JavaScript', jsx: 'JSX', mjs: 'JavaScript', cjs: 'JavaScript',
  json: 'JSON', markdown: 'Markdown', md: 'Markdown',
  nginx: 'Nginx', nginxconf: 'Nginx', powershell: 'PowerShell', ps1: 'PowerShell',
  python: 'Python', py: 'Python', rust: 'Rust', rs: 'Rust',
  shell: 'Shell', console: 'Shell', shellsession: 'Shell', sql: 'SQL',
  typescript: 'TypeScript', ts: 'TypeScript', tsx: 'TSX',
  xml: 'XML', html: 'HTML', xhtml: 'HTML', yaml: 'YAML', yml: 'YAML',
  text: '纯文本', txt: '纯文本', plaintext: '纯文本',
}

export function codeLanguageLabel(language: string): string {
  return Object.hasOwn(languageLabels, language) ? languageLabels[language]! : language || '纯文本'
}

export function canHighlight(value: string, language: string) {
  return !!language && value.length <= MAX_HIGHLIGHT_BYTES && encoder.encode(value).byteLength <= MAX_HIGHLIGHT_BYTES
}
