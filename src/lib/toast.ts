export type ToastType = 'success' | 'error' | 'info'

type ToastHandler = (text: string, type?: ToastType) => void

let addToast: ToastHandler = () => {}

/** Register the UI sink used by the global toast API. */
export function registerToastHandler(handler: ToastHandler): () => void {
  addToast = handler
  return () => {
    if (addToast === handler) addToast = () => {}
  }
}

export function toast(text: string, type: ToastType = 'info') {
  addToast(text, type)
}

toast.success = (text: string) => toast(text, 'success')
toast.error = (text: string) => toast(text, 'error')
