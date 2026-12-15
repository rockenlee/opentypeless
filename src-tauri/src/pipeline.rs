mod dictation;
mod transcription;

use anyhow::{Context, Result};
#[cfg(not(target_os = "macos"))]
use enigo::{Direction, Enigo, Key, Keyboard, Settings as EnigoSettings};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tauri::Emitter;
use tauri::Manager;
use tauri::{WebviewUrl, WebviewWindowBuilder};
use tokio::sync::{watch, Notify};
use tokio::time::timeout;

use crate::agent::{self, AgentRequest};
use crate::app_detector;
use crate::audio::{AudioCaptureHandle, AudioConfig};
use crate::llm::{self, LlmConfig, PolishRequest};
use crate::output::{self, OutputMode};
use crate::storage;
use crate::stt::{self, SttConfig};
use crate::SessionTokenStore;

// ─── Timing constants ───

/// On macOS, verify whether the process has been granted Accessibility (Assistive Access)
/// permission. enigo uses CGEventPost under the hood, which requires this permission;
/// without it all synthesised key events are silently dropped by the OS.
/// Returns true on all non-macOS platforms (no permission needed).
pub fn is_accessibility_trusted() -> bool {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "ApplicationServices", kind = "framework")]
        extern "C" {
            fn AXIsProcessTrusted() -> u8;
        }
        unsafe { AXIsProcessTrusted() != 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Request Accessibility permission. On macOS, if not already trusted, opens the
/// Privacy & Security → Accessibility settings pane so the user can grant it. The
/// previous implementation called `AXIsProcessTrustedWithOptions` via raw FFI to
/// pop the system prompt, but constructing the options CFDictionary by hand was
/// fragile (CFDictionaryCreate returning NULL → SIGSEGV inside
/// AXIsProcessTrustedWithOptions), especially under Rosetta. Returns the current
/// trusted status. On non-macOS platforms always returns true.
pub fn request_accessibility_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        let trusted = is_accessibility_trusted();
        if !trusted {
            // Open the macOS Accessibility settings pane directly. Safe shell-out,
            // no FFI, works the same on native arm64 and Rosetta x86_64.
            let _ = std::process::Command::new("open")
                .arg(
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
                )
                .status();
        }
        trusted
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Delay before capturing selected text to ensure hotkey modifiers are released.
const SELECTED_TEXT_CAPTURE_DELAY_MS: u64 = 60;
/// Upper bound on polling for the clipboard to change after the synthetic
/// copy chord. Polled every 20 ms; most apps land the copy within one tick.
const CLIPBOARD_COPY_TIMEOUT_MS: u64 = 600;
/// Delay after dispatching the Edit Selection replace paste (Cmd+V) before the
/// read-only probe re-reads the selection. `output.type_text` only DISPATCHES the
/// keystroke (osascript returns once it's posted, not applied), so a slow target
/// app (Electron, browser contenteditable) may not have replaced the selection
/// yet; without this settle the probe re-reads the still-present original and
/// misreports a successful in-place replace as a read-only rejection.
const EDIT_SELECTION_PASTE_SETTLE_MS: u64 = 220;
/// Interval for polling audio volume during recording.
const VOLUME_POLL_INTERVAL_MS: u64 = 50;
/// Timeout for STT finalization after recording stops.
const STT_FINALIZE_TIMEOUT_SECS: u64 = 70;

static LAST_AGENT_RESULT: OnceLock<Arc<Mutex<Option<String>>>> = OnceLock::new();

fn last_agent_result_slot() -> &'static Arc<Mutex<Option<String>>> {
    LAST_AGENT_RESULT.get_or_init(|| Arc::new(Mutex::new(None)))
}

pub fn latest_agent_result() -> Option<String> {
    last_agent_result_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn show_agent_result_window(app_handle: &tauri::AppHandle, response: String) -> Result<()> {
    *last_agent_result_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(response.clone());

    let window = if let Some(window) = app_handle.get_webview_window("agent-result") {
        window
    } else {
        WebviewWindowBuilder::new(
            app_handle,
            "agent-result",
            WebviewUrl::App("index.html#agent-result".into()),
        )
        .title("Agent Response")
        .inner_size(720.0, 560.0)
        .min_inner_size(420.0, 320.0)
        .resizable(true)
        .decorations(true)
        .visible(true)
        .build()?
    };

    let _ = window.show();
    let _ = window.set_focus();

    // The React listener may still be mounting in a newly-created window.
    // Re-emitting is idempotent on the frontend and avoids a startup race.
    let first = response.clone();
    let second = response.clone();
    let third = response;
    let w1 = window.clone();
    let w2 = window.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let _ = w1.emit("agent:result", first);
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let _ = w2.emit("agent:result", second);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let _ = window.emit("agent:result", third);
    });

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineState {
    Idle,
    Preparing,
    Recording,
    Transcribing,
    Polishing,
    Outputting,
}

impl PipelineState {
    pub fn can_stop(self) -> bool {
        matches!(self, Self::Preparing | Self::Recording)
    }

    fn as_u8(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::Preparing => 5,
            Self::Recording => 1,
            Self::Transcribing => 2,
            Self::Polishing => 3,
            Self::Outputting => 4,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Recording,
            2 => Self::Transcribing,
            3 => Self::Polishing,
            4 => Self::Outputting,
            5 => Self::Preparing,
            _ => Self::Idle,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartOutcome {
    Started,
    NoopAlreadyActive,
    FailedBeforeRecording,
}

/// Never reuse a Notify across takes. A permit from a late stop would
/// otherwise immediately finalize the next take before its first packet.
struct SttFinalizer(Mutex<Option<Arc<Notify>>>);

impl SttFinalizer {
    fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn clear(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn arm(&self) -> Arc<Notify> {
        let notify = Arc::new(Notify::new());
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(notify.clone());
        notify
    }

    fn signal(&self) {
        let notify = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(n) = notify {
            n.notify_one();
        }
    }
}

/// Tokio detaches a task by default. A cancelled or timed-out take must also
/// cancel any pending network request and foreground application lookup.
struct ScopedTask<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for ScopedTask<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Recording {
    capture: AudioCaptureHandle,
    transcript: ScopedTask<Result<String>>,
    context: ScopedTask<app_detector::AppContext>,
    config: storage::AppConfig,
    dictionary: Vec<String>,
    started: Instant,
    wall_start: SystemTime,
    edit_selection: bool,
    agent: bool,
}

fn should_refresh_pool(last: SystemTime, now: SystemTime) -> bool {
    !matches!(now.duration_since(last), Ok(elapsed) if elapsed < Duration::from_secs(300))
}

fn stale_recording(elapsed: Duration, wall: Duration, limit: Duration) -> bool {
    let grace = Duration::from_secs(5);
    wall > elapsed + grace || wall > limit + grace
}

impl Recording {
    fn stale(&self) -> bool {
        let limit = Duration::from_secs(u64::from(self.config.max_recording_seconds.max(1)));
        self.wall_start
            .elapsed()
            .is_ok_and(|age| stale_recording(self.started.elapsed(), age, limit))
    }
}

pub struct PipelineHandle {
    app_handle: tauri::AppHandle,
    state: AtomicU8,
    generation: AtomicU64,
    // Serializes publication/removal of one complete take with synchronous abort.
    recording: Mutex<Option<Recording>>,
    finalize_stt: SttFinalizer,
    cancel: watch::Sender<bool>,
    shared_client: Mutex<(SystemTime, reqwest::Client)>,
    // Wait for setup on a quick key release. Abort wakes the current operation
    // before the next start may reset cancellation or publish any events.
    pipeline_lock: tokio::sync::Mutex<()>,
}

impl PipelineHandle {
    pub fn new(app_handle: tauri::AppHandle) -> Self {
        Self {
            app_handle,
            state: AtomicU8::new(PipelineState::Idle.as_u8()),
            generation: AtomicU64::new(0),
            recording: Mutex::new(None),
            finalize_stt: SttFinalizer::new(),
            cancel: watch::channel(false).0,
            shared_client: Mutex::new((SystemTime::now(), Self::new_client())),
            pipeline_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn new_client() -> reqwest::Client {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_default()
    }

    fn client(&self) -> reqwest::Client {
        let mut pool = self.shared_client.lock().unwrap_or_else(|e| e.into_inner());
        // Monotonic timers may pause during sleep. Check wall time as well,
        // without periodic wakeups, health requests or retrying a paid POST.
        let now = SystemTime::now();
        if should_refresh_pool(pool.0, now) {
            pool.1 = Self::new_client();
            tracing::info!("Refreshed HTTP client after inactivity");
        }
        pool.0 = now;
        pool.1.clone()
    }

    fn cancelled(&self) -> bool {
        *self.cancel.borrow()
    }

    fn set_state(&self, new_state: PipelineState) {
        let _slot = self.recording.lock().unwrap_or_else(|e| e.into_inner());
        if !self.cancelled() {
            self.state.store(new_state.as_u8(), Ordering::SeqCst);
            self.emit_state_effects(new_state);
        }
    }

    /// Emit UI/tray effects for a state that was already atomically published.
    fn emit_state_effects(&self, new_state: PipelineState) {
        let _ = self.app_handle.emit("pipeline:state", new_state);

        // Update tray tooltip + menu to reflect pipeline state. Dispatched onto
        // the main thread (never locking `tray` from this worker thread) — see
        // crate::update_tray for the deadlock this avoids.
        let tooltip = match new_state {
            PipelineState::Preparing => "OpenTypeless - Preparing microphone...",
            PipelineState::Recording => "OpenTypeless - Recording...",
            PipelineState::Transcribing => "OpenTypeless - Transcribing...",
            PipelineState::Polishing => "OpenTypeless - Polishing...",
            PipelineState::Outputting => "OpenTypeless - Outputting...",
            PipelineState::Idle => "OpenTypeless",
        };
        crate::update_tray(&self.app_handle, Some(tooltip.to_string()));

        // Drive the recording capsule's visibility from Rust. The capsule is a
        // separate webview window that was supposed to show/hide itself in JS
        // (useCapsuleResize) on the pipeline:state event — but on macOS the
        // hidden WKWebView didn't reliably react, so the capsule never appeared
        // while recording (and its in-webview duration timer never ran, so the
        // max-length auto-stop didn't fire either). Showing/hiding the window
        // from the main thread here is deterministic and independent of the
        // webview's JS. Window ops are main-thread-only (run_on_main_thread).
        let app_for_capsule = self.app_handle.clone();
        let _ = self.app_handle.run_on_main_thread(move || {
            if let Some(capsule) = app_for_capsule.get_webview_window("capsule") {
                let was_visible = capsule.is_visible().unwrap_or(false);
                if matches!(new_state, PipelineState::Idle) {
                    let _ = capsule.hide();
                } else {
                    ensure_capsule_on_screen(&capsule);
                    let _ = capsule.show();
                    let _ = capsule.set_always_on_top(true);
                }
                tracing::info!(
                    "capsule visibility: state={:?} was_visible={} now_visible={:?}",
                    new_state,
                    was_visible,
                    capsule.is_visible()
                );
            } else {
                tracing::warn!("capsule window NOT FOUND (state={:?})", new_state);
            }
        });
    }

    pub fn current_state(&self) -> PipelineState {
        PipelineState::from_u8(self.state.load(Ordering::SeqCst))
    }

    /// Abort must also work while start or stop is awaiting the driver/network.
    pub fn abort(&self) {
        let mut slot = self.recording.lock().unwrap_or_else(|e| e.into_inner());
        if self.current_state() == PipelineState::Idle {
            return;
        }
        self.cancel.send_replace(true);
        self.finalize_stt.clear();
        if let Some(take) = slot.take() {
            take.transcript.0.abort();
            drop(take);
            crate::media::resume_local_media();
        }
        self.state
            .store(PipelineState::Idle.as_u8(), Ordering::SeqCst);
        self.emit_state_effects(PipelineState::Idle);
        tracing::info!("Recording cancelled");
    }

    /// Capture selected text from the foreground app by simulating Ctrl+C / Cmd+C.
    /// Must be called when no hotkey modifier keys are physically held down.
    /// Called from async context via block_in_place, so std::thread::sleep is acceptable.
    fn capture_selected_text(&self) -> Option<String> {
        let mut clipboard = arboard::Clipboard::new().ok()?;
        // Back up whatever the user currently has so the synthetic Cmd+C below
        // doesn't destroy it. get_text() only sees text; if the clipboard holds
        // an image (or text-less content), back up the image too so we can put it
        // back. Without this, a non-text clipboard was silently wiped and the
        // captured selection left behind as residue.
        let backup_text = clipboard.get_text().ok();
        let backup_image = if backup_text.is_none() {
            clipboard.get_image().ok()
        } else {
            None
        };

        // Poison the clipboard with a unique probe BEFORE the synthetic copy, so
        // "did Cmd+C land?" is decidable by comparing against the probe instead
        // of the old clipboard content. Comparing against the backup had a false
        // negative that users hit constantly: re-editing text the app itself
        // just pasted (clipboard == selection) looked identical to a blocked
        // Cmd+C and was wrongly reported as "no selection".
        const CAPTURE_PROBE: &str = "\u{200b}OpenTypeless-capture-probe\u{200b}";
        let _ = clipboard.set_text(CAPTURE_PROBE);

        #[cfg(target_os = "macos")]
        {
            // Copy the current selection with a low-level Cmd+C (CGEvent, HID tap)
            // — needs only Accessibility, never Automation / "System Events".
            crate::post_cmd_key(8); // kVK_ANSI_C
        }

        #[cfg(not(target_os = "macos"))]
        if let Ok(mut enigo) = Enigo::new(&EnigoSettings::default()) {
            let modifier = Key::Control;

            let pressed = enigo.key(modifier, Direction::Press).is_ok();
            if pressed {
                let _ = enigo.key(Key::Unicode('c'), Direction::Click);
                let _ = enigo.key(modifier, Direction::Release);
            }
        }

        // Poll until the clipboard changes away from the probe instead of one
        // fixed sleep: the synthetic Cmd+C lands asynchronously in the target
        // app, so a single 100 ms nap was a race (slow apps lose, fast apps
        // waste time). On timeout the probe is still there and the check below
        // reports "no effect".
        let copy_deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(CLIPBOARD_COPY_TIMEOUT_MS);
        let mut selected = clipboard.get_text().ok();
        while selected.as_deref().map(str::trim).unwrap_or("").is_empty()
            || selected.as_deref() == Some(CAPTURE_PROBE)
        {
            if std::time::Instant::now() >= copy_deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            selected = clipboard.get_text().ok();
        }

        // Restore the user's clipboard exactly as we found it: text first, then
        // image; if we could back up neither (empty clipboard, or content arboard
        // can't read such as copied files), clear it so we at least don't leave
        // the captured selection behind as residue.
        if let Some(ref b) = backup_text {
            let _ = clipboard.set_text(b);
        } else if let Some(img) = backup_image {
            let _ = clipboard.set_image(img);
        } else {
            let _ = clipboard.clear();
        }

        // If Cmd+C had no effect (nothing selected, or the synthetic key was
        // dropped for lack of Accessibility permission), the probe is still on
        // the clipboard — never hand the probe (or emptiness) to the LLM as if
        // it were selected text. A capture identical to the pre-capture backup
        // is fine: that's just the user re-editing text they previously copied
        // or that the app itself pasted.
        let captured = match &selected {
            Some(s) if !s.trim().is_empty() => {
                if s == CAPTURE_PROBE {
                    tracing::debug!(
                        "Clipboard still holds the capture probe — Cmd+C had no effect, ignoring"
                    );
                    None
                } else {
                    Some(s.clone())
                }
            }
            _ => None,
        };

        // Log the post-filter length: the raw clipboard read can be the probe
        // itself, and logging its length as if it were a capture reads like a
        // phantom selection during debugging.
        tracing::info!(
            "Selected text capture: backup_len={}, selected_len={}",
            backup_text.as_deref().map(|s| s.len()).unwrap_or(0),
            captured.as_deref().map(|s| s.len()).unwrap_or(0)
        );

        captured
    }

    async fn load_config(&self) -> storage::AppConfig {
        self.app_handle
            .state::<storage::ConfigManager>()
            .load()
            .await
            .unwrap_or_default()
    }

    /// Start a recording that, on stop(), will be routed through the Hermes
    /// agent regardless of whether the transcript begins with a trigger-word
    /// prefix. The whole transcript becomes the agent prompt. Use this when
    /// the user explicitly invokes the agent (via dedicated hotkey).
    pub async fn start_for_agent(&self) -> Result<()> {
        // Arm this mode only after this call wins Idle -> Recording and
        // completes setup. Arming before start() could leak the flag when
        // setup failed, routing the next ordinary recording to the agent.
        self.start_and_report(false, true).await.map(|_| ())
    }

    /// Start a recording that, on stop(), applies the transcript as an
    /// instruction to the currently-selected text and replaces the selection
    /// in-place (Edit Selection mode). Selected text is captured regardless of
    /// the `selected_text_enabled` setting because the user explicitly invoked
    /// this mode via its dedicated hotkey.
    pub async fn start_for_edit_selection(&self) -> Result<()> {
        self.start_and_report(true, false).await.map(|_| ())
    }

    pub async fn start(&self) -> Result<()> {
        self.start_and_report(false, false).await.map(|_| ())
    }

    /// Publish the take and its routing mode together, after setup succeeds.
    async fn start_and_report(
        &self,
        arm_edit_selection: bool,
        arm_agent: bool,
    ) -> Result<StartOutcome> {
        if self.current_state() != PipelineState::Idle {
            return Ok(StartOutcome::NoopAlreadyActive);
        }
        let _guard = self.pipeline_lock.lock().await;
        let generation = {
            let _slot = self.recording.lock().unwrap_or_else(|e| e.into_inner());
            if self.current_state() != PipelineState::Idle {
                return Ok(StartOutcome::NoopAlreadyActive);
            }
            self.cancel.send_replace(false);
            self.finalize_stt.clear();
            let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
            // Reserve the take for stop/abort, but don't signal readiness until
            // cpal has actually queued the first packet (including silence).
            self.state
                .store(PipelineState::Preparing.as_u8(), Ordering::SeqCst);
            generation
        };

        let mut cancel = self.cancel.subscribe();
        let setup_start = Instant::now();
        let setup = self.prepare_recording(arm_edit_selection, arm_agent);
        tokio::pin!(setup);
        let result = tokio::select! {
            biased;
            _ = cancel.wait_for(|aborted| *aborted) => return Ok(StartOutcome::FailedBeforeRecording),
            result = async {
                // Avoid flashing a spinner on a warm start. Keep the cancel
                // control available when the device or connection needs longer.
                match timeout(Duration::from_millis(350), &mut setup).await {
                    Ok(result) => result,
                    Err(_) => {
                        self.set_state(PipelineState::Preparing);
                        setup.await
                    }
                }
            } => result,
        };
        let mut slot = self.recording.lock().unwrap_or_else(|e| e.into_inner());
        if self.cancelled() {
            return Ok(StartOutcome::FailedBeforeRecording);
        }
        let take = match result {
            Ok(take) => take,
            Err(e) => {
                self.finalize_stt.clear();
                tracing::error!("Recording setup failed: {e:#}");
                let _ = self.app_handle.emit("pipeline:error", format!("{e:#}"));
                self.state
                    .store(PipelineState::Idle.as_u8(), Ordering::SeqCst);
                self.emit_state_effects(PipelineState::Idle);
                return Ok(StartOutcome::FailedBeforeRecording);
            }
        };
        let max_seconds = take.config.max_recording_seconds;
        if take.config.auto_pause_media {
            crate::media::pause_local_media();
        }
        *slot = Some(take);
        self.state
            .store(PipelineState::Recording.as_u8(), Ordering::SeqCst);
        self.emit_state_effects(PipelineState::Recording);
        if arm_edit_selection {
            let _ = self.app_handle.emit(
                "edit_selection:active",
                serde_json::json!({ "active": true }),
            );
        }
        crate::sfx::play_cue("Pop");
        tracing::info!(
            "Recording ready after {}ms",
            setup_start.elapsed().as_millis()
        );
        self.monitor_recording(generation, max_seconds);
        Ok(StartOutcome::Started)
    }

    async fn prepare_recording(&self, edit_selection: bool, agent: bool) -> Result<Recording> {
        let config = self.load_config().await;
        let api_key =
            if config.stt_provider == "cloud" {
                self.app_handle
                    .state::<SessionTokenStore>()
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            } else {
                anyhow::ensure!(!config.stt_api_key.is_empty(),
                "STT API key is not configured. Please set it in Settings → Speech Recognition.");
                config.stt_api_key.clone()
            };
        let mut provider = stt::create_provider(&config.stt_provider, Some(self.client()))?;
        let context = ScopedTask(tokio::spawn(app_detector::detect_current_app()));
        let dictionary = self
            .app_handle
            .state::<storage::DictionaryStore>()
            .words()
            .await;
        let stt_config = SttConfig {
            api_key,
            language: (config.stt_language != "multi").then(|| config.stt_language.clone()),
            hotwords: dictionary.clone(),
            ..SttConfig::default()
        };
        timeout(Duration::from_secs(12), provider.connect(&stt_config))
            .await
            .context("STT connection timed out")?
            .context("STT connection failed")?;
        let (capture, audio) = AudioCaptureHandle::start(AudioConfig {
            preferred_input_device: config.preferred_input_device.clone(),
            ..AudioConfig::default()
        })
        .await
        .context("Audio capture failed")?;
        let app = self.app_handle.clone();
        let transcript = ScopedTask(tokio::spawn(transcription::transcribe(
            provider,
            audio,
            self.finalize_stt.arm(),
            move |event, text| {
                let _ = app.emit(event, text);
            },
        )));
        Ok(Recording {
            capture,
            transcript,
            context,
            config,
            dictionary,
            started: Instant::now(),
            wall_start: SystemTime::now(),
            edit_selection,
            agent,
        })
    }

    /// The webview may be suspended. Own the deadline here and stop a failed
    /// stream without waiting for another keypress. Never stop a newer take.
    fn monitor_recording(&self, generation: u64, max_seconds: u32) {
        let app = self.app_handle.clone();
        let limit = Duration::from_secs(u64::from(max_seconds.max(1)));
        tokio::spawn(async move {
            let pipeline = app.state::<PipelineHandle>();
            loop {
                tokio::time::sleep(Duration::from_millis(VOLUME_POLL_INTERVAL_MS)).await;
                let (volume, stop) = {
                    let slot = pipeline.recording.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(take) = slot.as_ref() else { return };
                    if pipeline.generation.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    let expired = take.started.elapsed() >= limit
                        || take.wall_start.elapsed().is_ok_and(|age| age >= limit)
                        || take.stale();
                    (
                        take.capture.get_volume(),
                        expired || take.transcript.0.is_finished(),
                    )
                };
                if stop {
                    if let Err(e) = pipeline.stop_generation(generation).await {
                        tracing::error!("Automatic recording stop failed: {e}");
                    }
                    return;
                }
                let _ = app.emit("audio:volume", volume);
            }
        });
    }

    pub async fn stop(&self) -> Result<()> {
        let generation = {
            let _slot = self.recording.lock().unwrap_or_else(|e| e.into_inner());
            if !self.current_state().can_stop() {
                return Ok(());
            }
            self.generation.load(Ordering::SeqCst)
        };
        self.stop_generation(generation).await
    }

    async fn stop_generation(&self, generation: u64) -> Result<()> {
        let _guard = self.pipeline_lock.lock().await;
        let take = {
            let mut slot = self.recording.lock().unwrap_or_else(|e| e.into_inner());
            if self.generation.load(Ordering::SeqCst) != generation {
                return Ok(());
            }
            let Some(mut take) = slot.take() else {
                return Ok(());
            };
            if take.stale() {
                // No delayed paste, selection capture, or agent command after sleep.
                self.finalize_stt.clear();
                drop(take);
                crate::media::resume_local_media();
                self.state
                    .store(PipelineState::Idle.as_u8(), Ordering::SeqCst);
                self.emit_state_effects(PipelineState::Idle);
                tracing::warn!("Discarded a suspended recording");
                return Ok(());
            }
            self.state
                .store(PipelineState::Transcribing.as_u8(), Ordering::SeqCst);
            self.finalize_stt.signal();
            take.capture.stop();
            crate::media::resume_local_media();
            self.emit_state_effects(PipelineState::Transcribing);
            crate::sfx::play_cue("Bottle");
            take
        };
        let mut cancel = self.cancel.subscribe();
        tokio::select! {
            biased;
            _ = cancel.wait_for(|aborted| *aborted) => Ok(()),
            result = self.finish_recording(take) => result,
        }
    }

    async fn finish_recording(&self, take: Recording) -> Result<()> {
        let stop_start = Instant::now();
        let Recording {
            config,
            dictionary: dictionary_words,
            edit_selection: force_edit_selection,
            agent: force_agent,
            mut transcript,
            mut context,
            started,
            ..
        } = take;
        let recording_duration = started.elapsed();
        let duration_ms = Some(recording_duration.as_millis() as i64);
        let selected_text = if config.selected_text_enabled || force_edit_selection {
            tokio::time::sleep(Duration::from_millis(SELECTED_TEXT_CAPTURE_DELAY_MS)).await;
            tokio::task::block_in_place(|| self.capture_selected_text())
        } else {
            None
        };
        let app_ctx = timeout(Duration::from_millis(500), &mut context.0)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        drop(context);

        // Always use batch output: keyboard mode uses output_text() after full LLM
        // response arrives. Streaming chunk-by-chunk clipboard paste was unreliable
        // on Windows — each Ctrl+V is async and the next set_text() could overwrite
        // the clipboard before the target app processed the previous paste, producing
        // garbled output that differed from what History recorded.

        // Pre-build LLM provider and Enigo while STT is still processing
        let pre_llm = if config.polish_enabled
            && (!config.llm_api_key.is_empty() || config.llm_provider == "cloud")
        {
            let llm_api_key = if config.llm_provider == "cloud" {
                self.app_handle
                    .state::<SessionTokenStore>()
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            } else {
                config.llm_api_key.clone()
            };

            let llm_config = LlmConfig {
                api_key: llm_api_key,
                model: config.llm_model.clone(),
                base_url: config.llm_base_url.clone(),
                max_tokens: 4096,
                temperature: 0.3,
            };
            let provider = llm::create_provider(&config.llm_provider, Some(self.client()));
            Some((llm_config, provider))
        } else {
            None
        };

        let completed = timeout(
            Duration::from_secs(STT_FINALIZE_TIMEOUT_SECS),
            &mut transcript.0,
        )
        .await
        .context("Speech recognition timed out")
        .and_then(|task| task.context("Speech recognition task stopped"))
        .and_then(|result| result);
        let stt_elapsed = stop_start.elapsed();
        if self.cancelled() {
            return Ok(());
        }
        let raw_text = match completed {
            Ok(text) if !text.is_empty() => text,
            Ok(_) => {
                if recording_duration >= Duration::from_millis(500) {
                    if force_edit_selection {
                        self.emit_edit_result("fail", "no_speech", "");
                    } else {
                        let _ = self
                            .app_handle
                            .emit("pipeline:error", "No speech detected. Please try again.");
                    }
                }
                self.set_state(PipelineState::Idle);
                return Ok(());
            }
            Err(e) => {
                tracing::warn!("Recording failed: {e:#}");
                if force_edit_selection {
                    self.emit_edit_result("fail", "stt_failed", "");
                } else {
                    let _ = self.app_handle.emit("pipeline:error", format!("{e}"));
                }
                self.set_state(PipelineState::Idle);
                return Ok(());
            }
        };

        let mut final_text;
        let llm_elapsed;
        let mut agent_response: Option<String> = None;

        let hermes_prompt = if force_agent {
            Some(raw_text.clone())
        } else if config.agent_enabled {
            agent::parse_agent_prompt(&raw_text)
        } else {
            None
        };

        // Polish with LLM (resources already pre-built), or run Hermes when requested.
        // Check abort before entering LLM/agent and output
        if self.cancelled() {
            tracing::info!("Pipeline aborted before LLM/agent/output");
            return Ok(());
        }

        // Edit Selection mode: the transcript is an instruction on the current
        // selection. This is a self-contained path — it validates the target,
        // replaces the selection in-place on success, or surfaces a visible
        // error / clipboard fallback otherwise, then returns to Idle. It does
        // not fall through to the normal dictation/agent output below.
        if force_edit_selection {
            return self
                .run_edit_selection(&raw_text, selected_text, &app_ctx, &config, pre_llm)
                .await;
        }

        // Keep the original transcript in history. Instructions and translations
        // are free to intentionally change the content of technical identifiers.
        let ordinary =
            hermes_prompt.is_none() && selected_text.is_none() && !config.translate_enabled;
        let dictation_text = if ordinary {
            dictation::normalize(&raw_text, pre_llm.is_some(), &dictionary_words)
        } else {
            raw_text.clone()
        };

        if let Some(prompt) = hermes_prompt {
            self.set_state(PipelineState::Polishing);
            let agent_start = std::time::Instant::now();
            let _ = self.app_handle.emit("llm:chunk", "Running agent...\n");
            let _ = self
                .app_handle
                .emit("agent:status", agent::runtime_label(&config));

            let request = AgentRequest {
                prompt,
                app_context: app_ctx.clone(),
                selected_text: selected_text.clone(),
                config: config.clone(),
            };

            match agent::run_agent(request).await {
                Ok(response) => {
                    if self.cancelled() {
                        tracing::info!("Pipeline aborted after agent response, skipping output");
                        return Ok(());
                    }
                    llm_elapsed = agent_start.elapsed();
                    // Agent results are shown in a dedicated window — do not type/paste.
                    if let Err(e) = show_agent_result_window(&self.app_handle, response.clone()) {
                        tracing::error!("Failed to show agent result window: {}", e);
                        let _ = self
                            .app_handle
                            .emit("pipeline:error", format!("Agent result window failed: {e}"));
                    }
                    // Native notification so the user sees the result even if
                    // they're in another app and miss the agent panel surfacing.
                    if config.agent_notification {
                        crate::notify::show_agent_notification(&response);
                    }
                    final_text = raw_text.clone();
                    // Store full agent response in history entry (set below)
                    agent_response = Some(response);
                }
                Err(e) => {
                    tracing::error!("Agent run failed: {}", e);
                    final_text = raw_text.clone();
                    llm_elapsed = agent_start.elapsed();
                    let err_text = e.to_string();
                    let _ = self
                        .app_handle
                        .emit("pipeline:error", format!("Agent failed: {err_text}"));
                    // Also notify on failure — same reason: user may be elsewhere.
                    if config.agent_notification {
                        crate::notify::show_agent_notification(&format!(
                            "Agent failed: {err_text}"
                        ));
                    }
                }
            }

            tracing::info!("[Pipeline Timing] Agent: {}ms", llm_elapsed.as_millis());
        } else if let Some((llm_config, provider)) = pre_llm {
            self.set_state(PipelineState::Polishing);
            let llm_start = std::time::Instant::now();

            // on_chunk only drives the UI transcript display; actual output happens
            // in batch after the full response arrives (see output_text below).
            let app_handle = self.app_handle.clone();
            let on_chunk: llm::ChunkCallback = Box::new(move |chunk: &str| {
                let _ = app_handle.emit("llm:chunk", chunk);
            });

            let req = PolishRequest {
                raw_text: dictation_text.clone(),
                app_type: app_ctx.app_type,
                dictionary: dictionary_words,
                translate_enabled: config.translate_enabled,
                target_lang: config.target_lang.clone(),
                selected_text,
                edit_selection: false,
            };

            match provider.polish(&llm_config, &req, Some(&on_chunk)).await {
                Ok(response) => {
                    // Check abort after LLM returns — skip output if cancelled during polish
                    if self.cancelled() {
                        tracing::info!("Pipeline aborted after LLM polish, skipping output");
                        return Ok(());
                    }
                    final_text = response.polished_text;
                    if final_text.trim().is_empty()
                        || (ordinary
                            && !dictation::preserves_technical_tokens(&dictation_text, &final_text))
                    {
                        tracing::warn!("Polishing returned empty or altered technical tokens");
                        final_text = dictation_text;
                    }
                    llm_elapsed = llm_start.elapsed();

                    if let Err(e) = self
                        .output_text(&final_text, &app_ctx.app_name, &config)
                        .await
                    {
                        tracing::error!("Output failed: {}", e);
                        let _ = self
                            .app_handle
                            .emit("pipeline:error", format!("Output failed: {e}"));
                    }
                }
                Err(e) => {
                    // Check abort after LLM error — skip fallback output if cancelled
                    if self.cancelled() {
                        tracing::info!("Pipeline aborted after LLM error, skipping output");
                        return Ok(());
                    }
                    tracing::error!("LLM polish failed: {}, outputting raw text", e);
                    final_text = dictation_text;
                    llm_elapsed = llm_start.elapsed();

                    let _ = self
                        .app_handle
                        .emit("pipeline:error", format!("LLM polishing failed: {e}"));
                    if let Err(e) = self
                        .output_text(&final_text, &app_ctx.app_name, &config)
                        .await
                    {
                        tracing::error!("Output failed: {}", e);
                        let _ = self
                            .app_handle
                            .emit("pipeline:error", format!("Output failed: {e}"));
                    }
                }
            }

            tracing::info!(
                "[Pipeline Timing] LLM polish: {}ms",
                llm_elapsed.as_millis()
            );
        } else {
            llm_elapsed = std::time::Duration::ZERO;
            final_text = dictation_text;
            if let Err(e) = self
                .output_text(&final_text, &app_ctx.app_name, &config)
                .await
            {
                tracing::error!("Output failed: {}", e);
                let _ = self
                    .app_handle
                    .emit("pipeline:error", format!("Output failed: {e}"));
            }
        }

        let total_elapsed = stop_start.elapsed();

        tracing::info!(
            "[Pipeline Timing] Total stop(): {}ms (STT: {}ms, LLM: {}ms, Output+Save: {}ms)",
            total_elapsed.as_millis(),
            stt_elapsed.as_millis(),
            llm_elapsed.as_millis(),
            total_elapsed.as_millis() - stt_elapsed.as_millis() - llm_elapsed.as_millis(),
        );

        // Emit timing to frontend
        let _ = self.app_handle.emit(
            "pipeline:timing",
            serde_json::json!({
                "stt_ms": stt_elapsed.as_millis() as u64,
                "llm_ms": llm_elapsed.as_millis() as u64,
                "total_ms": total_elapsed.as_millis() as u64,
                "recording_ms": duration_ms,
            }),
        );

        // Save to history
        let now = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
        let entry = storage::HistoryEntry {
            id: 0, // auto-increment
            created_at: now,
            app_name: app_ctx.app_name,
            app_type: format!("{:?}", app_ctx.app_type),
            raw_text,
            polished_text: final_text,
            language: None,
            duration_ms,
            agent_response,
        };
        if let Err(e) = self
            .app_handle
            .state::<storage::HistoryStore>()
            .add(entry)
            .await
        {
            tracing::error!("Failed to save history: {}", e);
        }

        self.set_state(PipelineState::Idle);
        Ok(())
    }

    async fn output_text(
        &self,
        text: &str,
        app_name: &str,
        config: &storage::AppConfig,
    ) -> Result<()> {
        self.set_state(PipelineState::Outputting);
        if self.cancelled() {
            return Ok(());
        }

        let mode = if config.output_mode != "keyboard" {
            OutputMode::Clipboard
        } else {
            OutputMode::Keyboard
        };

        // On macOS, keyboard output uses CGEventPost via enigo which requires
        // Accessibility permission. Clipboard mode uses osascript which does not.
        if mode == OutputMode::Keyboard && !is_accessibility_trusted() {
            anyhow::bail!("ACCESSIBILITY_REQUIRED");
        }

        let output = output::create_output(mode, app_name);
        output.type_text(text).await?;

        let _ = self.app_handle.emit("pipeline:target_app", app_name);

        Ok(())
    }

    /// Edit Selection mode: apply the spoken `instruction` to the captured
    /// `selected` text via the LLM, then replace the current selection in-place.
    /// Every failure mode (no selection, LLM disabled/empty/error, target moved,
    /// paste blocked) surfaces a visible error and/or a clipboard fallback — a
    /// clipboard fallback is NEVER reported as a successful in-place replace.
    async fn run_edit_selection(
        &self,
        instruction: &str,
        selected_text: Option<String>,
        app_ctx: &app_detector::AppContext,
        _config: &storage::AppConfig,
        pre_llm: Option<(LlmConfig, Box<dyn llm::LlmProvider>)>,
    ) -> Result<()> {
        // 1. A selection is mandatory. Distinguish "permission blocked capture"
        //    from "nothing selected" — never blame the user for a permission gap.
        let selected = match selected_text {
            Some(s) if !s.trim().is_empty() => s,
            _ => {
                if !is_accessibility_trusted() {
                    let _ = request_accessibility_permission();
                    self.emit_edit_result("fail", "permission_capture", "");
                } else {
                    self.emit_edit_result("fail", "no_selection", "");
                }
                self.set_state(PipelineState::Idle);
                return Ok(());
            }
        };

        // Publish the selection size so the capsule can show "editing selection
        // · N chars / N words" once it is known.
        let words = edit_selection_word_count(&selected);
        let chars = selected.chars().count();
        let _ = self.app_handle.emit(
            "edit_selection:size",
            serde_json::json!({ "chars": chars, "words": words }),
        );

        // 2. Length cap: refuse oversized selections up front (words for spaced
        //    text, chars as a CJK/no-space fallback).
        if edit_selection_too_long(&selected) {
            self.emit_edit_result("fail", "too_long", "");
            self.set_state(PipelineState::Idle);
            return Ok(());
        }

        // 3. The rewrite needs the LLM. If polishing is off or no key is set,
        //    pre_llm is None — surface it instead of silently doing nothing.
        let (llm_config, provider) = match pre_llm {
            Some(x) => x,
            None => {
                self.emit_edit_result("fail", "llm_disabled", "");
                self.set_state(PipelineState::Idle);
                return Ok(());
            }
        };

        // 4. Run the instruction against the selection using the DEDICATED Edit
        //    Selection prompt (edit_selection: true) — not the dictation rules.
        self.set_state(PipelineState::Polishing);
        let req = PolishRequest {
            raw_text: instruction.to_string(),
            app_type: app_ctx.app_type,
            dictionary: Vec::new(),
            // Translation in Edit Selection is driven by the spoken instruction,
            // not the global translate toggle — keep it off here.
            translate_enabled: false,
            target_lang: String::new(),
            selected_text: Some(selected.clone()),
            edit_selection: true,
        };
        let mut result = match provider.polish(&llm_config, &req, None).await {
            Ok(r) => r.polished_text,
            Err(e) => {
                tracing::error!("Edit Selection LLM failed: {}", e);
                self.emit_edit_result("fail", "llm_failed", "");
                self.set_state(PipelineState::Idle);
                return Ok(());
            }
        };

        // If the model broke the "single final replacement text" contract (added
        // a "(Note: …)"/explanation/Markdown, or — for translation — left source
        // words untranslated), retry ONCE with an explicit corrective. This is
        // the primary fix for the "翻译成英文 → We … rewrite功能 today. (Note: …)"
        // failure; the deterministic sanitize below is the belt-and-suspenders.
        if !is_edit_selection_no_edit(&result) && edit_selection_output_nonconformant(&result) {
            tracing::warn!("Edit Selection: non-conformant model output — retrying once");
            let retry_req = PolishRequest {
                raw_text: format!(
                    "{instruction}\n\nYour previous answer included notes, explanations, alternatives, Markdown, or left words untranslated. Redo it now: output ONLY the final replacement text, fully in the requested language, with no notes, parentheticals, alternatives, quotes, or Markdown."
                ),
                app_type: app_ctx.app_type,
                dictionary: Vec::new(),
                translate_enabled: false,
                target_lang: String::new(),
                selected_text: Some(selected.clone()),
                edit_selection: true,
            };
            if let Ok(r2) = provider.polish(&llm_config, &retry_req, None).await {
                if !r2.polished_text.trim().is_empty() {
                    result = r2.polished_text;
                }
            }
        }

        if self.cancelled() {
            tracing::info!("Edit Selection aborted after LLM, skipping replace");
            self.set_state(PipelineState::Idle);
            return Ok(());
        }

        // The model emits the NO_EDIT sentinel when the instruction is empty,
        // unintelligible, or unrelated — surface a failure instead of pasting a
        // chat-style answer into the user's document.
        if is_edit_selection_no_edit(&result) {
            self.emit_edit_result("fail", "no_edit", "");
            self.set_state(PipelineState::Idle);
            return Ok(());
        }

        // Deterministic final cleanup so what we paste is directly-replaceable
        // text (strips any residual "(Note: …)" / code fence the retry left).
        let final_text = sanitize_edit_selection_output(&result);
        if final_text.trim().is_empty() {
            self.emit_edit_result("fail", "no_result", "");
            self.set_state(PipelineState::Idle);
            return Ok(());
        }

        // 5. Validate the target + that the ORIGINAL selection is still present,
        //    then replace it in-place (or fall back).
        self.replace_current_selection(&final_text, app_ctx, &selected)
            .await;
        self.set_state(PipelineState::Idle);
        Ok(())
    }

    /// Replace the current selection with `text`, but ONLY when we can prove it
    /// is safe: the foreground app is unchanged AND the current selection still
    /// matches the text we originally captured. If the app moved, the selection
    /// was lost/changed, permission is missing, or the paste fails, we copy to
    /// the clipboard and surface a visible error — a clipboard fallback is
    /// deliberately NEVER reported as a successful in-place replace.
    async fn replace_current_selection(
        &self,
        text: &str,
        captured: &app_detector::AppContext,
        original_selection: &str,
    ) {
        self.set_state(PipelineState::Outputting);

        // Re-detect the foreground app. If focus moved away from the app we
        // captured the selection from, a blind paste would land in the wrong
        // place — fall back to the clipboard instead.
        let current = app_detector::detect_current_app().await;
        if edit_selection_target_changed(&captured.app_name, &current.app_name) {
            self.copy_to_clipboard_fallback(text, "focus_changed", &current.app_name);
            return;
        }

        // Synthetic paste (and the re-capture below) needs Accessibility on
        // macOS; without it the keystroke is silently dropped. Fall back to the
        // clipboard rather than pretend.
        if !is_accessibility_trusted() {
            self.copy_to_clipboard_fallback(text, "permission_replace", "");
            let _ = request_accessibility_permission();
            return;
        }

        // Re-capture the CURRENT selection and verify it still matches what we
        // captured before the LLM ran. This closes the "same app but selection
        // lost" hole: if the user clicked elsewhere in the same app (deselecting
        // or moving the caret), a paste would silently land at the caret. If the
        // selection is gone, unreadable, or no longer matches, we must NOT paste
        // — fall back to the clipboard. capture_selected_text() restores the
        // user's clipboard afterwards, so this probe leaves no residue.
        let current_selection = tokio::task::block_in_place(|| self.capture_selected_text());
        if !edit_selection_still_replaceable(original_selection, current_selection.as_deref()) {
            self.copy_to_clipboard_fallback(text, "selection_lost", "");
            return;
        }

        // Both guards passed: the same app is frontmost and the original
        // selection is still present. Paste over it → in-place replace. The
        // clipboard output sets the text before pasting, so on a paste failure
        // the result is already on the clipboard for a manual retry.
        let output = output::create_output(OutputMode::Clipboard, &captured.app_name);
        match output.type_text(text).await {
            Ok(()) => {
                // A successful Cmd+V keystroke does NOT prove the target accepted
                // the paste: a read-only / paste-rejecting field silently ignores
                // it while leaving the original selection in place. Probe once
                // more — if the original selection is STILL there unchanged, the
                // content was not replaced, so this is a rejected paste and must
                // NOT be reported as success.
                //
                // Give the target app time to actually APPLY the paste before we
                // probe — otherwise a slow app that hasn't replaced the selection
                // yet looks identical to a read-only reject and we'd wrongly tell
                // the user nothing changed (risking a double-paste) on a replace
                // that lands a moment later.
                tokio::time::sleep(std::time::Duration::from_millis(
                    EDIT_SELECTION_PASTE_SETTLE_MS,
                ))
                .await;
                let after_paste = tokio::task::block_in_place(|| self.capture_selected_text());
                if edit_selection_paste_rejected(original_selection, after_paste.as_deref()) {
                    tracing::warn!(
                        "Edit Selection: paste rejected by '{}' (selection unchanged after paste) — treating as read-only, falling back",
                        captured.app_name
                    );
                    self.copy_to_clipboard_fallback(text, "readonly", &captured.app_name);
                    return;
                }
                tracing::info!(
                    "Edit Selection: replaced selection in '{}'",
                    captured.app_name
                );
                // Keep target_app for the generic target display, and emit a
                // distinct success result so the UI can confirm the in-place
                // replace and show the undo hint.
                let _ = self
                    .app_handle
                    .emit("pipeline:target_app", captured.app_name.clone());
                self.emit_edit_result("success", "", &captured.app_name);
            }
            Err(e) => {
                // ClipboardOutput already placed `text` on the clipboard, so this
                // is a fallback: the paste keystroke itself failed (often a
                // permission gap). Surface it as a localized fallback, not success.
                tracing::error!("Edit Selection paste failed: {}", e);
                self.copy_to_clipboard_fallback(text, "paste_failed", &captured.app_name);
            }
        }
    }

    /// Put `text` on the clipboard and emit a localized-by-the-frontend Edit
    /// Selection FALLBACK result (`code` → i18n key, `app` for interpolation).
    /// A fallback keeps the result on the clipboard but is NEVER a success.
    fn copy_to_clipboard_fallback(&self, text: &str, code: &str, app: &str) {
        let copied = arboard::Clipboard::new()
            .and_then(|mut c| c.set_text(text))
            .is_ok();
        if !copied {
            tracing::warn!("Edit Selection: clipboard fallback failed to set text");
        }
        self.emit_edit_result("fallback", code, app);
    }

    /// Emit an Edit Selection outcome for the frontend to localize and surface.
    /// `status` is "success" | "fallback" | "fail"; `code` maps to an i18n key
    /// (empty for success); `app` is the target app name for interpolation.
    fn emit_edit_result(&self, status: &str, code: &str, app: &str) {
        // Every Edit Selection outcome in one log line: the fail/fallback lanes
        // were event-emit-only, which made "why didn't it paste?" undiagnosable
        // from logs alone.
        tracing::info!(
            "Edit Selection result: status={} code={} app='{}'",
            status,
            code,
            app
        );
        let _ = self.app_handle.emit(
            "edit_selection:result",
            serde_json::json!({ "status": status, "code": code, "app": app }),
        );
    }

    /// P1-2: Pre-warm HTTP connection pool by issuing a HEAD request to the STT endpoint.
    /// Call once after app startup to avoid cold-start TLS handshake on first recording.
    pub async fn pre_warm(&self) {
        let config = self.load_config().await;

        // Pre-warm STT endpoint
        let stt_endpoint = match config.stt_provider.as_str() {
            "cloud" => {
                let base = crate::api_base_url();
                format!("{}/api/proxy/stt", base)
            }
            "glm-asr" => "https://open.bigmodel.cn/api/paas/v4/audio/transcriptions".to_string(),
            "openai-whisper" => "https://api.openai.com/v1/audio/transcriptions".to_string(),
            "groq-whisper" => "https://api.groq.com/openai/v1/audio/transcriptions".to_string(),
            "siliconflow" => "https://api.siliconflow.cn/v1/audio/transcriptions".to_string(),
            "deepgram" => "https://api.deepgram.com/v1/listen".to_string(),
            "assemblyai" => "https://api.assemblyai.com/v2/transcript".to_string(),
            "qwen-asr" | "dashscope-stream" => stt::qwen_asr::ENDPOINT.to_owned(),
            _ => {
                tracing::debug!(
                    "Unknown STT provider '{}', skipping pre-warm",
                    config.stt_provider
                );
                return;
            }
        };
        tracing::debug!("Pre-warming HTTP connection to {}", stt_endpoint);
        let _ = self
            .client()
            .head(&stt_endpoint)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await;
        tracing::debug!("STT connection pre-warm complete");

        // Pre-warm LLM endpoint if polish is enabled
        if config.polish_enabled {
            let llm_url = if config.llm_provider == "cloud" {
                let base = crate::api_base_url();
                format!("{}/api/proxy/llm", base)
            } else {
                config.llm_base_url.clone()
            };
            tracing::debug!("Pre-warming LLM connection to {}", llm_url);
            let _ = self
                .client()
                .head(&llm_url)
                .timeout(std::time::Duration::from_secs(5))
                .send()
                .await;
            tracing::debug!("LLM connection pre-warm complete");
        }
    }
}

/// Whether the foreground app changed since we captured the selection. An empty
/// captured name means detection failed at capture time — we can't prove the
/// target is the same, so treat it as changed and fall back to the clipboard
/// rather than risk pasting the replacement into the wrong window.
fn edit_selection_target_changed(captured_app: &str, current_app: &str) -> bool {
    captured_app.is_empty() || captured_app != current_app
}

/// Collapse runs of whitespace to single spaces and trim, so a selection
/// re-captured via a second Cmd/Ctrl+C compares equal to the original despite
/// trailing newlines or copy-time whitespace jitter. Intentionally lenient on
/// whitespace only — any difference in the actual characters means the
/// selection changed and we must fall back.
fn normalize_selection(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether the current selection is still the one we captured and can therefore
/// be safely replaced in-place. `current` is the re-captured selection (None =
/// nothing selected / capture failed). Returns false for a missing, empty, or
/// mismatched selection — every one of those must fall back to the clipboard
/// instead of pasting blindly at the caret.
fn edit_selection_still_replaceable(original: &str, current: Option<&str>) -> bool {
    match current {
        Some(c) => {
            let c = normalize_selection(c);
            !c.is_empty() && c == normalize_selection(original)
        }
        None => false,
    }
}

/// After a paste, whether the target REJECTED it (e.g. a read-only field): the
/// original selection is still present unchanged, so nothing was replaced. A
/// successful `Cmd+V` keystroke alone never proves replacement — only a content
/// change does. Same predicate as `edit_selection_still_replaceable`, but named
/// for the post-paste check where a still-present original selection means
/// FAILURE (reject → fall back), not success. On a real replace the selection is
/// gone/changed (`after_paste` is None or differs) → returns false → success.
fn edit_selection_paste_rejected(original: &str, after_paste: Option<&str>) -> bool {
    edit_selection_still_replaceable(original, after_paste)
}

/// Never show the capsule off-screen. Multi-monitor positioning bugs (and
/// monitor unplugs) can park the window at coordinates no display covers; the
/// pipeline then looks dead while recording works ("the capsule never pops
/// up"). If the window's frame intersects no monitor, move it to the bottom-
/// center of the monitor under the cursor (fallback: the first monitor). A
/// capsule the user dragged somewhere visible is left alone. All math is in
/// physical pixels — the unit of every tauri Rust window/monitor API.
fn ensure_capsule_on_screen(win: &tauri::WebviewWindow) {
    let (Ok(pos), Ok(size), Ok(monitors)) = (
        win.outer_position(),
        win.outer_size(),
        win.available_monitors(),
    ) else {
        return;
    };
    if monitors.is_empty() {
        return;
    }
    let intersects = |mx: i32, my: i32, mw: i32, mh: i32| {
        pos.x + (size.width as i32) > mx
            && pos.x < mx + mw
            && pos.y + (size.height as i32) > my
            && pos.y < my + mh
    };
    if monitors.iter().any(|m| {
        intersects(
            m.position().x,
            m.position().y,
            m.size().width as i32,
            m.size().height as i32,
        )
    }) {
        return;
    }

    let cursor = win.app_handle().cursor_position().ok();
    let target = cursor
        .and_then(|c| {
            monitors
                .iter()
                .find(|m| {
                    let (mx, my) = (m.position().x as f64, m.position().y as f64);
                    let (mw, mh) = (m.size().width as f64, m.size().height as f64);
                    c.x >= mx && c.x < mx + mw && c.y >= my && c.y < my + mh
                })
                .cloned()
        })
        .unwrap_or_else(|| monitors[0].clone());

    let (mx, my) = (target.position().x, target.position().y);
    let (mw, mh) = (target.size().width as i32, target.size().height as i32);
    // Bottom-center with a Dock-sized margin, scaled to physical pixels.
    let margin = (96.0 * target.scale_factor()) as i32;
    let x = mx + (mw - size.width as i32) / 2;
    let y = my + mh - size.height as i32 - margin;
    let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
    tracing::info!(
        "capsule was off-screen at ({}, {}); recentered to ({}, {})",
        pos.x,
        pos.y,
        x,
        y
    );
}

/// Word count for Edit Selection length limits: whitespace-separated tokens.
fn edit_selection_word_count(selected: &str) -> usize {
    selected.split_whitespace().count()
}

/// Whether a selection exceeds the Edit Selection size cap. Uses a word cap for
/// spaced text and a character cap as a CJK / no-whitespace fallback (a long
/// Chinese passage can be one "word" but thousands of characters).
fn edit_selection_too_long(selected: &str) -> bool {
    const MAX_WORDS: usize = 1000;
    const MAX_CHARS: usize = 6000;
    edit_selection_word_count(selected) > MAX_WORDS || selected.chars().count() > MAX_CHARS
}

/// Whether the model returned the NO_EDIT sentinel (instruction empty,
/// unintelligible, or unrelated) — map to a visible failure, never paste it.
fn is_edit_selection_no_edit(result: &str) -> bool {
    result.trim() == crate::llm::prompt::EDIT_SELECTION_NO_EDIT
}

/// Deterministically clean a model edit result down to directly-pastable text:
/// unwrap a fully-fenced code block and strip a trailing meta-note like
/// "(Note: …)" / "（注：…）" / a final "Note:" line. Intentionally conservative —
/// only very high-confidence meta patterns are removed so legitimate content is
/// never corrupted. The real fix for mixed-language / explanatory output is the
/// prompt plus a one-shot retry; this is the belt-and-suspenders last pass.
fn sanitize_edit_selection_output(raw: &str) -> String {
    let mut s = raw.trim().to_string();

    // 1. Unwrap a fully-fenced ```lang … ``` block.
    if s.starts_with("```") && s.trim_end().ends_with("```") {
        if let Some(first_nl) = s.find('\n') {
            let inner = &s[first_nl + 1..];
            if let Some(close) = inner.rfind("```") {
                s = inner[..close].trim().to_string();
            }
        }
    }

    // 2. Strip a trailing parenthetical meta-note "(Note: …)" / "（注：…）".
    //    Requires the colon form so ordinary asides like "(note the wording)"
    //    are left untouched. Only strips when the note runs to the very end.
    // `to_ascii_lowercase()` is byte-length-preserving, so indices found in it
    // are valid slice boundaries in `s` (unlike full Unicode `to_lowercase`).
    for (close, marker) in [(')', "(note:"), ('）', "（注："), ('）', "（注:")] {
        let lower = s.to_ascii_lowercase();
        if let Some(idx) = lower.rfind(marker) {
            // The note must be the trailing segment (closes at/near the end).
            if s.trim_end().ends_with(close) {
                let before = s[..idx].trim_end();
                if !before.is_empty() {
                    s = before.to_string();
                }
            }
        }
    }

    // 3. Strip a trailing standalone "Note: …" line (no parens).
    let lower = s.to_ascii_lowercase();
    if let Some(idx) = lower.rfind("\nnote:") {
        let before = s[..idx].trim_end();
        if !before.is_empty() {
            s = before.to_string();
        }
    }

    s.trim().to_string()
}

/// Whether a model edit result is non-conformant (contains meta-notes/fences),
/// i.e. sanitizing changed it — a signal to retry once for a clean single output.
fn edit_selection_output_nonconformant(raw: &str) -> bool {
    sanitize_edit_selection_output(raw) != raw.trim()
}

#[cfg(test)]
mod tests {
    use super::{
        edit_selection_output_nonconformant, edit_selection_paste_rejected,
        edit_selection_still_replaceable, edit_selection_target_changed, edit_selection_too_long,
        is_edit_selection_no_edit, sanitize_edit_selection_output,
    };

    #[test]
    fn releasing_a_key_during_preparation_still_stops_the_take() {
        use super::PipelineState::*;
        assert!(Preparing.can_stop());
        assert!(Recording.can_stop());
        assert!(!Transcribing.can_stop());
        assert!(!Idle.can_stop());
        assert_eq!(super::PipelineState::from_u8(Preparing.as_u8()), Preparing);
    }

    #[test]
    fn normal_deadline_stops_but_overnight_recordings_are_discarded() {
        use std::time::Duration;
        let limit = Duration::from_secs(180);
        let short = Duration::from_secs(4);
        let overnight = Duration::from_secs(86400);
        assert!(!super::stale_recording(short, short, limit));
        assert!(!super::stale_recording(
            limit,
            limit + Duration::from_millis(120),
            limit
        ));
        assert!(super::stale_recording(short, overnight, limit));
        assert!(super::stale_recording(overnight, overnight, limit));
        assert!(super::stale_recording(
            short,
            Duration::from_secs(60),
            limit
        ));
    }

    #[test]
    fn recycle_http_pool_on_resume_without_replaying_requests() {
        use std::time::{Duration, SystemTime};
        let t = SystemTime::now();
        assert!(!super::should_refresh_pool(t, t + Duration::from_secs(12)));
        assert!(super::should_refresh_pool(
            t,
            t + Duration::from_secs(86400)
        ));
        assert!(super::should_refresh_pool(t, t - Duration::from_secs(20)));
    }

    #[test]
    fn target_unchanged_when_same_app() {
        assert!(!edit_selection_target_changed("TextEdit", "TextEdit"));
    }

    // ── Length cap + NO_EDIT sentinel ──

    #[test]
    fn length_ok_for_normal_selection() {
        assert!(!edit_selection_too_long(
            "Make this sentence a bit more polite."
        ));
        // ~999 words is under the word cap.
        let words = vec!["word"; 999].join(" ");
        assert!(!edit_selection_too_long(&words));
    }

    #[test]
    fn too_long_over_word_cap() {
        let words = vec!["word"; 1001].join(" ");
        assert!(edit_selection_too_long(&words));
    }

    #[test]
    fn too_long_over_char_cap_for_cjk() {
        // A single "word" (no spaces) but > 6000 chars — the CJK/no-space fallback.
        let cjk = "字".repeat(6001);
        assert_eq!(super::edit_selection_word_count(&cjk), 1);
        assert!(edit_selection_too_long(&cjk));
    }

    #[test]
    fn no_edit_sentinel_detected() {
        assert!(is_edit_selection_no_edit("NO_EDIT"));
        assert!(is_edit_selection_no_edit("  NO_EDIT\n"));
        assert!(!is_edit_selection_no_edit("Make it shorter."));
        assert!(!is_edit_selection_no_edit("NO_EDITING here"));
    }

    // ── Output sanitize / non-conformance (Turing's translate failure) ──

    #[test]
    fn sanitize_strips_turing_translation_note() {
        // Turing's exact failing output — the trailing "(Note: …)" must be removed.
        let raw = "We completed the selected text rewrite功能 today. (Note: The word \"功能\" means \"function\" or \"feature\", so a more accurate translation would be: \"We completed the selected text rewrite feature today.\")";
        let out = sanitize_edit_selection_output(raw);
        assert!(!out.contains("Note:"), "note must be stripped: {out}");
        assert!(
            !out.contains("more accurate"),
            "explanation stripped: {out}"
        );
        assert!(out.starts_with("We completed the selected text rewrite"));
        // And it is flagged non-conformant → triggers the one-shot retry.
        assert!(edit_selection_output_nonconformant(raw));
    }

    #[test]
    fn sanitize_unwraps_code_fence() {
        assert_eq!(
            sanitize_edit_selection_output("```\nHello there\n```"),
            "Hello there"
        );
        assert_eq!(
            sanitize_edit_selection_output("```text\nfixed line\n```"),
            "fixed line"
        );
    }

    #[test]
    fn sanitize_strips_chinese_note() {
        let out = sanitize_edit_selection_output("最终替换文本。（注：这里是解释）");
        assert_eq!(out, "最终替换文本。");
    }

    #[test]
    fn sanitize_leaves_clean_output_untouched() {
        // Conformant results — including a legit non-colon aside — pass through.
        let clean = "We finished the Edit Selection feature today.";
        assert_eq!(sanitize_edit_selection_output(clean), clean);
        assert!(!edit_selection_output_nonconformant(clean));
        let aside = "Press the button (note the color) before saving.";
        assert_eq!(sanitize_edit_selection_output(aside), aside);
        assert!(!edit_selection_output_nonconformant(aside));
    }

    #[test]
    fn target_changed_when_focus_moved() {
        assert!(edit_selection_target_changed("TextEdit", "Safari"));
    }

    #[test]
    fn target_changed_when_capture_unknown() {
        // Empty captured name = detection failed → cannot prove same target,
        // so we must fall back rather than blind-paste.
        assert!(edit_selection_target_changed("", "TextEdit"));
        assert!(edit_selection_target_changed("", ""));
    }

    // ── Finding 1: same app but selection lost/changed must fall back ──

    #[test]
    fn replaceable_when_selection_matches() {
        assert!(edit_selection_still_replaceable(
            "hello world",
            Some("hello world")
        ));
    }

    #[test]
    fn replaceable_ignores_whitespace_jitter() {
        // A re-capture may pick up a trailing newline or collapsed spaces; that
        // is still the same selection and should replace.
        assert!(edit_selection_still_replaceable(
            "hello world",
            Some("  hello   world\n")
        ));
    }

    #[test]
    fn not_replaceable_when_selection_missing() {
        // Same app is frontmost, but nothing is selected / re-capture failed →
        // must fall back, never paste at the caret.
        assert!(!edit_selection_still_replaceable("hello world", None));
    }

    #[test]
    fn not_replaceable_when_selection_empty() {
        assert!(!edit_selection_still_replaceable("hello world", Some("")));
        assert!(!edit_selection_still_replaceable(
            "hello world",
            Some("   \n")
        ));
    }

    #[test]
    fn not_replaceable_when_selection_changed() {
        // User clicked elsewhere and a different range is now selected.
        assert!(!edit_selection_still_replaceable(
            "hello world",
            Some("goodbye world")
        ));
    }

    // ── Runtime finding: read-only / paste-rejected target must not be success ──

    #[test]
    fn paste_rejected_when_selection_unchanged() {
        // Read-only field: Cmd+V was a no-op, the original selection is still
        // there unchanged → the paste was rejected, never report success.
        assert!(edit_selection_paste_rejected(
            "readonly paste target",
            Some("readonly paste target")
        ));
    }

    #[test]
    fn paste_rejected_ignores_whitespace_jitter() {
        // Re-capture whitespace jitter must not fool the reject check.
        assert!(edit_selection_paste_rejected(
            "readonly paste target",
            Some("  readonly   paste target\n")
        ));
    }

    #[test]
    fn paste_accepted_when_selection_gone() {
        // Normal textarea/contenteditable/TextEdit: after a real paste the caret
        // sits after the inserted text with nothing selected → re-capture is
        // None → not rejected → success path preserved.
        assert!(!edit_selection_paste_rejected(
            "readonly paste target",
            None
        ));
    }

    #[test]
    fn paste_accepted_when_content_changed() {
        // The field now holds the replacement (a different selection or none of
        // the original) → not rejected → success.
        assert!(!edit_selection_paste_rejected(
            "readonly paste target",
            Some("the rewritten text")
        ));
        assert!(!edit_selection_paste_rejected(
            "readonly paste target",
            Some("")
        ));
    }

    #[tokio::test]
    async fn stt_finalizer_abort_after_stop_does_not_poison_next_take() {
        let finalizer = super::SttFinalizer::new();

        // Take 1: arm, stop (signal), STT completes, then late abort (signal again).
        let t1 = finalizer.arm();
        finalizer.signal();
        t1.notified().await;
        finalizer.signal();

        // Take 2: clear and arm — must NOT immediately resolve with a stale permit.
        finalizer.clear();
        let t2 = finalizer.arm();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), t2.notified())
                .await
                .is_err(),
            "stale permit poisoned take 2"
        );

        // Real stop on Take 2 wakes t2 cleanly.
        finalizer.signal();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), t2.notified())
                .await
                .is_ok(),
            "signal on take 2 did not wake t2"
        );
    }

    #[tokio::test]
    async fn stt_finalizer_abort_during_setup_does_not_poison_next_take() {
        let finalizer = super::SttFinalizer::new();

        // Take 1: aborted before arm() was called.
        finalizer.clear();
        finalizer.signal();

        // Take 2: clear and arm — must NOT immediately resolve.
        finalizer.clear();
        let t2 = finalizer.arm();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), t2.notified())
                .await
                .is_err(),
            "setup abort permit poisoned take 2"
        );
    }
}

/// Repeatable model-acceptance fixture for the 5 Edit Selection instruction
/// classes, including Turing's failing translate case. IGNORED by default so
/// normal `cargo test` and CI need no API key. It mirrors `run_edit_selection`'s
/// retry-once + sanitize logic and asserts every result is directly-pastable
/// (no notes/Markdown; translation leaves no CJK residue).
///
/// Run it (no key is stored in the repo — supply your own via env):
///   OT_EDIT_FIXTURE_BASE_URL=https://openrouter.ai/api/v1 \
///   OT_EDIT_FIXTURE_MODEL=google/gemini-2.5-flash \
///   OT_EDIT_FIXTURE_API_KEY=sk-... \
///   cargo test --lib edit_selection_model_fixture -- --ignored --nocapture
#[cfg(test)]
mod edit_selection_model_fixture {
    use super::{edit_selection_output_nonconformant, sanitize_edit_selection_output};
    use crate::llm::{self, LlmConfig, PolishRequest};

    async fn run_case(
        provider: &dyn llm::LlmProvider,
        cfg: &LlmConfig,
        selected: &str,
        instruction: &str,
    ) -> String {
        let mk = |raw: String| PolishRequest {
            raw_text: raw,
            app_type: llm::AppType::General,
            dictionary: Vec::new(),
            translate_enabled: false,
            target_lang: String::new(),
            selected_text: Some(selected.to_string()),
            edit_selection: true,
        };
        let mut out = provider
            .polish(cfg, &mk(instruction.to_string()), None)
            .await
            .expect("polish failed")
            .polished_text;
        if edit_selection_output_nonconformant(&out) {
            let retry = format!(
                "{instruction}\n\nYour previous answer included notes, explanations, alternatives, Markdown, or left words untranslated. Redo it now: output ONLY the final replacement text, fully in the requested language, with no notes, parentheticals, alternatives, quotes, or Markdown."
            );
            if let Ok(r2) = provider.polish(cfg, &mk(retry), None).await {
                if !r2.polished_text.trim().is_empty() {
                    out = r2.polished_text;
                }
            }
        }
        sanitize_edit_selection_output(&out)
    }

    #[ignore = "requires a live LLM; supply OT_EDIT_FIXTURE_* env vars"]
    #[tokio::test]
    async fn five_instruction_classes_produce_replaceable_text() {
        let (base, key, model) = match (
            std::env::var("OT_EDIT_FIXTURE_BASE_URL"),
            std::env::var("OT_EDIT_FIXTURE_API_KEY"),
            std::env::var("OT_EDIT_FIXTURE_MODEL"),
        ) {
            (Ok(b), Ok(k), Ok(m)) if !k.is_empty() => (b, k, m),
            _ => {
                eprintln!("skipping: set OT_EDIT_FIXTURE_BASE_URL/API_KEY/MODEL to run");
                return;
            }
        };
        let cfg = LlmConfig {
            api_key: key,
            model,
            base_url: base,
            max_tokens: 4096,
            temperature: 0.3,
        };
        let provider = llm::create_provider("openai", Some(reqwest::Client::new()));

        // 1. Translate — Turing's exact failing case.
        let translated = run_case(
            provider.as_ref(),
            &cfg,
            "今天我们完成了选区改写功能",
            "翻译成英文",
        )
        .await;
        eprintln!("translate => {translated}");
        assert!(!translated.trim().is_empty());
        assert!(!edit_selection_output_nonconformant(&translated));
        assert!(!translated.contains("Note:"));
        assert!(
            !translated
                .chars()
                .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "translation left CJK residue: {translated}"
        );

        // 2-5. shorten / expand / more polite / fix typos — must be clean,
        //      directly-pastable text (no notes/Markdown/alternatives).
        for (selected, instruction) in [
            (
                "This is a fairly long-winded sentence that could honestly be tightened up quite a bit.",
                "改短一点",
            ),
            ("The cat sat on the mat.", "扩写成两句"),
            ("send me the report now", "改得更礼貌"),
            ("hey can u send me teh fil", "修正错别字"),
        ] {
            let out = run_case(provider.as_ref(), &cfg, selected, instruction).await;
            eprintln!("{instruction} => {out}");
            assert!(!out.trim().is_empty(), "empty for {instruction}");
            assert!(
                !edit_selection_output_nonconformant(&out),
                "non-conformant for {instruction}: {out}"
            );
            assert!(!out.contains("Note:"), "note leaked for {instruction}: {out}");
            assert!(!out.contains("```"), "markdown fence for {instruction}: {out}");
        }
    }
}
