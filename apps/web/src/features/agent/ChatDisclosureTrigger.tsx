import type { MouseEventHandler, ReactNode, Ref } from 'react'
import { Button } from '../../components/Button'
import { ChevronRight } from '../../components/icons'
import './chatDisclosure.css'

type Props = {
  children: ReactNode
  className?: string
} & (
  | { as: 'summary' }
  | {
    as?: 'button'
    expanded: boolean
    controls: string
    'aria-label'?: string
    onClick: MouseEventHandler<HTMLButtonElement>
    ref?: Ref<HTMLButtonElement>
  }
)

/** Use the summary inside native details. A controlled button gets its state and content ID from the caller. */
export function ChatDisclosureTrigger({ children, className, ...trigger }: Props) {
  const classes = className ? `chat-disclosure-toggle ${className}` : 'chat-disclosure-toggle'
  const content = <><ChevronRight size={14} aria-hidden className="chat-disclosure-chevron" />{children}</>

  if (trigger.as === 'summary') return <summary className={classes}>{content}</summary>

  return <Button ref={trigger.ref} unstyled type="button" className={classes}
    aria-expanded={trigger.expanded} aria-controls={trigger.controls} aria-label={trigger['aria-label']} onClick={trigger.onClick}>
    {content}
  </Button>
}
