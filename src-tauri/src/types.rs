use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AsrDevice {
    Auto,
    Cpu,
    Cuda,
}

impl AsrDevice {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cpu => "cpu",
            Self::Cuda => "cuda",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AppPhase {
    Idle,
    Recording,
    Processing,
    Injecting,
    Completed,
    Error,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AppStage {
    Idle,
    PreparingModel,
    Recording,
    FinishingAudio,
    Transcribing,
    Translating,
    Correcting,
    Planning,
    Inserting,
    UpdatingText,
    Retrying,
    Completed,
    Error,
}

impl AppStage {
    pub fn for_phase(phase: &AppPhase) -> Self {
        match phase {
            AppPhase::Idle => Self::Idle,
            AppPhase::Recording => Self::Recording,
            AppPhase::Processing => Self::Transcribing,
            AppPhase::Injecting => Self::Inserting,
            AppPhase::Completed => Self::Completed,
            AppPhase::Error => Self::Error,
        }
    }
    pub fn phase(self) -> AppPhase {
        match self {
            Self::Idle => AppPhase::Idle,
            Self::Recording => AppPhase::Recording,
            Self::Inserting | Self::UpdatingText => AppPhase::Injecting,
            Self::Completed => AppPhase::Completed,
            Self::Error => AppPhase::Error,
            _ => AppPhase::Processing,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Recording,
    SelectedText,
    Retry,
    DictationTest,
    InsertionTest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppStateSnapshot {
    pub phase: AppPhase,
    pub stage: AppStage,
    pub operation: Option<OperationKind>,
    pub operation_id: Option<u64>,
    pub message: Option<String>,
    pub message_code: Option<String>,
    pub last_result: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default = "default_ui_language")]
    pub ui_language: String,
    pub setup_complete: bool,
    #[serde(default)]
    pub cloud_consents: Vec<String>,
    #[serde(default)]
    pub live_preview_enabled: Option<bool>,
    #[serde(default)]
    pub cloud_live_preview_enabled: bool,
    /// Live preview asks the local faster-whisper worker for a greedy
    /// (single-candidate) decode instead of beam search. Final recognition
    /// is unchanged. Off by default.
    #[serde(default)]
    pub live_preview_fast_decode: bool,
    /// Dictate and Translate recognize ranges of the recording that end in a
    /// long pause while recording, and only the rest after stopping, with a
    /// local speech backend. Any doubt falls back to whole-recording
    /// recognition. Off by default.
    #[serde(default)]
    pub incremental_final_asr: bool,
    #[serde(default)]
    pub stateful_streaming: bool,
    #[serde(default)]
    pub qwen_demo_streaming: bool,
    #[serde(default)]
    pub offline_only: bool,
    #[serde(default)]
    pub shortcuts: VoiceShortcuts,
    #[serde(default)]
    pub hold_to_talk: HoldToTalk,
    #[serde(default = "default_translation_hotkey")]
    pub translation_hotkey: String,
    #[serde(default)]
    pub translation_instruction: String,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default)]
    pub interaction_sounds: bool,
    #[serde(default)]
    pub speech_locale: Option<String>,
    #[serde(default = "default_translation_target_languages")]
    pub translation_target_languages: Vec<String>,
    #[serde(default = "default_translation_target_language")]
    pub translation_target_language: String,
    pub microphone_id: Option<String>,
    #[serde(default)]
    pub history_retention: HistoryRetention,
    pub delete_audio_after_processing: bool,
    /// On by default: a take whose transcription failed is kept with its
    /// audio for 24 hours so it can be retried, even where the History and
    /// audio settings above would not keep it.
    #[serde(default = "default_keep_failed_takes")]
    pub keep_failed_takes: bool,
    pub auto_start: bool,
    pub clipboard_restore: bool,
    #[serde(default)]
    pub automatic_voice_mode: bool,
    /// Off by default. On: a Dictation shortcut press edits the selection
    /// read at the press (Speak to edit), dictates when nothing is selected,
    /// and only copies the result when the selection cannot be read.
    /// Automatic voice mode takes precedence.
    #[serde(default)]
    pub smart_dictate_edit: bool,
    #[serde(default = "default_decision_model")]
    pub decision_model: String,
    #[serde(default = "default_decision_quantization")]
    pub decision_quantization: String,
    /// Off by default: Dictate pastes only the final text once. On restores
    /// live provisional insertion and replacement in the captured target.
    #[serde(default)]
    pub live_target_insertion: bool,
    #[serde(default = "default_noise_suppression")]
    pub noise_suppression: String,
    #[serde(default = "default_input_gain_percent")]
    pub input_gain_percent: u16,
    #[serde(default = "default_automatic_gain")]
    pub automatic_gain: bool,
    /// The standard capture processing (QuietWhisper v2), which covers normal,
    /// quiet and whispered speech. Off falls back to the earlier normal DSP
    /// and energy VAD.
    #[serde(default = "default_quiet_mode")]
    pub quiet_mode: bool,
    pub model_id: Option<String>,
    #[serde(default = "default_model_quantization")]
    pub model_quantization: String,
    #[serde(default = "default_asr_backend")]
    pub asr_backend: String,
    /// None preserves ASR_DEVICE from the launch environment for existing users.
    #[serde(default)]
    pub asr_device: Option<AsrDevice>,
    /// Enables custom vocabulary keyword boosting from user-registered dictionary
    /// entries on Haas models (speech.cpp). Never sends screen-derived terms.
    #[serde(default = "default_speech_cpp_custom_vocab_boost")]
    pub speech_cpp_custom_vocab_boost: bool,
    /// speech.cpp Haas-ja-v1.5 transcript mode: "verbatim" (default) or "intended".
    #[serde(default = "default_speech_cpp_transcript_mode")]
    pub speech_cpp_transcript_mode: String,
    /// Optional speech.cpp Haas-ja-v1.5 streaming chunk size in ms (80..=160).
    #[serde(default)]
    pub speech_cpp_chunk_size_ms: Option<u16>,
    /// Optional Focus Mode voiceprint (.gguf) or reference recording (.wav) path
    /// for speech.cpp Haas-ja-v1.5 speaker-focused recognition.
    #[serde(default)]
    pub speech_cpp_focus_voice_path: Option<String>,
    #[serde(default = "default_api_base_url")]
    pub api_base_url: String,
    #[serde(default = "default_api_key_env_var")]
    pub api_key_env_var: String,
    #[serde(default)]
    pub text_correction_enabled: bool,
    /// Dictate with AI correction on starts correcting the last live
    /// hypothesis after stop, in parallel with final recognition, and uses
    /// that result only when the final transcript and every correction input
    /// are identical. A miss costs an extra AI request. Off by default.
    #[serde(default)]
    pub speculative_correction: bool,
    #[serde(default = "default_correction_provider")]
    pub correction_provider: String,
    #[serde(default = "default_openai_correction_model")]
    pub openai_correction_model: String,
    #[serde(default = "default_openai_reasoning_effort")]
    pub openai_reasoning_effort: String,
    #[serde(default = "default_openai_api_key_env_var")]
    pub openai_api_key_env_var: String,
    #[serde(default = "default_gemini_correction_model")]
    pub gemini_correction_model: String,
    #[serde(default = "default_gemini_api_key_env_var")]
    pub gemini_api_key_env_var: String,
    #[serde(default = "default_local_correction_base_url")]
    pub local_correction_base_url: String,
    #[serde(default = "default_local_correction_model")]
    pub local_correction_model: String,
    #[serde(default = "default_local_correction_max_tokens")]
    pub local_correction_max_tokens: usize,
    /// Lets a cloud correction provider receive screen text (the window
    /// title and technical terms near the caret). A local model on a loopback
    /// endpoint does not need it. Off by default.
    #[serde(default)]
    pub cloud_screen_context_consent: bool,
    #[serde(default = "default_correction_instruction")]
    pub correction_instruction: String,
    #[serde(default = "default_correction_mode")]
    pub correction_mode: String,
    #[serde(default = "default_enabled_correction_feature")]
    pub correction_remove_fillers: bool,
    #[serde(default = "default_enabled_correction_feature")]
    pub correction_remove_repetitions: bool,
    #[serde(default = "default_enabled_correction_feature")]
    pub correction_resolve_self_corrections: bool,
    #[serde(default = "default_enabled_correction_feature")]
    pub correction_auto_format: bool,
    #[serde(default = "default_enabled_correction_feature")]
    pub correction_improve_clarity: bool,
    #[serde(default)]
    pub custom_models: Vec<CustomModel>,
    #[serde(default)]
    pub personalization_enabled: bool,
    /// Opt-in (Issue #85): a History edit the user submits may propose a
    /// preferred-spelling suggestion. Off by default; turning it off deletes
    /// pending suggestions from edits. Nothing is learned without a submit.
    #[serde(default)]
    pub personalization_learning: bool,
    #[serde(default)]
    pub global_style_profile: Option<StyleProfile>,
    #[serde(default)]
    pub scoped_style_profiles: Vec<ScopedStyleProfile>,
    #[serde(default)]
    pub learned_style_rules: Vec<LearnedStyleRule>,
    #[serde(default)]
    pub local_server: LocalServerConfig,
}

impl Settings {
    pub fn validate(&self) -> Result<(), String> {
        crate::settings::validate(self)
    }
}

/// Stored settings with the in-process revision of the write that stored
/// them. Revisions only grow, so a reader can order snapshots that arrive
/// out of order (command results and `settings-changed` events).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SettingsSnapshot {
    pub settings: Settings,
    pub revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppContext {
    pub app_key: Option<String>,
    pub category: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StyleProfile {
    pub formality: String,
    pub detail: String,
    #[serde(default)]
    pub guidance: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScopedStyleProfile {
    pub scope: String,
    pub profile: StyleProfile,
}

/// Fixed preferences confirmed by the user; no example text is retained.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LearnedStyleRule {
    pub preference: String,
    pub scope: String,
    pub modes: Vec<String>,
}

pub const LOCAL_SERVER_FLASH_ATTN_MODES: [&str; 3] = ["auto", "on", "off"];
pub const LOCAL_SERVER_CACHE_TYPES: [&str; 7] =
    ["f16", "bf16", "q8_0", "q4_0", "q4_1", "q5_0", "q5_1"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct LocalServerConfig {
    pub executable_path: String,
    pub model_path: String,
    pub auto_start: bool,
    pub context_size: u32,
    pub gpu_layers: u32,
    /// Optional llama-server `--flash-attn` mode (`"auto"`, `"on"`, `"off"`).
    #[serde(default)]
    pub flash_attn: Option<String>,
    /// Optional ggml KV cache quantization type for K (`--cache-type-k`).
    #[serde(default)]
    pub cache_type_k: Option<String>,
    /// Optional ggml KV cache quantization type for V (`--cache-type-v`).
    #[serde(default)]
    pub cache_type_v: Option<String>,
    /// Offload all MoE experts to CPU (`-cmoe`) for dynamic GPU MoE caching.
    #[serde(default)]
    pub cpu_moe: bool,
    /// Optional CPU MoE layer count (`-ncmoe N`) for offloading MoE experts to RAM.
    #[serde(default)]
    pub n_cpu_moe: Option<u32>,
    /// Optional MoE GPU expert cache budget in MiB (`--moe-cache-mib N`).
    #[serde(default)]
    pub moe_cache_mib: Option<u32>,
    /// Auto-size the MoE GPU expert cache to fit available VRAM (`--moe-cache-fit`).
    #[serde(default)]
    pub moe_cache_fit: bool,
    /// Enable lazy tensor loading (`-lzm on`) to avoid eager Engram/shard VRAM spikes.
    #[serde(default)]
    pub lazy_mode: bool,
    /// Optional prompt/ubatch size (`-b N -ub N`, e.g. 512 on 12 GB GPUs).
    #[serde(default)]
    pub batch_size: Option<u32>,
    /// Optional extra GGUF shard paths (e.g. Qwen4 PLE/engram shards via `--shard`).
    #[serde(default)]
    pub extra_shards: Vec<String>,
    /// Pass `--reasoning off` to llama-server so thinking models answer directly.
    #[serde(default)]
    pub reasoning_off: bool,
}
impl Default for LocalServerConfig {
    fn default() -> Self {
        Self {
            executable_path: String::new(),
            model_path: String::new(),
            auto_start: false,
            context_size: 4096,
            gpu_layers: 0,
            flash_attn: None,
            cache_type_k: None,
            cache_type_v: None,
            cpu_moe: false,
            n_cpu_moe: None,
            moe_cache_mib: None,
            moe_cache_fit: false,
            lazy_mode: false,
            batch_size: None,
            extra_shards: Vec::new(),
            reasoning_off: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CustomModel {
    pub asr_backend: String,
    pub model_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceShortcuts {
    pub dictate: Vec<String>,
    pub translate: Vec<String>,
    pub ask: Vec<String>,
    pub edit: Vec<String>,
    /// Re-inserts the last delivered result. Opt-in: it has no default chord
    /// (common candidates collide with apps' own paste shortcuts), and an
    /// empty list registers nothing. Settings saved before it existed load
    /// with it empty.
    #[serde(default, rename = "pasteLast")]
    pub paste_last: Vec<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct HoldToTalk {
    pub dictate: bool,
    pub translate: bool,
    pub ask: bool,
    pub edit: bool,
}

impl HoldToTalk {
    pub(crate) fn enabled(&self, mode: crate::state::PipelineMode) -> bool {
        match mode {
            crate::state::PipelineMode::Dictate => self.dictate,
            crate::state::PipelineMode::Translate => self.translate,
            crate::state::PipelineMode::Ask => self.ask,
            crate::state::PipelineMode::Edit => self.edit,
            crate::state::PipelineMode::SelectedText => false,
        }
    }
}

impl Default for VoiceShortcuts {
    fn default() -> Self {
        Self {
            dictate: vec!["Ctrl+Shift+Space".into()],
            translate: vec!["Ctrl+Shift+Y".into()],
            ask: vec!["Ctrl+Shift+A".into()],
            edit: vec!["Ctrl+Shift+E".into()],
            paste_last: Vec::new(),
        }
    }
}

pub const ASR_BACKENDS: [&str; 7] = [
    "vibevoice",
    "faster-whisper",
    "openai-compatible",
    "speech-cpp",
    "sherpa-onnx",
    "transformers-asr",
    "mock",
];
pub const SPEECH_CPP_SUPPORTED: bool = cfg!(all(target_os = "windows", target_arch = "x86_64"));
pub const SPEECH_CPP_TRANSCRIPT_MODES: [&str; 2] = ["verbatim", "intended"];
pub const CORRECTION_PROVIDERS: [&str; 3] = ["openai", "gemini", "local"];
pub const CORRECTION_MODES: [&str; 2] = ["conservative", "intent_aware"];
pub const OPENAI_REASONING_EFFORTS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];
pub const TRANSLATION_TARGET_LANGUAGES: [&str; 8] =
    ["en", "ja", "zh", "es", "fr", "pt", "de", "ko"];
pub const SPEECH_LOCALES: [&str; 13] = [
    "ja-JP", "en-US", "en-GB", "zh-CN", "zh-TW", "ko-KR", "es-ES", "es-MX", "fr-FR", "fr-CA",
    "de-DE", "pt-BR", "pt-PT",
];

/// The backend, model ID and load format a new profile starts with. An explicit
/// speech locale takes precedence over the UI language.
pub fn default_asr_for_language(
    ui_language: &str,
    speech_locale: Option<&str>,
) -> (&'static str, Option<&'static str>, &'static str) {
    let japanese = speech_locale.map_or(ui_language == "ja", |locale| locale == "ja-JP");
    if SPEECH_CPP_SUPPORTED && japanese {
        ("speech-cpp", Some("haas-ja-v1.5"), "8bit")
    } else {
        ("faster-whisper", None, "4bit")
    }
}

/// The backend of profiles saved before the field existed, not of new ones.
fn default_asr_backend() -> String {
    "faster-whisper".into()
}

fn default_ui_language() -> String {
    "ja".into()
}

fn default_model_quantization() -> String {
    "4bit".into()
}

fn default_api_base_url() -> String {
    "https://api.openai.com/v1".into()
}

fn default_api_key_env_var() -> String {
    "OPENAI_API_KEY".into()
}

fn default_decision_model() -> String {
    "Cloudflare/clef-flash".into()
}
fn default_decision_quantization() -> String {
    "4bit".into()
}

fn default_noise_suppression() -> String {
    "medium".into()
}

fn default_correction_provider() -> String {
    "openai".into()
}

fn default_openai_correction_model() -> String {
    "gpt-5.6-luna".into()
}

fn default_openai_reasoning_effort() -> String {
    "none".into()
}

fn default_openai_api_key_env_var() -> String {
    "OPENAI_API_KEY".into()
}

fn default_gemini_correction_model() -> String {
    "gemini-flash-lite-latest".into()
}

fn default_gemini_api_key_env_var() -> String {
    "GEMINI_API_KEY".into()
}

fn default_local_correction_base_url() -> String {
    "http://127.0.0.1:11434/v1".into()
}

fn default_local_correction_model() -> String {
    "qwen3:8b".into()
}

fn default_local_correction_max_tokens() -> usize {
    4096
}

fn default_correction_instruction() -> String {
    String::new()
}

fn default_correction_mode() -> String {
    "conservative".into()
}

fn default_translation_hotkey() -> String {
    "Ctrl+Shift+T".into()
}

fn default_theme() -> String {
    "system".into()
}

fn default_translation_target_languages() -> Vec<String> {
    vec!["en".into(), "ja".into()]
}

fn default_translation_target_language() -> String {
    "en".into()
}

fn default_enabled_correction_feature() -> bool {
    true
}

fn default_keep_failed_takes() -> bool {
    true
}

fn default_input_gain_percent() -> u16 {
    100
}

fn default_automatic_gain() -> bool {
    true
}

fn default_quiet_mode() -> bool {
    true
}

fn default_speech_cpp_custom_vocab_boost() -> bool {
    true
}

fn default_speech_cpp_transcript_mode() -> String {
    "verbatim".into()
}

impl Default for Settings {
    fn default() -> Self {
        let ui_language = default_ui_language();
        let (asr_backend, model_id, model_quantization) =
            default_asr_for_language(&ui_language, None);
        Self {
            ui_language,
            setup_complete: false,
            cloud_consents: Vec::new(),
            live_preview_enabled: None,
            cloud_live_preview_enabled: false,
            live_preview_fast_decode: false,
            incremental_final_asr: false,
            stateful_streaming: false,
            qwen_demo_streaming: false,
            offline_only: false,
            shortcuts: VoiceShortcuts::default(),
            hold_to_talk: HoldToTalk::default(),
            translation_hotkey: default_translation_hotkey(),
            translation_instruction: String::new(),
            theme: default_theme(),
            interaction_sounds: false,
            speech_locale: None,
            translation_target_languages: default_translation_target_languages(),
            translation_target_language: default_translation_target_language(),
            microphone_id: None,
            history_retention: HistoryRetention::OneMonth,
            delete_audio_after_processing: true,
            keep_failed_takes: default_keep_failed_takes(),
            auto_start: false,
            clipboard_restore: true,
            automatic_voice_mode: false,
            smart_dictate_edit: false,
            decision_model: default_decision_model(),
            decision_quantization: default_decision_quantization(),
            live_target_insertion: false,
            noise_suppression: default_noise_suppression(),
            input_gain_percent: default_input_gain_percent(),
            automatic_gain: default_automatic_gain(),
            quiet_mode: default_quiet_mode(),
            model_id: model_id.map(Into::into),
            model_quantization: model_quantization.into(),
            asr_backend: asr_backend.into(),
            asr_device: None,
            speech_cpp_custom_vocab_boost: default_speech_cpp_custom_vocab_boost(),
            speech_cpp_transcript_mode: default_speech_cpp_transcript_mode(),
            speech_cpp_chunk_size_ms: None,
            speech_cpp_focus_voice_path: None,
            api_base_url: default_api_base_url(),
            api_key_env_var: default_api_key_env_var(),
            text_correction_enabled: false,
            speculative_correction: false,
            correction_provider: default_correction_provider(),
            openai_correction_model: default_openai_correction_model(),
            openai_reasoning_effort: default_openai_reasoning_effort(),
            openai_api_key_env_var: default_openai_api_key_env_var(),
            gemini_correction_model: default_gemini_correction_model(),
            gemini_api_key_env_var: default_gemini_api_key_env_var(),
            local_correction_base_url: default_local_correction_base_url(),
            local_correction_model: default_local_correction_model(),
            local_correction_max_tokens: default_local_correction_max_tokens(),
            cloud_screen_context_consent: false,
            correction_instruction: default_correction_instruction(),
            correction_mode: default_correction_mode(),
            correction_remove_fillers: true,
            correction_remove_repetitions: true,
            correction_resolve_self_corrections: true,
            correction_auto_format: true,
            correction_improve_clarity: true,
            custom_models: Vec::new(),
            personalization_enabled: false,
            personalization_learning: false,
            global_style_profile: None,
            scoped_style_profiles: Vec::new(),
            learned_style_rules: Vec::new(),
            local_server: LocalServerConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LoadModelRequest {
    pub model_id: Option<String>,
    pub quantization: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HistoryItem {
    pub id: i64,
    pub transcript_text: String,
    pub processed_text: Option<String>,
    pub source_text: Option<String>,
    pub instruction_text: Option<String>,
    pub action_kind: Option<String>,
    pub search_site: Option<String>,
    pub mode: String,
    pub asr_provider: String,
    pub llm_provider: Option<String>,
    pub target_language: Option<String>,
    pub app_category: Option<String>,
    pub duration_ms: Option<i64>,
    pub latency_ms: Option<i64>,
    pub created_at: String,
    pub has_audio: bool,
    pub retry_of_id: Option<i64>,
    /// Fixed outcome code such as `clipboard_paste` or `clipboard_only`.
    #[serde(default)]
    pub insertion_result: Option<String>,
    /// Fixed reason code for a non-confirmed outcome, never text content.
    #[serde(default)]
    pub insertion_detail: Option<String>,
    /// Set only on a failed take kept for Retry outside the History and
    /// audio settings: when it and its audio are deleted (RFC 3339, UTC).
    #[serde(default)]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistoryFilter {
    All,
    Dictate,
    Translate,
    Edit,
    Ask,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryCursor {
    pub created_at: String,
    pub id: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPage {
    pub items: Vec<HistoryItem>,
    pub retained_ids: Vec<i64>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistoryRetention {
    Never,
    #[serde(rename = "24_hours")]
    TwentyFourHours,
    OneWeek,
    #[default]
    OneMonth,
    ThreeMonths,
    OneYear,
    Forever,
}

impl HistoryRetention {
    pub fn days(self) -> Option<i64> {
        match self {
            Self::Never => Some(0),
            Self::TwentyFourHours => Some(1),
            Self::OneWeek => Some(7),
            Self::OneMonth => Some(30),
            Self::ThreeMonths => Some(90),
            Self::OneYear => Some(365),
            Self::Forever => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NewHistoryItem<'a> {
    pub transcript_text: &'a str,
    pub processed_text: Option<&'a str>,
    pub source_text: Option<&'a str>,
    pub instruction_text: Option<&'a str>,
    pub action_kind: Option<&'a str>,
    pub search_site: Option<&'a str>,
    pub mode: &'a str,
    pub asr_provider: &'a str,
    pub llm_provider: Option<&'a str>,
    pub target_language: Option<&'a str>,
    pub app_category: Option<&'a str>,
    pub duration_ms: Option<i64>,
    pub latency_ms: Option<i64>,
    pub retry_of_id: Option<i64>,
    pub insertion_result: Option<&'a str>,
    pub insertion_detail: Option<&'a str>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DictionaryEntry {
    pub id: i64,
    pub reading: String,
    pub surface: String,
    pub category: Option<String>,
    pub aliases: Vec<String>,
    pub priority: i64,
    pub app_scope: Option<String>,
    pub source: String,
    pub created_at: String,
    /// Modes whose AI text step uses this entry; empty means every mode.
    #[serde(default)]
    pub modes: Vec<String>,
}

/// Text modes an entry can be limited to. ASR hints ignore the limit,
/// because recognition runs before automatic voice routing picks a mode.
pub const DICTIONARY_MODES: [&str; 3] = ["dictate", "edit", "ask"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DictionaryMode {
    Dictate,
    Edit,
    Ask,
}

impl DictionaryMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dictate => "dictate",
            Self::Edit => "edit",
            Self::Ask => "ask",
        }
    }
}

#[derive(Debug, Clone)]
pub struct NewDictionaryEntry<'a> {
    pub reading: &'a str,
    pub surface: &'a str,
    pub category: Option<&'a str>,
    pub aliases: &'a [String],
    pub priority: i64,
    pub app_scope: Option<&'a str>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DictionaryEntryInput {
    pub reading: String,
    pub surface: String,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub priority: i64,
    #[serde(default)]
    pub app_scope: Option<String>,
    /// Empty means every mode.
    #[serde(default)]
    pub modes: Vec<String>,
}

/// Where a confirmed suggestion applies; chosen by the user at confirmation.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateScopeInput {
    #[serde(default)]
    pub app_scope: Option<String>,
    #[serde(default)]
    pub modes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DictionaryCandidate {
    pub id: i64,
    pub original_span: String,
    pub preferred_span: String,
    /// Fixed marker of the narrow rule-based detector, not a measured
    /// probability; it must not be presented as one.
    pub confidence: f64,
    pub history_id: Option<i64>,
    pub created_at: String,
    /// `correction` (an AI correction changed a spelling) or `user_edit`
    /// (the user submitted an edited History text).
    pub origin: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DictionaryImportInput {
    pub csv: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelStatus {
    pub model_id: Option<String>,
    pub quantization: String,
    pub installed: bool,
    pub state: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuDiagnostics {
    pub speech_cpp_supported: bool,
    pub status: String,
    pub adapter_name: Option<String>,
    pub driver_version: Option<String>,
    pub memory_total_mb: Option<u64>,
    pub recommendation: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingResult {
    pub text: String,
    pub insertion: String,
    pub duration_ms: u64,
    pub latency_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_locales_accept_japanese_korean_and_german() {
        // update_settings rejects any speech locale outside this allowlist.
        for locale in ["ja-JP", "ko-KR", "de-DE"] {
            assert!(
                SPEECH_LOCALES.contains(&locale),
                "{locale} must be selectable"
            );
        }
        let unique: std::collections::HashSet<_> = SPEECH_LOCALES.iter().collect();
        assert_eq!(unique.len(), SPEECH_LOCALES.len());
    }

    #[test]
    fn dictionary_entry_input_accepts_frontend_payload_without_optional_fields() {
        let input: DictionaryEntryInput = serde_json::from_str(
            r#"{
                "reading": "open ai",
                "surface": "OpenAI",
                "category": null,
                "aliases": ["ChatGPT"],
                "priority": 0
            }"#,
        )
        .unwrap();

        assert_eq!(input.category, None);
        assert_eq!(input.app_scope, None);
        assert_eq!(input.aliases, vec!["ChatGPT"]);
        assert_eq!(input.priority, 0);
    }

    #[test]
    fn legacy_settings_without_backend_deserialize_to_default() {
        let stored = r#"{
            "setupComplete": true,
            "hotkey": "Ctrl+Shift+Space",
            "microphoneId": null,
            "historyEnabled": true,
            "historyRetentionDays": 30,
            "deleteAudioAfterProcessing": true,
            "autoStart": false,
            "clipboardRestore": true,
            "modelId": null
        }"#;
        let settings: Settings = serde_json::from_str(stored).unwrap();
        assert_eq!(settings.asr_backend, "faster-whisper");
        assert_eq!(settings.model_id, None);
        assert_eq!(settings.ui_language, "ja");
        assert_eq!(settings.model_quantization, "4bit");
        assert_eq!(settings.api_base_url, "https://api.openai.com/v1");
        assert_eq!(settings.api_key_env_var, "OPENAI_API_KEY");
        assert_eq!(settings.shortcuts.translate, ["Ctrl+Shift+Y"]);
        assert_eq!(settings.shortcuts.edit, ["Ctrl+Shift+E"]);
        assert_eq!(settings.hold_to_talk, HoldToTalk::default());
        assert_eq!(settings.translation_target_languages, ["en", "ja"]);
        assert_eq!(settings.translation_target_language, "en");
        assert!(!settings.text_correction_enabled);
        assert!(!settings.speculative_correction);
        assert!(!Settings::default().speculative_correction);
        assert_eq!(
            serde_json::to_value(Settings::default()).unwrap()["speculativeCorrection"],
            false
        );
        assert_eq!(settings.correction_provider, "openai");
        assert_eq!(settings.openai_correction_model, "gpt-5.6-luna");
        assert_eq!(settings.openai_reasoning_effort, "none");
        assert_eq!(settings.openai_api_key_env_var, "OPENAI_API_KEY");
        assert_eq!(settings.gemini_correction_model, "gemini-flash-lite-latest");
        assert_eq!(settings.gemini_api_key_env_var, "GEMINI_API_KEY");
        assert_eq!(
            settings.local_correction_base_url,
            "http://127.0.0.1:11434/v1"
        );
        assert_eq!(settings.local_correction_model, "qwen3:8b");
        assert_eq!(settings.local_correction_max_tokens, 4096);
        assert!(!settings.cloud_screen_context_consent);
        assert!(!Settings::default().cloud_screen_context_consent);
        assert_eq!(
            serde_json::to_value(Settings::default()).unwrap()["cloudScreenContextConsent"],
            false
        );
        assert!(settings.correction_instruction.is_empty());
        assert_eq!(settings.correction_mode, "conservative");
        assert!(settings.correction_remove_fillers);
        assert!(settings.correction_remove_repetitions);
        assert!(settings.correction_resolve_self_corrections);
        assert!(settings.correction_auto_format);
        assert!(settings.correction_improve_clarity);
        assert!(settings.custom_models.is_empty());
        assert!(!settings.live_target_insertion);
        assert!(!settings.live_preview_fast_decode);
        assert!(!Settings::default().live_preview_fast_decode);
        assert!(!settings.incremental_final_asr);
        assert!(!Settings::default().incremental_final_asr);
        assert_eq!(
            serde_json::to_value(Settings::default()).unwrap()["incrementalFinalAsr"],
            false
        );
        assert!(!settings.automatic_voice_mode);
        assert!(!Settings::default().automatic_voice_mode);
        assert!(!settings.smart_dictate_edit);
        assert!(!Settings::default().smart_dictate_edit);
        assert_eq!(settings.decision_model, "Cloudflare/clef-flash");
        assert_eq!(settings.decision_quantization, "4bit");
    }

    #[test]
    fn default_asr_follows_the_speech_locale_then_the_ui_language() {
        const WHISPER: (&str, Option<&str>, &str) = ("faster-whisper", None, "4bit");
        let japanese = if SPEECH_CPP_SUPPORTED {
            ("speech-cpp", Some("haas-ja-v1.5"), "8bit")
        } else {
            WHISPER
        };
        for (ui_language, speech_locale, expected) in [
            ("ja", None, japanese),
            ("ja", Some("ja-JP"), japanese),
            ("en", Some("ja-JP"), japanese),
            ("en", None, WHISPER),
            ("en", Some("en-US"), WHISPER),
            ("ja", Some("en-US"), WHISPER),
        ] {
            assert_eq!(
                default_asr_for_language(ui_language, speech_locale),
                expected,
                "{ui_language} {speech_locale:?}"
            );
        }
        let settings = Settings::default();
        assert_eq!(
            (
                settings.asr_backend.as_str(),
                settings.model_id.as_deref(),
                settings.model_quantization.as_str()
            ),
            japanese
        );
    }

    #[test]
    fn quiet_mode_is_on_unless_it_was_turned_off() {
        assert!(Settings::default().quiet_mode);
        let value = serde_json::to_value(Settings::default()).unwrap();
        assert_eq!(value["quietMode"], true);
        assert!(value.get("quiet_mode").is_none());
        let legacy: Settings = serde_json::from_str(
            r#"{"setupComplete": true, "deleteAudioAfterProcessing": true, "autoStart": false, "clipboardRestore": true, "modelId": null}"#,
        )
        .unwrap();
        assert!(legacy.quiet_mode);
        let disabled: Settings = serde_json::from_str(
            r#"{"setupComplete": true, "deleteAudioAfterProcessing": true, "autoStart": false, "clipboardRestore": true, "modelId": null, "quietMode": false}"#,
        )
        .unwrap();
        assert!(!disabled.quiet_mode);
        assert_eq!(serde_json::to_value(&disabled).unwrap()["quietMode"], false);
    }

    #[test]
    fn default_settings_serialize_canonical_shortcut_arrays() {
        let value = serde_json::to_value(Settings::default()).unwrap();
        assert_eq!(value["shortcuts"]["dictate"][0], "Ctrl+Shift+Space");
        assert_eq!(value["shortcuts"]["translate"][0], "Ctrl+Shift+Y");
        assert_eq!(value["theme"], "system");
        assert_eq!(value["interactionSounds"], false);
        assert!(value["speechLocale"].is_null());
        for legacy in [
            "hotkey",
            "voiceTranslateHotkey",
            "askHotkey",
            "speakToEditHotkey",
        ] {
            assert!(value.get(legacy).is_none());
        }
    }
}
