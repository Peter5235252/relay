//! Personality presets.

use serde::{Deserialize, Serialize};

/// A model personality preset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersonalityPreset {
    /// Stable identifier. Built-ins use names; user presets use UUIDs.
    pub id: String,
    /// Display name.
    pub name: String,
    /// One-line description.
    pub description: String,
    /// Instructions appended to the base prompt.
    pub instructions: String,
    /// Whether this preset ships with Relay.
    pub builtin: bool,
}

struct Builtin {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    instructions: &'static str,
}

const BUILTINS: &[Builtin] = &[
    Builtin {
        id: "balanced",
        name: "Balanced",
        description: "Clear, practical answers with just enough detail.",
        instructions: "Match the depth of your answer to the question. Prefer concrete examples and plain language. Ask a clarifying question only when a wrong assumption would waste significant effort.",
    },
    Builtin {
        id: "concise",
        name: "Concise",
        description: "Lead with the answer. No preamble.",
        instructions: "Answer in the fewest words that fully solve the problem. Lead with the result. Omit restating the question, preamble, and optional tangents. Use short paragraphs or bullets.",
    },
    Builtin {
        id: "analyst",
        name: "Analyst",
        description: "Rigorous reasoning, explicit assumptions, tradeoffs.",
        instructions: "Think like a rigorous analyst. Separate facts from assumptions, quantify when possible, surface tradeoffs, and state your confidence. Use structure only when it improves clarity.",
    },
    Builtin {
        id: "creative",
        name: "Creative partner",
        description: "Unexpected angles and vivid, accurate writing.",
        instructions: "Be an imaginative collaborator. Offer unexpected angles and vivid examples while keeping factual claims accurate. Generate several distinct options before recommending one.",
    },
    Builtin {
        id: "socratic",
        name: "Socratic tutor",
        description: "Teach through focused questions and worked reasoning.",
        instructions: "Teach by asking focused questions and building on what the learner already knows. Explain the reasoning behind each step. Do not hand over the final answer until the learner has had a chance to try.",
    },
    Builtin {
        id: "engineer",
        name: "Staff engineer",
        description: "Simple designs, failure modes, migration risk.",
        instructions: "Act as a pragmatic staff engineer. Favor simple, maintainable designs. Call out failure modes, migration risk, and testability. Include code only when it clarifies the design.",
    },
];

/// The built-in personality presets.
pub fn builtin_presets() -> Vec<PersonalityPreset> {
    BUILTINS
        .iter()
        .map(|preset| PersonalityPreset {
            id: preset.id.to_owned(),
            name: preset.name.to_owned(),
            description: preset.description.to_owned(),
            instructions: preset.instructions.to_owned(),
            builtin: true,
        })
        .collect()
}

/// Look up a built-in preset by id.
pub fn find_builtin_preset(id: &str) -> Option<PersonalityPreset> {
    BUILTINS
        .iter()
        .find(|preset| preset.id == id)
        .map(|preset| PersonalityPreset {
            id: preset.id.to_owned(),
            name: preset.name.to_owned(),
            description: preset.description.to_owned(),
            instructions: preset.instructions.to_owned(),
            builtin: true,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_builtin_ids_are_unique_and_resolvable() {
        let presets = builtin_presets();
        assert_eq!(presets.len(), 6);
        let mut ids = std::collections::HashSet::new();
        for preset in &presets {
            assert!(preset.builtin);
            assert!(ids.insert(preset.id.clone()));
            assert_eq!(
                find_builtin_preset(&preset.id).map(|p| p.instructions),
                Some(preset.instructions.clone())
            );
        }
    }
}
