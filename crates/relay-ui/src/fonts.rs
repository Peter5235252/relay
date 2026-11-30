//! Bundled developer fonts embedded in the binary.

use std::borrow::Cow;

/// A font option exposed in settings.
#[derive(Debug, Clone, Copy)]
pub struct BundledFont {
    pub family: &'static str,
}

pub const UI_FONTS: &[BundledFont] = &[
    BundledFont {
        family: "Fira Sans",
    },
    BundledFont { family: "Inter" },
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

static FIRA_SANS_REGULAR: &[u8] = include_bytes!("../assets/fonts/FiraSans-Regular.ttf");
static JETBRAINS_MONO_REGULAR: &[u8] = include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf");
static SOURCE_CODE_PRO_REGULAR: &[u8] = include_bytes!("../assets/fonts/SourceCodePro-Regular.ttf");
static IBM_PLEX_MONO_REGULAR: &[u8] = include_bytes!("../assets/fonts/IBMPlexMono-Regular.ttf");

/// Register bundled fonts with the GPUI text system.
pub fn register(cx: &gpui_kit::App) {
    let fonts: Vec<Cow<'static, [u8]>> = vec![
        Cow::Borrowed(FIRA_SANS_REGULAR),
        Cow::Borrowed(JETBRAINS_MONO_REGULAR),
        Cow::Borrowed(SOURCE_CODE_PRO_REGULAR),
        Cow::Borrowed(IBM_PLEX_MONO_REGULAR),
    ];
    if let Err(err) = cx.text_system().add_fonts(fonts) {
        tracing::warn!(%err, "failed to register bundled fonts");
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
