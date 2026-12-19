import { createContext, forwardRef, useContext, type ReactNode } from 'react'
import { LoadingOrb } from './LoadingOrb'
import { PressButton, type PressButtonProps, type PressButtonVariant } from './easyui/PressButton'
import { cn } from './easyui/utils'

export type ButtonVariant = PressButtonVariant | 'default' | 'destructive' | 'warning' | 'success' | 'link' | 'gradient'
export type ButtonSize = 'compact' | 'sm' | 'md' | 'lg' | 'icon'

export interface ButtonProps extends Omit<PressButtonProps, 'variant' | 'size'> {
  variant?: ButtonVariant
  size?: ButtonSize
  isLoading?: boolean
  loadingText?: string
  leftIcon?: ReactNode
  rightIcon?: ReactNode
}

const tones = {
  primary: 'border-transparent bg-fg text-surface hover:bg-fg hover:text-surface hover:opacity-90',
  secondary: 'border-control-line bg-surface text-fg hover:border-control-line hover:bg-surface-raised hover:text-fg',
  outline: 'border-control-line bg-transparent text-fg hover:border-control-line hover:bg-surface hover:text-fg',
  ghost: 'border-transparent bg-transparent text-fg-muted hover:border-transparent hover:bg-surface hover:text-fg',
  destructive: 'border-danger/40 bg-danger/10 text-danger hover:border-danger/40 hover:bg-danger/20 hover:text-danger',
  warning: 'border-warning/40 bg-warning/10 text-warning hover:border-warning/40 hover:bg-warning/20 hover:text-warning',
  success: 'border-success/40 bg-success/10 text-success hover:border-success/40 hover:bg-success/20 hover:text-success',
  link: 'h-auto border-0 bg-transparent p-0 text-accent-fg underline-offset-4 hover:bg-transparent hover:text-accent-fg hover:underline',
} as const

// 保留的类名常量仍被链接和其他旧控件使用。
// 它们旧的 CSS 外壳不得覆盖 PressButton 的形状或按压变换。
const legacyShells = new Set(['ctl', 'ctl-default', 'ctl-quiet', 'ctl-danger', 'ctl-sm', 'action-button'])

/** 控制复合控件（包括 Portal）中的按钮压缩与弹簧反馈。 */
export const ButtonPressFeedback = createContext(true)

/** 所有面板动作共用 EasyUI PressButton。复合控件不套用其
 * 视觉外壳，以保留自身开关／页签／菜单的几何形状与直接子元素。 */
export const Button = forwardRef<HTMLButtonElement, ButtonProps>(function Button({
  variant = 'primary', size = 'compact', isLoading = false, loadingText,
  leftIcon, rightIcon, disabled, className, children, unstyled = false, pressFeedback, ...props
}, ref) {
  const inheritedPressFeedback = useContext(ButtonPressFeedback)
  const tone = variant === 'default' ? 'primary' : variant === 'gradient' ? 'secondary' : variant
  const pressVariant = !['destructive', 'warning', 'success', 'link'].includes(tone)
    ? tone as PressButtonVariant : 'outline'
  const classes = unstyled ? className : className?.split(/\s+/).filter(name => !legacyShells.has(name)).join(' ')

  return <PressButton
    ref={ref}
    nativePress
    pressFeedback={pressFeedback ?? inheritedPressFeedback}
    variant={pressVariant}
    size={size === 'compact' ? 'md' : size}
    unstyled={unstyled}
    disabled={disabled || isLoading}
    aria-busy={isLoading || undefined}
    className={cn(
      !unstyled && size === 'compact' && 'h-[var(--ctl-height,2rem)] gap-1.5 px-3.5 text-sm',
      classes,
      !unstyled && 'py-0',
      !unstyled && tones[tone],
      // EasyUI 显式指定的圆角优先于旧的本地按钮类名。
      !unstyled && (classes?.split(/\s+/).includes('rounded-full') ? 'rounded-full' : size === 'sm' ? 'rounded-[10px]' : 'rounded-[14px]'),
    )}
    {...props}
  >
    {isLoading ? <LoadingOrb size={size === 'sm' || size === 'compact' ? 12 : 16} inverted={!unstyled && tone === 'primary'} /> : leftIcon}
    {isLoading && loadingText ? loadingText : children}
    {!isLoading && rightIcon}
  </PressButton>
})
