//! Saved versus effective settings.
//!
//! The database holds the user's *saved* preferences, shared with the desktop
//! app. A run can layer *overrides* on top (`--approval all`, `/model x`, ...)
//! that apply to this process only. [`SettingsState`] keeps the three pieces
//! apart and is the only way to touch them:
//!
//! - behaviour reads [`SettingsState::effective`] (saved + overrides);
//! - [`SettingsState::persist`] writes the stored copy plus the one change it is
//!   given, never the overrides, and applies that change to the effective view
//!   as well so an explicit `settings set` wins over an override of that key;
//! - [`SettingsState::override_session`] changes the effective view only;
//! - [`SettingsState::persist_overrides`] is `--save`: it bakes the overrides in.
//!
//! There is deliberately no way to write the effective settings to the store.

use relay_core::{AgentMode, AppSettings, ReasoningEffort, ToolApproval};
use relay_store::Store;

use crate::error::CliError;

/// One generation-affecting setting a run can override.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// The default model (what new conversations start with).
    Model(String),
    Reasoning(ReasoningEffort),
    Temperature(f64),
    /// Output cap; zero uses the model default.
    MaxOutput(u32),
    /// Context compaction trigger in tokens; `None` is off (the model's
    /// hard limit still applies).
    CompactAt(Option<u32>),
    Preset(String),
    Instructions(String),
    Agent(AgentMode),
    Approval(ToolApproval),
    ShowThinking(bool),
}

impl Change {
    /// Write this value into `settings`.
    pub fn apply_to(&self, settings: &mut AppSettings) {
        match self {
            Self::Model(slug) => settings.default_model.clone_from(slug),
            Self::Reasoning(effort) => settings.reasoning = *effort,
            Self::Temperature(value) => settings.temperature = *value,
            Self::MaxOutput(tokens) => settings.max_output_tokens = *tokens,
            Self::CompactAt(trigger) => settings.compaction_trigger_tokens = *trigger,
            Self::Preset(id) => settings.active_preset_id.clone_from(id),
            Self::Instructions(text) => settings.custom_instructions.clone_from(text),
            Self::Agent(mode) => settings.agent_mode = *mode,
            Self::Approval(policy) => settings.tool_approval = *policy,
            Self::ShowThinking(show) => settings.show_thinking = *show,
        }
    }

    /// Whether two changes target the same setting.
    fn same_setting(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

/// This run's overrides, at most one per setting (the latest wins).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Overrides(Vec<Change>);

impl Overrides {
    fn set(&mut self, change: Change) {
        self.0.retain(|existing| !existing.same_setting(&change));
        self.0.push(change);
    }

    fn clear(&mut self, change: &Change) {
        self.0.retain(|existing| !existing.same_setting(change));
    }

    fn apply(&self, settings: &mut AppSettings) {
        for change in &self.0 {
            change.apply_to(settings);
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The stored settings, this run's overrides, and their combination.
pub struct SettingsState {
    saved: AppSettings,
    overrides: Overrides,
    effective: AppSettings,
}

impl SettingsState {
    pub fn new(saved: AppSettings) -> Self {
        Self {
            effective: saved.clone(),
            saved,
            overrides: Overrides::default(),
        }
    }

    /// What behaviour should read: saved settings plus this run's overrides.
    pub fn effective(&self) -> &AppSettings {
        &self.effective
    }

    /// The stored copy (as of the last write by this process).
    #[allow(dead_code)]
    pub fn saved(&self) -> &AppSettings {
        &self.saved
    }

    #[allow(dead_code)]
    pub fn overrides(&self) -> &Overrides {
        &self.overrides
    }

    fn recompute(&mut self) {
        let mut effective = self.saved.clone();
        self.overrides.apply(&mut effective);
        effective.normalize();
        self.effective = effective;
    }

    /// Override a setting for this run only. Nothing is written.
    pub fn override_session(&mut self, change: Change) {
        self.overrides.set(change);
        self.recompute();
    }

    /// Persist one explicit change.
    ///
    /// `change` runs on a fresh copy of the *stored* settings (so a concurrent
    /// desktop edit of another key is not clobbered and overrides are never
    /// written), then again on the effective view. It must be a pure
    /// assignment: it is run twice, and the first failure aborts before
    /// anything is written.
    pub fn persist(
        &mut self,
        store: &Store,
        mut change: impl FnMut(&mut AppSettings) -> Result<(), CliError>,
    ) -> Result<(), CliError> {
        let mut next = store
            .load_settings()
            .map_err(|error| error.to_string())
            .unwrap_or_else(|_| self.saved.clone());
        change(&mut next)?;
        let mut effective = self.effective.clone();
        change(&mut effective)?;
        store
            .save_settings(&next)
            .map_err(|error| error.to_string())?;
        self.saved = store.load_settings().map_err(|error| error.to_string())?;
        effective.normalize();
        self.effective = effective;
        Ok(())
    }

    /// `--save`: persist these changes as the new defaults (one write) and
    /// retire their overrides. Overrides of other settings stay session-only.
    pub fn persist_changes(&mut self, store: &Store, changes: &[Change]) -> Result<(), CliError> {
        self.persist(store, |settings| {
            for change in changes {
                change.apply_to(settings);
            }
            Ok(())
        })?;
        for change in changes {
            self.overrides.clear(change);
        }
        self.recompute();
        Ok(())
    }

    /// `settings reset`: stored settings return to the defaults and every
    /// override of this run is dropped.
    pub fn reset(&mut self, store: &Store) -> Result<(), CliError> {
        store
            .save_settings(&AppSettings::default())
            .map_err(|error| error.to_string())?;
        self.saved = store.load_settings().map_err(|error| error.to_string())?;
        self.overrides = Overrides::default();
        self.recompute();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]
    use super::*;
    use relay_store::DatabaseKey;

    fn store() -> Store {
        Store::open_in_memory(&DatabaseKey::new([7; 32])).expect("in-memory store")
    }

    fn state(store: &Store) -> SettingsState {
        SettingsState::new(store.load_settings().expect("load"))
    }

    #[test]
    fn override_is_effective_but_never_stored() {
        let store = store();
        let mut state = state(&store);
        state.override_session(Change::Approval(ToolApproval::All));
        state.override_session(Change::Temperature(0.1));
        assert_eq!(state.effective().tool_approval, ToolApproval::All);
        assert_eq!(state.saved().tool_approval, ToolApproval::None);

        // An unrelated explicit write must not bake the overrides in.
        state
            .persist(&store, |s| {
                s.send_on_enter = false;
                Ok(())
            })
            .expect("persist");
        let stored = store.load_settings().expect("load");
        assert_eq!(stored.tool_approval, ToolApproval::None);
        assert!((stored.temperature - AppSettings::default().temperature).abs() < 1e-9);
        assert!(!stored.send_on_enter);
        // The override survives the write.
        assert_eq!(state.effective().tool_approval, ToolApproval::All);
        assert!(!state.effective().send_on_enter);
        assert_eq!(state.saved(), &stored);
    }

    #[test]
    fn persisting_one_key_persists_only_that_key() {
        let store = store();
        let mut state = state(&store);
        state.override_session(Change::Model("local/standard".to_owned()));
        state.override_session(Change::Reasoning(ReasoningEffort::Max));
        state
            .persist(&store, |s| {
                s.max_agent_iterations = 7;
                Ok(())
            })
            .expect("persist");
        let stored = store.load_settings().expect("load");
        let defaults = AppSettings::default();
        assert_eq!(stored.max_agent_iterations, 7);
        assert_eq!(stored.default_model, defaults.default_model);
        assert_eq!(stored.reasoning, defaults.reasoning);
    }

    #[test]
    fn explicit_set_wins_over_an_override_of_the_same_key() {
        let store = store();
        let mut state = state(&store);
        state.override_session(Change::Approval(ToolApproval::All));
        state
            .persist(&store, |s| {
                s.tool_approval = ToolApproval::NonDestructive;
                Ok(())
            })
            .expect("persist");
        assert_eq!(
            state.effective().tool_approval,
            ToolApproval::NonDestructive
        );
        assert_eq!(
            store.load_settings().expect("load").tool_approval,
            ToolApproval::NonDestructive
        );
    }

    #[test]
    fn failed_change_writes_nothing() {
        let store = store();
        let mut state = state(&store);
        let result = state.persist(&store, |s| {
            s.send_on_enter = false;
            Err(CliError::usage("bad"))
        });
        assert!(result.is_err());
        assert!(store.load_settings().expect("load").send_on_enter);
        assert!(state.effective().send_on_enter);
    }

    #[test]
    fn save_persists_the_changes_and_retires_their_overrides() {
        let store = store();
        let mut state = state(&store);
        state.override_session(Change::Temperature(0.0));
        let changes = [
            Change::Approval(ToolApproval::All),
            Change::Instructions("be brief".to_owned()),
        ];
        state.persist_changes(&store, &changes).expect("save");
        let stored = store.load_settings().expect("load");
        assert_eq!(stored.tool_approval, ToolApproval::All);
        assert_eq!(stored.custom_instructions, "be brief");
        // The unrelated session override is neither saved nor lost.
        assert!((stored.temperature - AppSettings::default().temperature).abs() < 1e-9);
        assert!(state.effective().temperature.abs() < 1e-9);
        assert!(!state.overrides().is_empty());
        assert_eq!(state.effective().tool_approval, ToolApproval::All);
    }

    #[test]
    fn latest_override_wins() {
        let store = store();
        let mut state = state(&store);
        state.override_session(Change::Approval(ToolApproval::All));
        state.override_session(Change::Approval(ToolApproval::None));
        assert_eq!(state.effective().tool_approval, ToolApproval::None);
    }

    #[test]
    fn reset_restores_defaults_and_drops_overrides() {
        let store = store();
        let mut state = state(&store);
        state
            .persist(&store, |s| {
                s.send_on_enter = false;
                Ok(())
            })
            .expect("persist");
        state.override_session(Change::Approval(ToolApproval::All));
        state.reset(&store).expect("reset");
        assert_eq!(state.effective(), &AppSettings::default());
        assert_eq!(store.load_settings().expect("load"), AppSettings::default());
    }
}
