import { useNavigate, useParams } from 'react-router'
import { useFilesStore } from '../../stores/filesStore'
import { normalizeFilesPath } from './filesPath'

/** 路径栏和文件列表共用路由目录，切换目录时退出全树搜索。 */
export function useFilesNavigation() {
  const navigate = useNavigate()
  const path = normalizeFilesPath(useParams()['*'] ?? '')
  const clearSearch = useFilesStore((state) => state.clearSearch)

  const go = (next: string) => {
    clearSearch()
    navigate(next === '/' ? '/files' : `/files${next}`)
  }

  return { path, go }
}
