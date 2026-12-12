import { useEffect, useState } from 'react'
import type { ContainerApp, ContainerBuildPlan, ContainerBuildSubmitInput } from '@elysian/contracts'
import { useGateway } from '../../adapters/GatewayProvider'
import { useFeedbackMessage } from '../../components/useFeedbackMessage'
import { isComposeFile, newBuildRequestId, useContainerAppsStore, type ContainerAppsState } from '../../stores/containerAppsStore'

/** 上下文超限的判定句：与契约警告逐字同源，前端据此在确认前禁用开始按钮。 */
export const CONTEXT_LIMIT_WARNING = '构建上下文超过上限'

type BuildConfirmation = {
  preview: NonNullable<ContainerAppsState['buildPreview']>
  plan: ContainerBuildPlan
  services: readonly string[]
}

export function useContainerBuildForm(app: ContainerApp, onClose: () => void) {
  const gateway = useGateway()
  const preview = useContainerAppsStore((s) => s.buildPreview)
  const previewBuild = useContainerAppsStore((s) => s.previewBuild)
  const submitBuild = useContainerAppsStore((s) => s.submitBuild)
  const clearBuildPreview = useContainerAppsStore((s) => s.clearBuildPreview)

  const textPaths = app.files.filter((file) => file.text).map((file) => file.path)
  const defaultDockerfile =
    textPaths.find((path) => path === 'Dockerfile') ??
    textPaths.find((path) => path.split('/').pop() === 'Dockerfile') ?? ''
  const composeFiles = app.files.filter((file) => isComposeFile(file.path)).map((file) => file.path)

  const [mode, setMode] = useState<'dockerfile' | 'compose'>(composeFiles.length > 0 && !defaultDockerfile ? 'compose' : 'dockerfile')
  const [target, setTarget] = useState('app')
  const [dockerfile, setDockerfile] = useState(defaultDockerfile)
  const [context, setContext] = useState('.')
  const [compose, setCompose] = useState(composeFiles[0] ?? '')
  const [selectedServices, setSelectedServices] = useState<readonly string[]>([])
  const [confirmation, setConfirmation] = useState<BuildConfirmation | null>(null)
  const [confirmationError, setConfirmationError] = useState<string>()

  const state = preview?.slug === app.slug ? preview : null
  const plan = state?.plan ?? null
  const previewing = state?.status === 'loading'
  useFeedbackMessage(state?.submitError)

  // 路由切换也会卸载弹窗，此时仍在途的预览随表单一起失效。
  useEffect(() => () => {
    if (useContainerAppsStore.getState().buildPreview?.slug === app.slug) clearBuildPreview()
  }, [app.slug, clearBuildPreview])

  const invalidatePreview = () => {
    setConfirmation(null)
    setConfirmationError(undefined)
    clearBuildPreview()
  }

  const switchMode = (next: 'dockerfile' | 'compose') => {
    if (next === mode) return
    setMode(next)
    setSelectedServices([])
    invalidatePreview()
  }

  const runPreview = () => {
    setConfirmation(null)
    setConfirmationError(undefined)
    if (mode === 'dockerfile') {
      const trimmedTarget = target.trim()
      const trimmedContext = context.trim()
      void previewBuild(gateway, app.slug, {
        mode: 'dockerfile',
        ...(trimmedTarget ? { target: trimmedTarget } : {}),
        dockerfile,
        ...(trimmedContext ? { context: trimmedContext } : {}),
      })
      return
    }
    void previewBuild(gateway, app.slug, { mode: 'compose', compose }).then((result) => {
      if (result?.mode === 'compose' && useContainerAppsStore.getState().buildPreview?.plan === result) {
        // 默认勾选全部含 build 段的服务；用户可再逐个取消。
        setSelectedServices(result.services.filter((service) => service.hasBuild).map((service) => service.service))
      }
    })
  }

  // 超限上下文在确认前即禁用：打包阶段必失败，不让用户白走一遍确认。
  const limitWarnings =
    plan === null
      ? []
      : plan.mode === 'dockerfile'
        ? plan.warnings.filter((warning) => warning.includes(CONTEXT_LIMIT_WARNING))
        : [
            ...plan.warnings,
            ...plan.services.flatMap((service) => service.warnings),
          ].filter((warning) => warning.includes(CONTEXT_LIMIT_WARNING))
  const overLimit = limitWarnings.length > 0
  const composeSelectionValid = plan?.mode !== 'compose' ||
    (selectedServices.length > 0 && selectedServices.every((name) =>
      plan.services.some((service) => service.service === name && service.hasBuild)))
  const canStart = state?.status === 'ready' && plan?.mode === mode && !overLimit && composeSelectionValid && !confirmationError

  const openConfirmation = () => {
    if (!canStart || !state || !plan || state.submitting) return
    setConfirmation({ preview: state, plan, services: selectedServices })
  }

  const confirmSubmit = () => {
    if (!confirmation) return
    const current = useContainerAppsStore.getState().buildPreview
    if (current?.slug === app.slug && current.submitting) return
    if (current !== confirmation.preview || current.slug !== app.slug || confirmation.plan.mode !== mode) {
      setConfirmation(null)
      setConfirmationError('构建预览已失效，请重新预览')
      return
    }
    const { plan: confirmedPlan, services } = confirmation
    const requestId = newBuildRequestId()
    const input: ContainerBuildSubmitInput = confirmedPlan.mode === 'dockerfile'
      ? {
          mode: 'dockerfile', requestId,
          target: confirmedPlan.target, dockerfile: confirmedPlan.dockerfile, context: confirmedPlan.context,
        }
      : { mode: 'compose', requestId, compose: confirmedPlan.compose, services }
    void submitBuild(gateway, app.slug, input).then((ok) => {
      if (useContainerAppsStore.getState().buildPreview?.plan !== confirmedPlan) return
      if (ok) requestClose()
      else setConfirmation(null)
    })
  }

  const requestClose = () => {
    invalidatePreview()
    onClose()
  }

  // 输入一变旧预览即失效：提交值只能来自最近一次预览。
  const changeTarget = (value: string) => {
    setTarget(value)
    invalidatePreview()
  }
  const changeDockerfile = (value: string) => {
    setDockerfile(value)
    invalidatePreview()
  }
  const changeContext = (value: string) => {
    setContext(value)
    invalidatePreview()
  }
  const changeCompose = (value: string) => {
    setCompose(value)
    setSelectedServices([])
    invalidatePreview()
  }
  const toggleService = (service: string, checked: boolean) => {
    setSelectedServices((current) => checked ? [...current, service] : current.filter((name) => name !== service))
  }

  return {
    overLimit, canStart, previewing, confirmation,
    submitting: state?.submitting === true,
    previewDisabled: previewing || state?.submitting === true || (mode === 'dockerfile' ? dockerfile.trim() === '' : compose === ''),
    openConfirmation,
    closeConfirmation: () => setConfirmation(null),
    runPreview, confirmSubmit, requestClose,
    fields: {
      mode, switchMode, target, changeTarget, dockerfile, changeDockerfile, textPaths, context, changeContext,
      compose, changeCompose, composeFiles, selectedServices, toggleService, plan,
      previewError: confirmationError ?? state?.errorMessage, submitError: state?.submitError,
    },
  }
}
