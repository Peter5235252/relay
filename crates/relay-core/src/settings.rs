//! Application settings and user-facing reasoning controls.

use serde::{Deserialize, Serialize};

use crate::DEFAULT_MODEL_SLUG;

/// How much reasoning effort to request from models that expose it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    /// Ask the model not to reason when it supports that; otherwise use its
    /// lowest setting.
    Off,
    /// Fast, shallow reasoning.
    Low,
    /// The default balance.
    #[default]
    Medium,
    /// Deeper reasoning for hard problems.
    High,
    /// The provider's maximum setting.
    Max,
}

impl ReasoningEffort {
    /// All levels, from least to most effort.
    pub const ALL: [Self; 5] = [Self::Off, Self::Low, Self::Medium, Self::High, Self::Max];

    /// Short label for settings and pickers.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::Max => "Max",
        }
    }

    /// Longer explanation for settings.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Off => "Skip deliberate reasoning when the model allows it.",
            Self::Low => "Fast responses with light reasoning.",
            Self::Medium => "A balanced default for most work.",
            Self::High => "More thought for hard or ambiguous problems.",
            Self::Max => "The deepest setting the provider offers.",
        }
    }

    /// Gemini `thinking_level` value.
    pub const fn gemini_level(self) -> Option<&'static str> {
        match self {
            Self::Off => Some("minimal"),
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::Max => Some("xhigh"),
        }
    }

    /// Anthropic `output_config.effort` value, or `None` to disable thinking.
    pub const fn anthropic_effort(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::Max => Some("max"),
        }
    }

    /// OpenAI Responses `reasoning.effort` value. `Off` omits the reasoning
    /// object rather than sending a level the model may not accept.
    pub const fn openai_effort(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::Max => Some("high"),
        }
    }

    /// Ollama `think` value.
    pub const fn ollama_level(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::Max => Some("max"),
        }
    }
}

/// Light, dark, or follow the desktop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    /// Follow the desktop's color scheme.
    #[default]
    System,
    /// Always light.
    Light,
    /// Always dark.
    Dark,
}

impl Appearance {
    /// Stable settings representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

use crate::tool::{AgentMode, McpServerConfig, ToolApproval};

/// Curated interface color preset. Presets are tuned to remain readable in both
/// light and dark appearance modes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorPreset {
    /// Relay's neutral warm ink (light) / off-white (dark) accent.
    #[default]
    Default,
    /// Blue accents.
    Ocean,
    /// Teal/green accents.
    Forest,
    /// Warm rose accents.
    Rose,
    /// Amber accents.
    Amber,
    /// Violet accents.
    Violet,
    /// Neutral graphite accents.
    Graphite,
    /// Relay's original teal accent.
    RelayTeal,
    /// Indigo accents.
    Indigo,
    /// Moss green accents.
    Moss,
    /// Saffron accents.
    Saffron,
}

impl ColorPreset {
    /// All presets in display order.
    pub const ALL: [Self; 11] = [
        Self::Default,
        Self::Ocean,
        Self::Forest,
        Self::Rose,
        Self::Amber,
        Self::Violet,
        Self::Graphite,
        Self::RelayTeal,
        Self::Indigo,
        Self::Moss,
        Self::Saffron,
    ];

    /// Stable id for persistence and lookups.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Ocean => "ocean",
            Self::Forest => "forest",
            Self::Rose => "rose",
            Self::Amber => "amber",
            Self::Violet => "violet",
            Self::Graphite => "graphite",
            Self::RelayTeal => "relay_teal",
            Self::Indigo => "indigo",
            Self::Moss => "moss",
            Self::Saffron => "saffron",
        }
    }

    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Ocean => "Ocean",
            Self::Forest => "Forest",
            Self::Rose => "Rose",
            Self::Amber => "Amber",
            Self::Violet => "Violet",
            Self::Graphite => "Graphite",
            Self::RelayTeal => "Relay teal",
            Self::Indigo => "Indigo",
            Self::Moss => "Moss",
            Self::Saffron => "Saffron",
        }
    }
}

impl std::str::FromStr for ColorPreset {
    type Err = std::convert::Infallible;

    /// Resolve from a stored id/label; unknown values fall back to `Default`.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let v = value.trim().to_ascii_lowercase();
        Ok(match v.as_str() {
            "ocean" | "blue" => Self::Ocean,
            "forest" | "green" | "teal" => Self::Forest,
            "rose" | "pink" => Self::Rose,
            "amber" | "orange" => Self::Amber,
            "violet" | "purple" => Self::Violet,
            "graphite" | "slate" | "neutral" => Self::Graphite,
            "relay teal" | "relay_teal" | "relay-teal" => Self::RelayTeal,
            "indigo" => Self::Indigo,
            "moss" => Self::Moss,
            "saffron" => Self::Saffron,
            _ => Self::Default,
        })
    }
}

/// Non-secret application preferences, persisted in SQLite.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub default_model: String,
    /// Color scheme.
    pub appearance: Appearance,
    /// Agent operating mode for terminal tools.
    pub agent_mode: AgentMode,
    /// Auto-approval policy for tool execution.
    pub tool_approval: ToolApproval,
    /// UI font family.
    pub font_family: String,
    /// Monospace font family for code.
    pub mono_font_family: String,
    /// Base UI font size in pixels.
    pub font_size: f32,
    /// Curated interface color preset.
    pub color_preset: ColorPreset,
    /// User-authored instructions appended to the active personality preset.
    pub custom_instructions: String,
    /// Active built-in or user preset id.
    pub active_preset_id: String,
    /// Show reasoning summaries in the transcript.
    pub show_thinking: bool,
    /// Submit the composer with Enter (Shift+Enter inserts a newline).
    pub send_on_enter: bool,
    /// Interactive terminal chat clears the screen and scrollback when it
    /// opens. Used by relay-cli only.
    #[serde(default = "default_clear_on_start")]
    pub clear_on_start: bool,
    /// Closing the desktop window hides Relay to the system tray instead of
    /// quitting. Ignored when no tray is available.
    pub background_on_close: bool,
    /// Show an OS notification when a reply finishes, a tool needs approval, or
    /// a turn fails while Relay's window is hidden or not focused.
    pub notify_in_background: bool,
    /// Start Relay hidden in the tray when the user logs in (desktop only).
    pub start_at_login: bool,
    /// Sampling temperature for providers that accept it.
    pub temperature: f64,
    /// Optional output cap. Zero uses the model default.
    pub max_output_tokens: u32,
    /// Requested reasoning effort.
    pub reasoning: ReasoningEffort,
    /// Maximum model turns (tool iterations) per request before the agent
    /// loop stops. Clamped to [`MIN_AGENT_ITERATIONS`]..=[`MAX_AGENT_ITERATIONS`].
    #[serde(default = "default_max_agent_iterations")]
    pub max_agent_iterations: u32,
    /// Estimated prompt size, in tokens, at which Relay compacts the
    /// conversation early. `None` turns early compaction off; Relay still
    /// compacts before the model's hard input limit. Clamped to
    /// [`MIN_COMPACTION_TRIGGER_TOKENS`]..=[`MAX_COMPACTION_TRIGGER_TOKENS`]
    /// by `normalize`, and to each model's own ceiling when used.
    #[serde(default = "default_compaction_trigger_tokens")]
    pub compaction_trigger_tokens: Option<u32>,
    /// Ollama endpoint.
    pub ollama_base_url: String,
    /// Preferred Ollama model.
    pub ollama_model: String,
    /// OpenAI-compatible endpoint.
    pub local_base_url: String,
    /// Preferred local endpoint model.
    pub local_model: String,
    /// Selected bundled Nemotron variant id (e.g. standard/uncensored).
    pub bundled_model_variant: String,
    /// Context window (tokens) for the bundled Nemotron llama-server.
    #[serde(default = "default_bundled_context_size")]
    pub bundled_context_size: u32,
    /// Whether the welcome panel has been dismissed.
    pub onboarding_complete: bool,
    /// Legacy Chat/Work mode, read only to migrate old settings (a saved
    /// `"chat"` becomes Plan mode in `normalize`). Never written back.
    #[serde(default, rename = "interaction_mode", skip_serializing)]
    pub legacy_interaction_mode: Option<String>,
    /// Configured external MCP (Model Context Protocol) servers (stdio).
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    /// Unix timestamp of the last automatic memory summary.
    #[serde(default)]
    pub last_memory_summary_at: i64,
    /// Folder last chosen as a workspace in the desktop app.
    #[serde(default)]
    pub last_workspace: Option<String>,
}

fn default_clear_on_start() -> bool {
    true
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            default_model: DEFAULT_MODEL_SLUG.to_owned(),
            appearance: Appearance::System,
            agent_mode: AgentMode::Plan,
            tool_approval: ToolApproval::None,
            font_family: "Inter".to_owned(),
            mono_font_family: "JetBrains Mono".to_owned(),
            font_size: 15.0,
            color_preset: ColorPreset::Default,
            custom_instructions: String::new(),
            active_preset_id: "balanced".to_owned(),
            show_thinking: true,
            send_on_enter: true,
            clear_on_start: true,
            background_on_close: true,
            notify_in_background: true,
            start_at_login: false,
            temperature: 0.7,
            max_output_tokens: 0,
            reasoning: ReasoningEffort::Medium,
            max_agent_iterations: DEFAULT_MAX_AGENT_ITERATIONS,
            compaction_trigger_tokens: default_compaction_trigger_tokens(),
            ollama_base_url: "http://localhost:11434".to_owned(),
            ollama_model: String::new(),
            local_base_url: "http://localhost:8000/v1".to_owned(),
            local_model: String::new(),
            bundled_model_variant: "Nemotron-3.5-Bolt-E4B-Q4_K_M".to_owned(),
            bundled_context_size: 4096,
            onboarding_complete: false,
            legacy_interaction_mode: None,
            mcp_servers: Vec::new(),
            last_memory_summary_at: 0,
            last_workspace: None,
        }
    }
}

impl AppSettings {
    /// Clamp values and normalize endpoints before saving.
    pub fn normalize(&mut self) {
        self.default_model = self.default_model.trim().to_owned();
        if self.default_model.is_empty()
            || (crate::find_model(&self.default_model).is_none()
                && crate::ModelSelection::local_from_slug(&self.default_model).is_none())
        {
            self.default_model = DEFAULT_MODEL_SLUG.to_owned();
        }
        self.temperature = self.temperature.clamp(0.0, 2.0);
        self.max_output_tokens = self.max_output_tokens.min(1_000_000);
        self.font_size = self.font_size.clamp(11.0, 24.0);
        self.max_agent_iterations = self
            .max_agent_iterations
            .clamp(MIN_AGENT_ITERATIONS, MAX_AGENT_ITERATIONS);
        self.compaction_trigger_tokens =
            crate::compaction::clamp_trigger(self.compaction_trigger_tokens);
        if self.font_family.trim().is_empty() {
            self.font_family = "Inter".to_owned();
        }
        if self.mono_font_family.trim().is_empty() {
            self.mono_font_family = "JetBrains Mono".to_owned();
        }
        self.ollama_base_url = normalize_url(&self.ollama_base_url);
        self.local_base_url = normalize_url(&self.local_base_url);
        self.ollama_model = self.ollama_model.trim().to_owned();
        self.local_model = self.local_model.trim().to_owned();
        self.bundled_model_variant = self.bundled_model_variant.trim().to_owned();
        if self.bundled_model_variant.is_empty() {
            self.bundled_model_variant = "Nemotron-3.5-Bolt-E4B-Q4_K_M".to_owned();
        }
        self.bundled_context_size = self.bundled_context_size.clamp(512, 32768);
        // One-time migration: Chat mode is gone, the closest agentic
        // equivalent is read-only Plan mode. "work"/unknown values change nothing.
        if let Some(legacy) = self.legacy_interaction_mode.take()
            && legacy.trim().eq_ignore_ascii_case("chat")
        {
            self.agent_mode = AgentMode::Plan;
        }
        if self.active_preset_id.trim().is_empty() {
            self.active_preset_id = "balanced".to_owned();
        }
    }
}

/// Default cap on model turns per request in the agent loop.
pub const DEFAULT_MAX_AGENT_ITERATIONS: u32 = 25;
/// Smallest accepted agent iteration cap.
pub const MIN_AGENT_ITERATIONS: u32 = 1;
/// Largest accepted agent iteration cap.
pub const MAX_AGENT_ITERATIONS: u32 = 200;

fn default_max_agent_iterations() -> u32 {
    DEFAULT_MAX_AGENT_ITERATIONS
}

fn default_compaction_trigger_tokens() -> Option<u32> {
    Some(crate::compaction::DEFAULT_COMPACTION_TRIGGER_TOKENS)
}

fn default_bundled_context_size() -> u32 {
    4096
}

fn normalize_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        String::new()
    } else {
        trimmed.to_owned()
    }
}

/// API keys loaded from the OS keyring or environment.
///
/// The values are not serializable and never written to SQLite.
#[derive(Clone, Default)]
pub struct ProviderKeys {
    /// Gemini Developer API key.
    pub gemini: Option<String>,
    /// Anthropic API key.
    pub anthropic: Option<String>,
    /// OpenAI API key.
    pub openai: Option<String>,
    /// Optional bearer token for a local OpenAI-compatible endpoint.
    pub local: Option<String>,
}

impl std::fmt::Debug for ProviderKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderKeys")
            .field("gemini", &self.gemini.as_ref().map(|_| "<redacted>"))
            .field("anthropic", &self.anthropic.as_ref().map(|_| "<redacted>"))
            .field("openai", &self.openai.as_ref().map(|_| "<redacted>"))
            .field("local", &self.local.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl ProviderKeys {
    /// Key for a cloud provider.
    pub fn for_provider(&self, provider: crate::Provider) -> Option<&str> {
        match provider {
            crate::Provider::Gemini => self.gemini.as_deref(),
            crate::Provider::Anthropic => self.anthropic.as_deref(),
            crate::Provider::OpenAi => self.openai.as_deref(),
            crate::Provider::OpenAiCompatible => self.local.as_deref(),
            crate::Provider::Ollama => None,
        }
    }

    /// Whether at least one provider is configured.
    pub fn any_configured(&self) -> bool {
        self.gemini.is_some() || self.anthropic.is_some() || self.openai.is_some()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn color_presets_keep_legacy_names_and_round_trip() {
        use std::str::FromStr as _;
        for (id, preset) in [
            ("default", ColorPreset::Default),
            ("ocean", ColorPreset::Ocean),
            ("forest", ColorPreset::Forest),
            ("graphite", ColorPreset::Graphite),
        ] {
            let parsed: ColorPreset =
                serde_json::from_str(&format!("\"{id}\"")).unwrap_or_default();
            assert_eq!(parsed, preset);
        }
        let mut ids = std::collections::HashSet::new();
        for preset in ColorPreset::ALL {
            assert!(ids.insert(preset.id()));
            assert_eq!(
                serde_json::to_string(&preset).ok(),
                Some(format!("\"{}\"", preset.id()))
            );
            assert_eq!(ColorPreset::from_str(preset.label()), Ok(preset));
        }
        // "teal" stays an alias of Forest; the original teal is "Relay teal".
        assert_eq!(ColorPreset::from_str("teal"), Ok(ColorPreset::Forest));
    }

    use super::*;

    fn load(json: &str) -> AppSettings {
        let mut s: AppSettings = serde_json::from_str(json).unwrap();
        s.normalize();
        s
    }

    #[test]
    fn legacy_chat_mode_migrates_to_plan_and_is_not_written_back() {
        let build = serde_json::to_value(AgentMode::Build).unwrap();
        let blob = format!(r#"{{"agent_mode":{build},"interaction_mode":"chat"}}"#);
        let s = load(&blob);
        assert_eq!(s.agent_mode, AgentMode::Plan);
        let saved = serde_json::to_string(&s).unwrap();
        assert!(!saved.contains("interaction_mode"));
        assert_eq!(load(&saved).agent_mode, AgentMode::Plan);
    }

    #[test]
    fn legacy_work_missing_or_unknown_mode_keeps_agent_mode() {
        let build = serde_json::to_value(AgentMode::Build).unwrap();
        for extra in [
            r#","interaction_mode":"work""#,
            "",
            r#","interaction_mode":"bogus""#,
        ] {
            let s = load(&format!(r#"{{"agent_mode":{build}{extra}}}"#));
            assert_eq!(s.agent_mode, AgentMode::Build, "extra={extra}");
            assert!(
                !serde_json::to_string(&s)
                    .unwrap()
                    .contains("interaction_mode")
            );
        }
    }

    #[test]
    fn background_on_close_defaults_on_for_old_settings() {
        let old: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(old.background_on_close);
        let off: AppSettings = serde_json::from_str(r#"{"background_on_close":false}"#).unwrap();
        assert!(!off.background_on_close);
    }

    #[test]
    fn background_extras_default_for_old_settings() {
        let old: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(old.notify_in_background);
        assert!(!old.start_at_login);
        let set: AppSettings =
            serde_json::from_str(r#"{"notify_in_background":false,"start_at_login":true}"#)
                .unwrap();
        assert!(!set.notify_in_background);
        assert!(set.start_at_login);
    }

    #[test]
    fn max_agent_iterations_defaults_and_clamps() {
        let old: AppSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(old.max_agent_iterations, DEFAULT_MAX_AGENT_ITERATIONS);
        let mut s = AppSettings {
            max_agent_iterations: 0,
            ..AppSettings::default()
        };
        s.normalize();
        assert_eq!(s.max_agent_iterations, MIN_AGENT_ITERATIONS);
        s.max_agent_iterations = 10_000;
        s.normalize();
        assert_eq!(s.max_agent_iterations, MAX_AGENT_ITERATIONS);
    }

    #[test]
    fn compaction_trigger_defaults_for_old_settings_files() {
        let old: AppSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(old.compaction_trigger_tokens, Some(200_000));
        assert_eq!(
            AppSettings::default().compaction_trigger_tokens,
            Some(200_000)
        );
    }

    #[test]
    fn compaction_trigger_can_be_off_and_round_trips() {
        let off: AppSettings =
            serde_json::from_str(r#"{"compaction_trigger_tokens":null}"#).unwrap();
        assert_eq!(off.compaction_trigger_tokens, None);
        let saved = serde_json::to_string(&off).unwrap();
        assert!(saved.contains("\"compaction_trigger_tokens\":null"));
        assert_eq!(load(&saved).compaction_trigger_tokens, None);
        let custom: AppSettings =
            serde_json::from_str(r#"{"compaction_trigger_tokens":123456}"#).unwrap();
        assert_eq!(custom.compaction_trigger_tokens, Some(123_456));
    }

    #[test]
    fn compaction_trigger_is_clamped_to_the_accepted_range() {
        let mut s = AppSettings {
            compaction_trigger_tokens: Some(10),
            ..AppSettings::default()
        };
        s.normalize();
        assert_eq!(
            s.compaction_trigger_tokens,
            Some(crate::MIN_COMPACTION_TRIGGER_TOKENS)
        );
        s.compaction_trigger_tokens = Some(u32::MAX);
        s.normalize();
        assert_eq!(
            s.compaction_trigger_tokens,
            Some(crate::MAX_COMPACTION_TRIGGER_TOKENS)
        );
        s.compaction_trigger_tokens = None;
        s.normalize();
        assert_eq!(s.compaction_trigger_tokens, None);
    }

    #[test]
    fn settings_defaults_are_valid() {
        let mut settings = AppSettings::default();
        settings.normalize();
        assert_eq!(settings.default_model, DEFAULT_MODEL_SLUG);
        assert_eq!(settings.active_preset_id, "balanced");
        assert!(settings.send_on_enter);
        assert_eq!(settings.ollama_base_url, "http://localhost:11434");
    }

    #[test]
    fn normalize_trims_urls_and_clamps_temperature() {
        let mut settings = AppSettings {
            temperature: 5.0,
            ollama_base_url: " http://localhost:11434/ ".to_owned(),
            local_base_url: "http://localhost:8080/v1/".to_owned(),
            default_model: "not-real".to_owned(),
            ..Default::default()
        };
        settings.normalize();
        assert_eq!(settings.temperature, 2.0);
        assert_eq!(settings.ollama_base_url, "http://localhost:11434");
        assert_eq!(settings.local_base_url, "http://localhost:8080/v1");
        assert_eq!(settings.default_model, DEFAULT_MODEL_SLUG);
    }

    #[test]
    fn effort_maps_to_provider_vocabularies() {
        assert_eq!(ReasoningEffort::Max.gemini_level(), Some("xhigh"));
        assert_eq!(ReasoningEffort::Max.anthropic_effort(), Some("max"));
        assert_eq!(ReasoningEffort::Max.openai_effort(), Some("high"));
        assert_eq!(ReasoningEffort::Off.anthropic_effort(), None);
        assert_eq!(ReasoningEffort::Off.ollama_level(), None);
    }
}
