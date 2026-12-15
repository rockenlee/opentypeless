import { useTranslation } from 'react-i18next'
import { useAppStore } from '../../stores/appStore'
import { useAuthStore } from '../../stores/authStore'
import { STT_PROVIDERS, LANGUAGES } from '../../lib/constants'
import { benchSttConnection, testAudioCapture, listInputDevices } from '../../lib/tauri'
import { FormField } from './shared/FormField'
import { CheckCircle2, XCircle, Loader2, Crown } from 'lucide-react'
import { useState, useEffect } from 'react'

/** Built-in Mac mics report names like "MacBook Pro Microphone" / "iMac Microphone".
 *  We flag these as recommended because using them avoids forcing AirPods (or any
 *  Bluetooth headset) into low-quality HFP mode while recording. */
const BUILTIN_MIC_RE = /(MacBook|iMac|Mac mini|Mac Pro|Mac Studio).*Microphone/i

// Qwen-Audio 3.1 doesn't accept Ukrainian as a language hint.
const QWEN_LANGUAGES = LANGUAGES.filter((l) => l.value !== 'multi' && l.value !== 'uk')

export function SttPane() {
  const config = useAppStore((s) => s.config)
  const updateConfig = useAppStore((s) => s.updateConfig)
  const sttTestStatus = useAppStore((s) => s.sttTestStatus)
  const setSttTestStatus = useAppStore((s) => s.setSttTestStatus)
  const sttLatencyMs = useAppStore((s) => s.sttLatencyMs)
  const setSttLatencyMs = useAppStore((s) => s.setSttLatencyMs)
  const { user, plan } = useAuthStore()
  const { t } = useTranslation()
  const [audioStatus, setAudioStatus] = useState<'idle' | 'testing' | 'success' | 'error'>('idle')
  const [audioMessage, setAudioMessage] = useState('')
  const [inputDevices, setInputDevices] = useState<string[]>([])

  useEffect(() => {
    listInputDevices()
      .then(setInputDevices)
      .catch(() => setInputDevices([]))
  }, [])

  const isCloud = config.stt_provider === 'cloud'
  const isQwen = config.stt_provider === 'qwen-asr'
  const languages = isQwen
    ? [
        { value: 'multi', label: t('settings.qwenBilingual') },
        { value: 'auto', label: t('settings.qwenAutoDetect') },
        ...QWEN_LANGUAGES,
      ]
    : LANGUAGES
  const language =
    isQwen && !languages.some((l) => l.value === config.stt_language) ? 'auto' : config.stt_language

  const handleTest = async () => {
    setSttTestStatus('testing')
    setSttLatencyMs(null)
    try {
      const ms = await benchSttConnection(config.stt_api_key, config.stt_provider)
      console.log('[STT Test] Received latency:', ms, 'type:', typeof ms)
      setSttLatencyMs(ms)
      setSttTestStatus('success')
    } catch (err) {
      console.error('[STT Test] Error:', err)
      setSttTestStatus('error')
    }
  }

  const handleAudioTest = async () => {
    setAudioStatus('testing')
    setAudioMessage('')
    try {
      const result = await testAudioCapture()
      const pct = Math.round(result.max_volume * 100)
      setAudioMessage(
        `${result.chunks} chunks, ${Math.round(result.bytes / 1024)} KB, peak ${pct}%`,
      )
      setAudioStatus(result.chunks > 0 ? 'success' : 'error')
    } catch (err) {
      setAudioMessage(err instanceof Error ? err.message : String(err))
      setAudioStatus('error')
    }
  }

  return (
    <div className="space-y-5">
      <FormField label={t('settings.provider')}>
        <select
          value={config.stt_provider}
          onChange={(e) => {
            const provider = e.target.value as typeof config.stt_provider
            updateConfig({
              stt_provider: provider,
              ...(isQwen && provider !== 'qwen-asr' && config.stt_language === 'auto'
                ? { stt_language: 'multi' }
                : {}),
            })
            setSttTestStatus('idle')
            setSttLatencyMs(null)
          }}
          className="w-full px-3 py-2.5 bg-bg-secondary border border-border rounded-[10px] text-[13px] text-text-primary outline-none focus:border-border-focus transition-colors"
        >
          {STT_PROVIDERS.map((p) => (
            <option key={p.value} value={p.value}>
              {p.label}
            </option>
          ))}
        </select>
      </FormField>

      {isCloud ? (
        <div className="border border-border rounded-[10px] px-3 py-3 space-y-2">
          <div className="flex items-center gap-2 text-[13px]">
            <Crown size={14} className="text-accent" />
            <span className="text-text-primary font-medium">{t('settings.cloudSttPro')}</span>
          </div>
          {!user ? (
            <p className="text-[12px] text-text-secondary">{t('settings.sttSignInHint')}</p>
          ) : plan !== 'pro' ? (
            <p className="text-[12px] text-text-secondary">{t('settings.sttUpgradeHint')}</p>
          ) : (
            <p className="text-[12px] text-green-500">{t('settings.sttProActive')}</p>
          )}
        </div>
      ) : (
        <FormField label={t('settings.apiKey')}>
          <div className="flex gap-2">
            <input
              type="password"
              value={config.stt_api_key}
              onChange={(e) => {
                updateConfig({ stt_api_key: e.target.value })
                setSttTestStatus('idle')
                setSttLatencyMs(null)
              }}
              placeholder={t('settings.enterApiKey')}
              className="flex-1 px-3 py-2.5 bg-bg-secondary border border-border rounded-[10px] text-[13px] text-text-primary outline-none focus:border-border-focus transition-colors"
            />
            <button
              onClick={handleTest}
              disabled={!config.stt_api_key || sttTestStatus === 'testing'}
              className="px-4 py-2.5 bg-accent text-white rounded-[10px] text-[13px] border-none cursor-pointer hover:bg-accent-hover disabled:opacity-40 disabled:cursor-not-allowed transition-colors flex items-center gap-1.5"
            >
              {sttTestStatus === 'testing' && <Loader2 size={14} className="animate-spin" />}
              {t('settings.test')}
            </button>
          </div>
          {sttTestStatus === 'success' && (
            <p className="flex items-center gap-1 text-[12px] text-success mt-2">
              <CheckCircle2 size={13} />{' '}
              {sttLatencyMs !== null ? `${sttLatencyMs}ms` : t('settings.connectionSuccess')}
            </p>
          )}
          {sttTestStatus === 'error' && (
            <p className="flex items-center gap-1 text-[12px] text-error mt-2">
              <XCircle size={13} /> {t('settings.connectionFailed')}
            </p>
          )}
          <p className="text-[11px] text-text-tertiary mt-1.5">{t('settings.storedLocally')}</p>
        </FormField>
      )}

      <FormField label={t('settings.microphone')}>
        <select
          value={config.preferred_input_device}
          onChange={(e) => updateConfig({ preferred_input_device: e.target.value })}
          className="w-full px-3 py-2.5 bg-bg-secondary border border-border rounded-[10px] text-[13px] text-text-primary outline-none focus:border-border-focus transition-colors"
        >
          <option value="">{t('settings.micSystemDefault')}</option>
          {inputDevices.map((name) => (
            <option key={name} value={name}>
              {BUILTIN_MIC_RE.test(name) ? `${name} — ${t('settings.micRecommended')}` : name}
            </option>
          ))}
        </select>
        <p className="text-[11px] text-text-tertiary mt-1.5">{t('settings.micHint')}</p>
      </FormField>

      <FormField label={t('settings.microphoneCapture')}>
        <button
          onClick={handleAudioTest}
          disabled={audioStatus === 'testing'}
          className="inline-flex items-center gap-1.5 px-4 py-2.5 bg-accent text-white rounded-[10px] text-[13px] border-none cursor-pointer hover:bg-accent-hover disabled:opacity-40 disabled:cursor-not-allowed transition-colors"
        >
          {audioStatus === 'testing' && <Loader2 size={14} className="animate-spin" />}
          {t('settings.testMicrophone')}
        </button>
        {audioStatus === 'success' && (
          <p className="flex items-center gap-1 text-[12px] text-success mt-2">
            <CheckCircle2 size={13} /> {audioMessage}
          </p>
        )}
        {audioStatus === 'error' && (
          <p className="flex items-center gap-1 text-[12px] text-error mt-2">
            <XCircle size={13} /> {audioMessage || t('settings.connectionFailed')}
          </p>
        )}
      </FormField>

      <FormField label={t('settings.sttLanguage')}>
        <select
          aria-label={t('settings.sttLanguage')}
          value={language}
          onChange={(e) => updateConfig({ stt_language: e.target.value })}
          className="w-full px-3 py-2.5 bg-bg-secondary border border-border rounded-[10px] text-[13px] text-text-primary outline-none focus:border-border-focus transition-colors"
        >
          {languages.map((l) => (
            <option key={l.value} value={l.value}>
              {l.label}
            </option>
          ))}
        </select>
        {isQwen && (
          <p className="text-[12px] text-text-secondary mt-1.5">{t('settings.qwenHotwordHint')}</p>
        )}
      </FormField>
    </div>
  )
}
