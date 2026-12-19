import { DataTableActivityContext } from './dataTableActivity'
import { DataTable as EasyUIDataTable, type DataTableProps as EasyUIDataTableProps } from './easyui/DataTable'
export type { DataTableColumn, SortState, Id } from './easyui/DataTable'

export type DataTableProps<T> = EasyUIDataTableProps<T>

/** 所有业务表格共用一个适配器；调用方仍持有数据与请求的所有权。 */
export function DataTable<T>(props: DataTableProps<T>) {
  return <DataTableActivityContext.Provider value={{ active: props.active ?? true, scope: `${props.selectionKey ?? ''}\0${props.query ?? ''}` }}><EasyUIDataTable {...props} /></DataTableActivityContext.Provider>
}
