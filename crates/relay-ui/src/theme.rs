//! Theme setup shared by every Relay window.

use gpui_kit::component::{Colorize as _, Theme, ThemeMode};
use gpui_kit::{App, Hsla, Rgba, Window, px};
use relay_core::{AppSettings, Appearance, ColorPreset};

/// Apply the user's appearance preference, following the desktop for
/// [`Appearance::System`].
pub fn apply_appearance(appearance: Appearance, window: &mut Window, cx: &mut App) {
    let mode = match appearance {
        Appearance::System => ThemeMode::from(window.appearance()),
        Appearance::Light => ThemeMode::Light,
        Appearance::Dark => ThemeMode::Dark,
    };
    Theme::change(mode, Some(window), cx);
}

fn hex(h: &str) -> Option<Hsla> {
    Rgba::try_from(h).ok().map(Into::into)
}

fn with_alpha(mut color: Hsla, a: f32) -> Hsla {
    color.a = a;
    color
}

/// Apply the selected curated color preset. Presets only adjust accent/brand
/// colors so surfaces and text contrast remain correct in both light and dark
/// modes.
pub fn apply_colors(settings: &AppSettings, cx: &mut App) {
    // Relay's warm palette first: every mode gets it, and a curated preset
    // below only recolors the accent on top.
    Theme::update(cx, crate::tokens::apply_palette);
    apply_preset(settings.color_preset, cx);
    // Last, because every `Theme::update` reinstalls the stock markdown style.
    crate::markdown::install(cx);
}

fn apply_preset(preset: ColorPreset, cx: &mut App) {
    if preset == ColorPreset::Default {
        return;
    }
    Theme::update(cx, |theme| {
        let is_dark = theme.mode.is_dark();
        let named = |accent: crate::tokens::Accent| {
            (
                accent.color(is_dark),
                accent.color(is_dark),
                Some(accent.on_color(is_dark)),
            )
        };
        let hexes = |primary: &str, accent: &str| {
            let primary = hex(primary)?;
            Some((primary, hex(accent).unwrap_or(primary), None))
        };
        let picked = match (preset, is_dark) {
            (ColorPreset::Default, _) => None,
            (ColorPreset::Ocean, false) => hexes("#2563EB", "#0284C7"),
            (ColorPreset::Ocean, true) => hexes("#3B82F6", "#38BDF8"),
            (ColorPreset::Forest, false) => hexes("#059669", "#0D9488"),
            (ColorPreset::Forest, true) => hexes("#34D399", "#2DD4BF"),
            (ColorPreset::Rose, false) => hexes("#E11D48", "#DB2777"),
            (ColorPreset::Rose, true) => hexes("#FB7185", "#F472B6"),
            (ColorPreset::Amber, false) => hexes("#D97706", "#EA580C"),
            (ColorPreset::Amber, true) => hexes("#FBBF24", "#FB923C"),
            (ColorPreset::Violet, false) => hexes("#7C3AED", "#9333EA"),
            (ColorPreset::Violet, true) => hexes("#A78BFA", "#C084FC"),
            (ColorPreset::Graphite, false) => hexes("#475569", "#334155"),
            (ColorPreset::Graphite, true) => hexes("#94A3B8", "#CBD5E1"),
            (ColorPreset::RelayTeal, _) => Some(named(crate::tokens::Accent::Teal)),
            (ColorPreset::Indigo, _) => Some(named(crate::tokens::Accent::Indigo)),
            (ColorPreset::Moss, _) => Some(named(crate::tokens::Accent::Moss)),
            (ColorPreset::Saffron, _) => Some(named(crate::tokens::Accent::Saffron)),
        };
        let Some((primary, accent, on_primary)) = picked else {
            return;
        };
        let colors = &mut theme.colors;
        colors.primary = primary;
        colors.primary_hover = primary.mix_oklab(colors.foreground, 0.88);
        colors.primary_active = primary.mix_oklab(colors.foreground, 0.78);
        colors.button_primary_hover = colors.primary_hover;
        colors.button_primary_active = colors.primary_active;
        if let Some(on) = on_primary {
            colors.primary_foreground = on;
            colors.button_primary_foreground = on;
            colors.sidebar_primary_foreground = on;
        }
        colors.button_primary = primary;
        colors.sidebar_primary = primary;
        colors.ring = accent;
        colors.link = accent;
        colors.link_hover = primary;
        let soft_a = if is_dark { 0.22 } else { 0.14 };
        let active_a = if is_dark { 0.30 } else { 0.20 };
        let soft = with_alpha(accent, soft_a);
        let active = with_alpha(accent, active_a);
        colors.sidebar_accent = active;
        colors.list_hover = soft;
        colors.list_active = active;
        colors.tab_active = active;
        colors.table_hover = soft;
        colors.table_active = active;
        colors.selection = with_alpha(accent, if is_dark { 0.35 } else { 0.25 });
    });
}

/// Install Relay's typography once, after the kit theme exists.
pub fn install_typography(cx: &mut App, settings: &relay_core::AppSettings) {
    Theme::update(cx, |theme| {
        theme.font_family = settings.font_family.clone().into();
        theme.font_size = px(settings.font_size);
        theme.mono_font_family = settings.mono_font_family.clone().into();
        theme.mono_font_size = px((settings.font_size - 2.0).max(10.0));
        theme.radius = crate::tokens::RADIUS_SM;
        theme.radius_lg = crate::tokens::RADIUS_MD;
        theme.cursor_blink = caret_blink();
    });
}

/// How long a focused caret keeps blinking after the last keystroke or click.
const CARET_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The caret blinks while the user is active, then stays solid. A caret that
/// blinks forever repaints the window twice a second and wakes the CPU for as
/// long as an input keeps focus (the composer is focused by default).
pub fn caret_blink() -> gpui_kit::component::input::CursorBlink {
    gpui_kit::component::input::CursorBlink::default().with_idle_timeout(CARET_IDLE_TIMEOUT)
}

/// Apply appearance mode then reapply all user customizations.
pub fn apply_theme(settings: &AppSettings, window: &mut Window, cx: &mut App) {
    apply_appearance(settings.appearance, window, cx);
    // A newly chosen embedded font is registered here, so it applies live.
    crate::fonts::register_for(cx, settings);
    install_typography(cx, settings);
    apply_colors(settings, cx);
}
