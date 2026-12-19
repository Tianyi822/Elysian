import { createContext } from 'react'

/** 被隐藏或更换目标的表格会停止尚未派发的工作，并关闭旧对话框。 */
export const DataTableActivityContext = createContext({ active: true, scope: '' })
