import { useEffect, useState } from 'react'
import { useAppStore } from '../../stores/appStore'

export function DurationTimer() {
  const pipelineState = useAppStore((s) => s.pipelineState)
  const [seconds, setSeconds] = useState(0)

  useEffect(() => {
    if (pipelineState !== 'recording') {
      setSeconds(0)
      return
    }
    // Rust owns the recording deadline, including when this webview is suspended.
    const started = Date.now()
    const interval = setInterval(() => setSeconds(Math.floor((Date.now() - started) / 1000)), 1000)
    return () => clearInterval(interval)
  }, [pipelineState])

  const mm = String(Math.floor(seconds / 60)).padStart(2, '0')
  const ss = String(seconds % 60).padStart(2, '0')

  return (
    <span className="text-[11px] font-mono text-white/80 tabular-nums">
      {mm}:{ss}
    </span>
  )
}
