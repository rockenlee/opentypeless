import { describe, it, expect, vi, afterEach, beforeEach } from 'vitest'
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { invoke } from '@tauri-apps/api/core'
import { CapsuleProcessing } from '../CapsuleProcessing'
import { CapsuleComplete } from '../CapsuleComplete'
import { DurationTimer } from '../DurationTimer'
import { useAppStore } from '../../../stores/appStore'

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn().mockResolvedValue(undefined) }))
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }))

describe('Capsule after suspension', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    useAppStore.setState(useAppStore.getInitialState())
  })

  afterEach(() => {
    cleanup()
    vi.useRealTimers()
  })

  it('shows preparation instead of a stale transcript and supports cancellation', () => {
    useAppStore.setState({ pipelineState: 'preparing', partialTranscript: 'old take' })
    render(<CapsuleProcessing />)
    expect(screen.queryByText('old take')).toBeNull()
    expect(screen.getByText('capsule.preparing')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Cancel processing' }))
    expect(invoke).toHaveBeenCalledWith('abort_recording')
    expect(invoke).toHaveBeenCalledTimes(1)
  })

  it('an old completion view cannot set a newer recording to idle', () => {
    vi.useFakeTimers()
    useAppStore.setState({ pipelineState: 'outputting' })
    render(<CapsuleComplete />)
    act(() => {
      useAppStore.setState({ pipelineState: 'recording', partialTranscript: 'new take' })
      vi.advanceTimersByTime(2500)
    })
    expect(useAppStore.getState().pipelineState).toBe('recording')
    expect(useAppStore.getState().partialTranscript).toBe('new take')
  })

  it('only displays elapsed time and never issues a delayed stop for a different take', () => {
    vi.useFakeTimers()
    useAppStore.setState({ pipelineState: 'recording' })
    render(<DurationTimer />)
    act(() => vi.advanceTimersByTime(181000))
    expect(screen.getByText('03:01')).toBeTruthy()
    expect(invoke).not.toHaveBeenCalled()
  })
})
