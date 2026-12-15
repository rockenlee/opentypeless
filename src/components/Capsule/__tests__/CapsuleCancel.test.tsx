import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { render, screen, fireEvent, cleanup } from '@testing-library/react'
import { invoke } from '@tauri-apps/api/core'
import { Capsule } from '..'
import { useAppStore } from '../../../stores/appStore'

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn().mockResolvedValue(undefined),
}))

vi.mock('@tauri-apps/api/window', () => ({
  getCurrentWindow: vi.fn(() => ({
    startDragging: vi.fn().mockResolvedValue(undefined),
  })),
}))

vi.mock('../../../hooks/useCapsuleResize', () => ({
  useCapsuleResize: () => {},
}))

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (key: string) => key,
  }),
}))

describe('Capsule cancel button', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    useAppStore.setState(useAppStore.getInitialState())
    useAppStore.setState({ pipelineState: 'recording', pipelineError: null })
  })

  afterEach(() => {
    cleanup()
  })

  it('aborts recording without triggering stop_recording when Cancel is clicked', () => {
    render(<Capsule />)

    const cancelBtn = screen.getByRole('button', { name: 'Cancel recording' })
    fireEvent.pointerDown(cancelBtn, { button: 0 })
    fireEvent.pointerUp(cancelBtn, { button: 0 })
    fireEvent.click(cancelBtn, { button: 0 })

    const mockedInvoke = vi.mocked(invoke)
    expect(mockedInvoke).toHaveBeenCalledWith('abort_recording')
    expect(mockedInvoke).toHaveBeenCalledTimes(1)
    expect(mockedInvoke).not.toHaveBeenCalledWith('stop_recording')
  })
})
