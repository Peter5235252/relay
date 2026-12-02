//! Unified model picker data.
//!
//! The picker is one searchable, grouped list: the three cloud providers plus
//! any configured local Ollama or OpenAI-compatible models. Selecting an item
//! stores the Relay slug, which is also what conversations persist.

use gpui_kit::component::{
    searchable_list::SearchableListItem,
    select::{SearchableVec, SelectGroup, SelectState},
};
use gpui_kit::{App, AppContext as _, Entity, SharedString, Window};
use relay_core::{AppSettings, ModelSelection, Provider, models};

/// One selectable model.
#[derive(Clone)]
pub struct ModelChoice {
    /// Relay slug persisted with the conversation.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// One-line description.
    pub tagline: String,
    /// Provider display name.
    pub provider: String,
}

impl SearchableListItem for ModelChoice {
    type Value = String;

    fn title(&self) -> SharedString {
        self.name.clone().into()
    }

    fn value(&self) -> &String {
        &self.slug
    }

    fn matches(&self, query: &str) -> bool {
        let query = query.to_lowercase();
        self.name.to_lowercase().contains(&query)
            || self.tagline.to_lowercase().contains(&query)
            || self.provider.to_lowercase().contains(&query)
            || self.slug.to_lowercase().contains(&query)
    }
}

/// The picker delegate type used throughout the app.
pub type ModelSelect = Entity<SelectState<SearchableVec<SelectGroup<ModelChoice>>>>;

/// Resolve a stored slug to a concrete model. Unknown cloud slugs fall back to
/// the default model rather than breaking the chat.
pub fn resolve(slug: &str) -> ModelSelection {
    relay_engine::agent::resolve_model(slug)
}

/// Build grouped picker items for the configured settings.
///
/// `current` is the slug in use. A local model that is in use but not
/// configured in settings (a conversation saved with a custom endpoint model,
/// settings changed since) is still listed, so the picker never shows an empty
/// "Please select" for a model the chat is actually using.
pub fn groups(settings: &AppSettings, current: &str) -> Vec<SelectGroup<ModelChoice>> {
    let mut result: Vec<SelectGroup<ModelChoice>> = Vec::new();

    for provider in Provider::CLOUD {
        let items: Vec<ModelChoice> = models()
            .iter()
            .filter(|model| model.provider == provider)
            .map(|model| ModelChoice {
                slug: model.slug.to_owned(),
                name: model.name.to_owned(),
                tagline: model.tagline.to_owned(),
                provider: provider.label().to_owned(),
            })
            .collect();
        if !items.is_empty() {
            result.push(SelectGroup::new(provider.label()).items(items));
        }
    }

    let mut ready = Vec::new();
    // Bundled Nemotron variants - always available, auto-prepared on demand.
    for variant in crate::bundled::BundledVariant::all() {
        ready.push(ModelChoice {
            slug: format!("local/{}", variant.id()),
            name: variant.display_name().to_owned(),
            tagline: variant.tagline().to_owned(),
            provider: "Bundled".to_owned(),
        });
    }
    if !settings.ollama_model.trim().is_empty() {
        let model = ModelSelection::ollama(&settings.ollama_model);
        ready.push(ModelChoice {
            slug: model.slug.clone(),
            name: format!("{} · Ollama", model.name),
            tagline: "Running locally through Ollama.".to_owned(),
            provider: Provider::Ollama.label().to_owned(),
        });
    }
    let local_model = settings.local_model.trim();
    if !local_model.is_empty()
        && crate::bundled::BundledVariant::from_id(local_model).is_none()
        && crate::bundled::BundledVariant::from_model_slug(&format!("local/{local_model}"))
            .is_none()
    {
        let model = ModelSelection::openai_compatible(local_model);
        ready.push(ModelChoice {
            slug: model.slug.clone(),
            name: format!("{} · Local endpoint", model.name),
            tagline: "Served by an OpenAI-compatible endpoint.".to_owned(),
            provider: Provider::OpenAiCompatible.label().to_owned(),
        });
    }

    // Curated open-weight models. Installed ones merge into ready.
    let installed = relay_engine::local::installed_ollama_models();
    let mut installable = Vec::new();
    for model in relay_engine::local::CURATED {
        let choice = ModelChoice {
            slug: format!("ollama/{}", model.tag),
            name: model.name.to_owned(),
            tagline: format!("Local, private. License: {}.", model.license),
            provider: "Local (Ollama)".to_owned(),
        };
        if installed.iter().any(|name| {
            name == model.tag
                || name
                    .strip_prefix(model.tag)
                    .is_some_and(|rest| rest.starts_with(':'))
                || (!model.tag.contains(':') && name == &format!("{}:latest", model.tag))
        }) {
            ready.push(choice);
        } else {
            installable.push(choice);
        }
    }

    let listed = |slug: &str| {
        ready
            .iter()
            .chain(installable.iter())
            .any(|choice| choice.slug == slug)
    };
    if let Some(choice) = unlisted_local_choice(current, listed) {
        ready.push(choice);
    }

    if !ready.is_empty() {
        result.push(SelectGroup::new("Ready to use (local)").items(ready));
    }
    if !installable.is_empty() {
        result.push(SelectGroup::new("Install (needs download)").items(installable));
    }

    result
}

/// A picker entry for the in-use local model when nothing else lists it.
fn unlisted_local_choice(current: &str, listed: impl Fn(&str) -> bool) -> Option<ModelChoice> {
    if listed(current) {
        return None;
    }
    let model = ModelSelection::local_from_slug(current)?;
    let (suffix, tagline) = match model.provider {
        Provider::Ollama => (
            "Ollama",
            "In use by this chat; not in the configured Ollama model.",
        ),
        _ => (
            "Local endpoint",
            "In use by this chat; not in the configured local endpoint model.",
        ),
    };
    Some(ModelChoice {
        slug: model.slug.clone(),
        name: format!("{} · {suffix}", model.name),
        tagline: tagline.to_owned(),
        provider: model.provider.label().to_owned(),
    })
}

/// Build a fresh model select with a committed value.
pub fn model_select(
    settings: &AppSettings,
    slug: &str,
    window: &mut Window,
    cx: &mut App,
) -> ModelSelect {
    let items = SearchableVec::new(groups(settings, slug));
    let slug = slug.to_owned();
    cx.new(|cx| {
        let mut state = SelectState::new(items, None, window, cx).searchable(true);
        state.set_selected_value(&slug, window, cx);
        state
    })
}

/// Build an ungrouped string select, committed to one of `values`.
pub fn string_select(
    values: &[SharedString],
    selected: &str,
    window: &mut Window,
    cx: &mut App,
) -> Entity<SelectState<SearchableVec<SharedString>>> {
    let items = SearchableVec::new(values.to_vec());
    let selected = SharedString::from(selected);
    cx.new(|cx| {
        let mut state = SelectState::new(items, None, window, cx);
        state.set_selected_value(&selected, window, cx);
        state
    })
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn in_use_local_model_is_listed_when_nothing_else_lists_it() {
        let choice = unlisted_local_choice("local/fake-model", |_| false).expect("choice");
        assert_eq!(choice.slug, "local/fake-model");
        assert!(choice.name.starts_with("fake-model"));
        let ollama = unlisted_local_choice("ollama/qwen3:8b", |_| false).expect("choice");
        assert_eq!(ollama.slug, "ollama/qwen3:8b");
    }

    #[test]
    fn listed_and_cloud_slugs_add_nothing() {
        assert!(
            unlisted_local_choice("local/fake-model", |slug| slug == "local/fake-model").is_none()
        );
        assert!(unlisted_local_choice("gemini-3-pro", |_| false).is_none());
    }
}
