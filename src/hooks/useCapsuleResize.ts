import { useEffect, useRef } from 'react'
import { useAppStore, type PipelineState } from '../stores/appStore'

interface CapsuleSize {
  width: number
  height: number
}

function getSizeForState(
  state: PipelineState,
  expanded: boolean,
  hasError: boolean,
  contextMenuOpen: boolean,
): CapsuleSize {
  if (contextMenuOpen) return { width: 220, height: 220 }
  if (hasError) return { width: 200, height: 36 }
  if (expanded) return { width: 220, height: 90 }
  switch (state) {
    case 'idle':
      return { width: 36, height: 36 }
    case 'recording':
      return { width: 200, height: 36 }
    case 'preparing':
    case 'transcribing':
    case 'polishing':
      return { width: 220, height: 36 }
    case 'outputting':
      return { width: 120, height: 36 }
    default:
      return { width: 36, height: 36 }
  }
}

export function useCapsuleResize() {
  const pipelineState = useAppStore((s) => s.pipelineState)
  const capsuleExpanded = useAppStore((s) => s.capsuleExpanded)
  const pipelineError = useAppStore((s) => s.pipelineError)
  const contextMenuOpen = useAppStore((s) => s.contextMenuOpen)
  const setContextMenuReady = useAppStore((s) => s.setContextMenuReady)
  const capsuleAutoHide = useAppStore((s) => s.config.capsule_auto_hide)
  const initialized = useRef(false)
  const prevWindowSize = useRef<{ width: number; height: number } | null>(null)
  const prevState = useRef<PipelineState>('idle')
  const prevAutoHide = useRef(false)
  const prevError = useRef(false)

  const hasError = pipelineError !== null

  useEffect(() => {
    const size = getSizeForState(pipelineState, capsuleExpanded, hasError, contextMenuOpen)
    const windowWidth = size.width + 24
    const windowHeight = size.height + 24

    import('@tauri-apps/api/window')
      .then(async ({ getCurrentWindow, LogicalSize, LogicalPosition, currentMonitor }) => {
        const win = getCurrentWindow()

        // Auto-hide: show window when leaving idle, hide when entering idle
        const becameIdle = prevState.current !== 'idle' && pipelineState === 'idle'
        const leftIdle = prevState.current === 'idle' && pipelineState !== 'idle'
        prevState.current = pipelineState

        const errorCleared = prevError.current && !hasError
        prevError.current = hasError
        if (hasError || (becameIdle && !capsuleAutoHide)) {
          // A microphone setup error may happen before recording ever started.
          await win.show().catch(() => {})
        } else if (capsuleAutoHide && !contextMenuOpen && !capsuleExpanded) {
          if (leftIdle) {
            // Show window when transitioning from idle to active
            await win.show().catch(() => {})
          } else if (
            (becameIdle || (errorCleared && pipelineState === 'idle')) &&
            initialized.current
          ) {
            // Hide window when returning to idle (after initial mount)
            await win.hide().catch(() => {})
            prevAutoHide.current = capsuleAutoHide
            return
          }
        }

        // If auto-hide was just disabled and we're idle, show the capsule
        if (prevAutoHide.current && !capsuleAutoHide && pipelineState === 'idle') {
          await win.show().catch(() => {})
        }
        prevAutoHide.current = capsuleAutoHide

        if (!initialized.current) {
          // First mount: position at bottom-center of screen, then show
          await win.setSize(new LogicalSize(windowWidth, windowHeight)).catch(() => {})
          try {
            const monitor = await currentMonitor()
            if (monitor) {
              // Global coordinates: monitor origin + monitor-local offset. The
              // old math dropped the origin, which on multi-monitor setups
              // planted the capsule relative to (0,0) using ANOTHER monitor's
              // size — e.g. below the laptop screen, invisible.
              const mx = monitor.position.x / monitor.scaleFactor
              const my = monitor.position.y / monitor.scaleFactor
              const sw = monitor.size.width / monitor.scaleFactor
              const sh = monitor.size.height / monitor.scaleFactor
              const x = Math.round(mx + sw / 2 - windowWidth / 2)
              const y = Math.round(my + sh - windowHeight - 80)
              await win.setPosition(new LogicalPosition(x, y)).catch(() => {})
            }
            // If auto-hide is on, don't show on first mount (will show when recording starts)
            if (!capsuleAutoHide) {
              await win.show().catch(() => {})
            }
          } catch {
            /* ignore – monitor info unavailable */
            if (!capsuleAutoHide) {
              await win.show().catch(() => {})
            }
          }
          initialized.current = true
          prevWindowSize.current = { width: windowWidth, height: windowHeight }
          return
        }

        // Subsequent resizes: left edge + vertical center stay fixed.
        // Since content is always padded 12px each side, the capsule at x=12
        // is identical to a centered capsule — so the mic icon never moves.
        //
        // Reposition ONLY when the window's monitor is known. outerPosition()
        // is PHYSICAL pixels and must be divided by the monitor's scale to get
        // logical coordinates; when the window is hidden (the idle transition
        // resize) currentMonitor() returns null, and the old `scale ?? 1`
        // fallback wrote physical pixels back as logical — doubling the
        // position on every pipeline cycle until the capsule sat millions of
        // pixels off-screen (observed at exactly initial×2^14) and "never
        // popped up again" until an app restart re-centered it.
        const prev = prevWindowSize.current
        const monitor = prev ? await currentMonitor() : null
        if (prev && monitor) {
          const pos = await win.outerPosition().catch(() => null)
          if (pos) {
            const scale = monitor.scaleFactor
            const oldLeftX = pos.x / scale
            const oldCenterY = pos.y / scale + prev.height / 2
            const newX = Math.round(oldLeftX)
            let newY = Math.round(oldCenterY - windowHeight / 2)
            // Clamp Y so the capsule is never hidden behind the Dock or pushed
            // off-screen. macOS Dock is typically ~80px tall when shown; we
            // keep an extra 16px safety margin. Without this, accidental
            // dragging eventually parks the capsule below the visible area.
            const monTop = monitor.position.y / monitor.scaleFactor
            const screenH = monitor.size.height / monitor.scaleFactor
            const maxY = monTop + screenH - windowHeight - 96 // 80 Dock + 16 margin
            const minY = monTop + 28 // 24 menu bar + 4 margin
            if (newY > maxY) newY = maxY
            if (newY < minY) newY = minY
            await win.setPosition(new LogicalPosition(newX, newY)).catch(() => {})
          }
          await win.setSize(new LogicalSize(windowWidth, windowHeight)).catch(() => {})
        } else {
          // Monitor unknown (hidden window) — never touch the position, only
          // the size. The position stays wherever it was last correctly placed.
          await win.setSize(new LogicalSize(windowWidth, windowHeight)).catch(() => {})
        }

        prevWindowSize.current = { width: windowWidth, height: windowHeight }

        // Signal that the window has finished resizing for context menu
        if (contextMenuOpen) {
          setContextMenuReady(true)
        }
      })
      .catch((err) => {
        // Capsule failed to size/show — surface this in the console so the user can debug
        // instead of getting a silently-hidden capsule window.
        console.error('useCapsuleResize failed:', err)
      })
  }, [
    pipelineState,
    capsuleExpanded,
    hasError,
    contextMenuOpen,
    capsuleAutoHide,
    setContextMenuReady,
  ])

  return getSizeForState(pipelineState, capsuleExpanded, hasError, contextMenuOpen)
}
