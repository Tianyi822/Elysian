import type { ReactNode } from 'react'
import type { AgentOperation } from '@elysian/contracts'
import { CopyButton } from './CopyButton'
import { SmoothAccordion, type AccordionItem } from './easyui/SmoothAccordion'
import { ToolParameterFields } from './ToolParameterFields'

const databaseTitles = new Map([
  ['database_instance_create', '创建数据库实例'],
  ['database_provision', '部署数据库'],
  ['database_logical_delete', '永久删除逻辑库及专属账号'],
  ['database_instance_delete', '永久删除数据库实例及数据卷'],
])
function databaseTitle(operation?: AgentOperation) {
  return operation?.capability.source === 'builtin' ? databaseTitles.get(operation.capability.name) : undefined
}

export function ApprovalCard({ title, operation, targetLabel, children }: {
  title: string; operation?: AgentOperation; targetLabel?: string; children: ReactNode
}) {
  const action = databaseTitle(operation)
  return <section aria-label={`权限申请 ${action ?? title}`} className="min-w-0 space-y-3.5 rounded-[14px] border border-line bg-surface p-3 sm:p-4">
    <header className="space-y-1">
      <h3 className="text-base leading-snug font-semibold wrap-anywhere">{action ?? title}</h3>
      {action && <code className="block text-xs text-fg-muted wrap-anywhere">{title}</code>}
      {targetLabel && <p className="text-sm text-fg-muted wrap-anywhere">目标：{targetLabel}</p>}
    </header>
    {children}
  </section>
}

export function ApprovalDetails({ operation, runtimeDetails }: { operation?: AgentOperation; runtimeDetails?: ReactNode }) {
  const raw = operation?.argumentsJson
  const description = operation?.capability.source === 'builtin' ? operation.capability.description : undefined
  const items: AccordionItem[] = []
  if (description || runtimeDetails) items.push({
    id: 'operation-details', title: operation ? '操作详情' : '运行环境与授权详情',
    content: <div className="space-y-3 wrap-anywhere">
      {description && <div className="space-y-1">
        <p className="font-medium text-fg">操作说明</p>
        <p className="whitespace-pre-wrap">{description}</p>
      </div>}
      {runtimeDetails}
    </div>,
  })

  return <>
    {raw !== undefined && <section aria-label="操作参数" className="min-w-0 space-y-1.5">
      <header className="flex flex-wrap items-center justify-between gap-2">
        <h4 className="text-sm font-medium">操作参数</h4>
        {!!raw && <CopyButton notify={false} value={raw} label="复制参数原文" tooltip="复制工具提交的完整参数原文" />}
      </header>
      <div className="min-w-0 rounded-lg border border-line bg-surface text-sm">
        <ToolParameterFields raw={raw} tool={operation?.capability.source === 'builtin' ? operation.capability.name : undefined} />
      </div>
    </section>}
    {!!items.length && <SmoothAccordion items={items} className="rounded-lg" />}
  </>
}
