//! Bundled developer fonts embedded in the binary.

use std::borrow::Cow;

/// A font option exposed in settings.
#[derive(Debug, Clone, Copy)]
pub struct BundledFont {
    pub family: &'static str,
}

pub const UI_FONTS: &[BundledFont] = &[
    BundledFont { family: "Inter" },
    BundledFont {
        family: "Fira Sans",
    },
    BundledFont {
        family: "Noto Sans",
    },
    BundledFont {
        family: "DejaVu Sans",
    },
];

pub const MONO_FONTS: &[BundledFont] = &[
    BundledFont {
        family: "JetBrains Mono",
    },
    BundledFont {
        family: "Source Code Pro",
    },
    BundledFont {
        family: "IBM Plex Mono",
    },
    BundledFont {
        family: "DejaVu Sans Mono",
    },
    BundledFont {
        family: "Fira Code",
    },
];

const FIRA_SANS_REGULAR: &[u8] = include_bytes!("../assets/fonts/FiraSans-Regular.ttf");
const JETBRAINS_MONO_REGULAR: &[u8] = include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf");
const JETBRAINS_MONO_BOLD: &[u8] = include_bytes!("../assets/fonts/JetBrainsMono-Bold.ttf");
const SOURCE_CODE_PRO_REGULAR: &[u8] = include_bytes!("../assets/fonts/SourceCodePro-Regular.ttf");
const IBM_PLEX_MONO_REGULAR: &[u8] = include_bytes!("../assets/fonts/IBMPlexMono-Regular.ttf");
const INTER_REGULAR: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
const INTER_MEDIUM: &[u8] = include_bytes!("../assets/fonts/Inter-Medium.ttf");
const INTER_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/Inter-SemiBold.ttf");
const SOURCE_SERIF_REGULAR: &[u8] = include_bytes!("../assets/fonts/SourceSerif4-Regular.ttf");
const SOURCE_SERIF_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/SourceSerif4-Semibold.ttf");

/// Families Relay's own design depends on (body, headings, code). They are
/// always registered, whatever the user picked in settings.
const BRAND_FAMILIES: [&str; 3] = ["Inter", "Source Serif 4", "JetBrains Mono"];

/// Embedded font faces for a family, if Relay bundles it. Other families
/// (Noto, DejaVu, Fira Code, ...) come from the system.
fn embedded_faces(family: &str) -> &'static [&'static [u8]] {
    match family {
        "Inter" => &[INTER_REGULAR, INTER_MEDIUM, INTER_SEMIBOLD],
        "Source Serif 4" => &[SOURCE_SERIF_REGULAR, SOURCE_SERIF_SEMIBOLD],
        "JetBrains Mono" => &[JETBRAINS_MONO_REGULAR, JETBRAINS_MONO_BOLD],
        "Fira Sans" => &[FIRA_SANS_REGULAR],
        "Source Code Pro" => &[SOURCE_CODE_PRO_REGULAR],
        "IBM Plex Mono" => &[IBM_PLEX_MONO_REGULAR],
        _ => &[],
    }
}

/// Embedded families the given selection needs: Relay's brand families plus
/// the chosen UI and mono fonts, when those are embedded.
fn needed_families(ui_family: &str, mono_family: &str) -> Vec<&'static str> {
    let mut out = BRAND_FAMILIES.to_vec();
    for family in [ui_family, mono_family] {
        if let Some(known) = UI_FONTS
            .iter()
            .chain(MONO_FONTS)
            .map(|font| font.family)
            .find(|known| *known == family.trim())
            && !embedded_faces(known).is_empty()
            && !out.contains(&known)
        {
            out.push(known);
        }
    }
    out
}

/// Families already handed to the text system.
static REGISTERED: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

/// Register the embedded fonts the current settings need, skipping any that
/// are already registered. Call again after the font settings change so a new
/// choice takes effect without a restart.
pub fn register_for(cx: &gpui_kit::App, settings: &relay_core::AppSettings) {
    let Ok(mut registered) = REGISTERED.lock() else {
        return;
    };
    let mut fonts: Vec<Cow<'static, [u8]>> = Vec::new();
    let mut added = Vec::new();
    for family in needed_families(&settings.font_family, &settings.mono_font_family) {
        if registered.contains(&family) {
            continue;
        }
        for bytes in embedded_faces(family) {
            fonts.push(Cow::Borrowed(*bytes));
        }
        added.push(family);
    }
    if fonts.is_empty() {
        return;
    }
    match cx.text_system().add_fonts(fonts) {
        Ok(()) => registered.extend(added),
        Err(err) => tracing::warn!(%err, "failed to register bundled fonts"),
    }
}

pub fn ui_font_labels() -> Vec<gpui_kit::SharedString> {
    UI_FONTS
        .iter()
        .map(|f| gpui_kit::SharedString::from(f.family))
        .collect()
}

pub fn mono_font_labels() -> Vec<gpui_kit::SharedString> {
    MONO_FONTS
        .iter()
        .map(|f| gpui_kit::SharedString::from(f.family))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_need_only_the_brand_families() {
        assert_eq!(
            needed_families("Inter", "JetBrains Mono"),
            vec!["Inter", "Source Serif 4", "JetBrains Mono"]
        );
    }

    #[test]
    fn selected_embedded_fonts_are_added() {
        assert_eq!(
            needed_families("Fira Sans", "IBM Plex Mono"),
            vec![
                "Inter",
                "Source Serif 4",
                "JetBrains Mono",
                "Fira Sans",
                "IBM Plex Mono"
            ]
        );
    }

    #[test]
    fn unknown_families_register_nothing_extra() {
        assert_eq!(needed_families("Comic Sans", "Courier"), BRAND_FAMILIES);
    }

    #[test]
    fn every_embedded_family_is_selectable_or_brand() {
        for family in [
            "Inter",
            "Fira Sans",
            "JetBrains Mono",
            "Source Code Pro",
            "IBM Plex Mono",
        ] {
            assert!(!embedded_faces(family).is_empty());
            assert!(
                UI_FONTS
                    .iter()
                    .chain(MONO_FONTS)
                    .any(|font| font.family == family)
            );
        }
        assert_eq!(embedded_faces("Source Serif 4").len(), 2);
    }

    /// Covers the patched GPUI text system (third_party/README.md): fonts added
    /// while the background system font scan is still running are queued, then
    /// applied when the first lookup joins the scan.
    #[test]
    #[allow(clippy::expect_used)]
    fn fonts_added_before_the_system_scan_joins_are_kept() {
        use gpui_kit::PlatformTextSystem as _;

        let text_system = gpui_wgpu::CosmicTextSystem::new("Fira Sans");
        text_system
            .add_fonts(vec![Cow::Borrowed(FIRA_SANS_REGULAR)])
            .expect("queue embedded font");

        // The first query joins the scan and applies the queued font.
        let names = text_system.all_font_names();
        assert!(names.iter().any(|name| name == "Fira Sans"), "{names:?}");

        let font = gpui_kit::font("Fira Sans");
        text_system
            .font_id(&font)
            .expect("embedded font resolves after the scan joins");

        // Fonts added after the join are applied immediately.
        text_system
            .add_fonts(vec![Cow::Borrowed(JETBRAINS_MONO_REGULAR)])
            .expect("add font after join");
        let names = text_system.all_font_names();
        assert!(
            names.iter().any(|name| name == "JetBrains Mono"),
            "{names:?}"
        );
        assert!(names.iter().any(|name| name == "Fira Sans"), "{names:?}");
    }
}
