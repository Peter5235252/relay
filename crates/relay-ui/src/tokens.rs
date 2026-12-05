//! Relay's design tokens: the warm editorial palette for light and dark, the
//! swappable accent, and the radius, spacing, and type scales.
//!
//! Everything visual flows from here. [`apply_palette`] pushes the palette
//! into the gpui-component `Theme` so stock components pick it up, and
//! [`palette`] hands Relay's own views the few roles the stock theme has no
//! name for (card surface, status colors, mode colors).

use gpui_kit::component::{ActiveTheme as _, Colorize as _, Theme};
use gpui_kit::{App, Hsla, Pixels, px};

// ---------------------------------------------------------------------------
// Scales
// ---------------------------------------------------------------------------

/// Corner radii: chips and code spans, controls, cards, large containers.
pub const RADIUS_XS: Pixels = px(4.);
pub const RADIUS_SM: Pixels = px(6.);
pub const RADIUS_MD: Pixels = px(10.);
pub const RADIUS_LG: Pixels = px(14.);

/// Spacing steps in pixels (4-pt grid). Adopted gradually; Tailwind-style
/// helpers in views already land on the same grid.
#[allow(dead_code)]
pub const SPACE_1: Pixels = px(4.);
#[allow(dead_code)]
pub const SPACE_2: Pixels = px(8.);
#[allow(dead_code)]
pub const SPACE_3: Pixels = px(12.);
#[allow(dead_code)]
pub const SPACE_4: Pixels = px(16.);
#[allow(dead_code)]
pub const SPACE_6: Pixels = px(24.);
#[allow(dead_code)]
pub const SPACE_8: Pixels = px(32.);

/// Type scale sizes. Body text follows the user's font size setting; these
/// are for display text and small print.
#[allow(dead_code)]
pub const TEXT_CAPTION: Pixels = px(12.);
pub const TEXT_TITLE: Pixels = px(18.);
pub const TEXT_DISPLAY: Pixels = px(28.);

/// Family for headings and display text (Source Serif 4, bundled).
pub const SERIF_FAMILY: &str = "Source Serif 4";
/// Family for UI and body text (Inter, bundled).
#[allow(dead_code)]
pub const SANS_FAMILY: &str = "Inter";
/// Family for code (JetBrains Mono, bundled).
#[allow(dead_code)]
pub const MONO_FAMILY: &str = "JetBrains Mono";

// ---------------------------------------------------------------------------
// Colors
// ---------------------------------------------------------------------------

fn hex(value: u32) -> Hsla {
    gpui_kit::rgb(value).into()
}

fn with_alpha(mut color: Hsla, alpha: f32) -> Hsla {
    color.a = alpha;
    color
}

/// Relay's signature accent. The single swappable brand token: change
/// [`Accent::DEFAULT`] (or wire a picker to the other presets) and the whole
/// app follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accent {
    /// Warm ink on paper, warm off-white on charcoal: no signature color.
    Neutral,
    Teal,
    Indigo,
    Moss,
    Saffron,
}

impl Accent {
    /// The accent Relay ships with.
    pub const DEFAULT: Self = Self::Neutral;

    /// The accent color for a mode, tuned for contrast on that mode's paper.
    pub fn color(self, dark: bool) -> Hsla {
        let (light, night) = match self {
            Self::Neutral => (0x2B2824, 0xE6E1D8),
            Self::Teal => (0x1F6F6B, 0x52B5AE),
            Self::Indigo => (0x3D4BA0, 0xA3AEF2),
            Self::Moss => (0x5B7A3A, 0xA2C877),
            Self::Saffron => (0xC08A1E, 0xE6B650),
        };
        hex(if dark { night } else { light })
    }

    /// Text on a solid accent fill. Saffron and the dark accents are light
    /// enough to need dark text.
    pub fn on_color(self, dark: bool) -> Hsla {
        if self == Self::Neutral {
            hex(if dark { 0x1A1917 } else { 0xFFFEFC })
        } else if dark || self == Self::Saffron {
            hex(0x14201F)
        } else {
            hex(0xFFFFFF)
        }
    }
}

/// Relay's color roles for one mode.
#[derive(Debug, Clone, Copy)]
pub struct RelayPalette {
    pub dark: bool,
    /// Page background (warm paper / charcoal).
    pub background: Hsla,
    /// Cards, popovers, tool results, composer.
    pub surface: Hsla,
    /// Inset fills: user bubbles, chips, code chips, hover.
    pub sunken: Hsla,
    pub sidebar: Hsla,
    /// Subtle card and divider border.
    pub border: Hsla,
    /// Input and emphasized borders.
    pub border_strong: Hsla,
    pub text: Hsla,
    pub text_muted: Hsla,
    pub accent: Hsla,
    pub on_accent: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    pub danger: Hsla,
    pub info: Hsla,
}

impl RelayPalette {
    pub fn new(dark: bool, accent: Accent) -> Self {
        if dark {
            Self {
                dark,
                background: hex(0x1A1917),
                surface: hex(0x222120),
                sunken: hex(0x2A2826),
                sidebar: hex(0x161514),
                border: hex(0x2E2C29),
                border_strong: hex(0x403D38),
                text: hex(0xECE8E1),
                text_muted: hex(0x9A948A),
                accent: accent.color(true),
                on_accent: accent.on_color(true),
                success: hex(0x8DB297),
                warning: hex(0xCBAA6E),
                danger: hex(0xCF8A7C),
                info: hex(0x92A9C4),
            }
        } else {
            Self {
                dark,
                background: hex(0xFAF8F4),
                surface: hex(0xFFFEFC),
                sunken: hex(0xF1EEE7),
                sidebar: hex(0xF3F0EA),
                border: hex(0xE8E3DA),
                border_strong: hex(0xD6D0C4),
                text: hex(0x1F1D1A),
                text_muted: hex(0x6B665E),
                accent: accent.color(false),
                on_accent: accent.on_color(false),
                success: hex(0x4A7054),
                warning: hex(0x94662A),
                danger: hex(0xA24A3C),
                info: hex(0x3F6285),
            }
        }
    }

    /// Whether the accent is (nearly) colorless, as the default ink/off-white.
    pub fn accent_is_neutral(&self) -> bool {
        // HSL chroma: saturation scaled by how far lightness is from the ends.
        self.accent.s * (1.0 - (2.0 * self.accent.l - 1.0).abs()) < 0.1
    }

    /// Soft accent wash for selected rows and highlights. A neutral accent
    /// gets a gentler warm-gray wash so selections do not turn heavy.
    pub fn accent_soft(&self) -> Hsla {
        let alpha = match (self.accent_is_neutral(), self.dark) {
            (true, true) => 0.10,
            (true, false) => 0.07,
            (false, true) => 0.20,
            (false, false) => 0.12,
        };
        with_alpha(self.accent, alpha)
    }

    /// Link color: the accent, or info blue when the accent is neutral (ink
    /// links would be indistinguishable from body text).
    pub fn link(&self) -> Hsla {
        if self.accent_is_neutral() {
            self.info
        } else {
            self.accent
        }
    }

    /// Faint success wash: added diff lines, finished steps.
    pub fn success_soft(&self) -> Hsla {
        with_alpha(self.success, if self.dark { 0.06 } else { 0.05 })
    }

    /// Faint danger wash: removed diff lines, failed output.
    pub fn danger_soft(&self) -> Hsla {
        with_alpha(self.danger, if self.dark { 0.07 } else { 0.05 })
    }

    /// Hover fill for rows and ghost buttons.
    pub fn hover(&self) -> Hsla {
        self.sunken
    }
}

/// Relay's palette for the active mode. The accent follows the theme's
/// primary color, so a curated color preset recolors Relay's own views too.
pub fn palette(cx: &App) -> RelayPalette {
    let theme = cx.theme();
    let mut palette = RelayPalette::new(theme.is_dark(), Accent::DEFAULT);
    palette.accent = theme.primary;
    palette.on_accent = theme.primary_foreground;
    palette
}

/// Push the palette into the gpui-component theme so every stock component
/// (buttons, inputs, lists, popovers, scrollbars) renders in Relay's colors.
pub fn apply_palette(theme: &mut Theme) {
    let p = RelayPalette::new(theme.mode.is_dark(), Accent::DEFAULT);
    let dark = p.dark;
    // `mix_oklab`'s factor weights the receiver, so the base color gets 1 - t.
    let toward_text = |c: Hsla, t: f32| c.mix_oklab(p.text, 1.0 - t);
    // Hover and active shades of the accent: toward the text color, except a
    // neutral accent already is the text color, so it moves toward the paper.
    let accent_shade = |t: f32| {
        if p.accent_is_neutral() {
            p.accent.mix_oklab(p.background, 1.0 - t)
        } else {
            toward_text(p.accent, t)
        }
    };
    let c = &mut theme.colors;

    c.background = p.background;
    c.foreground = p.text;
    c.muted = p.sunken;
    c.muted_foreground = p.text_muted;
    c.border = p.border;
    c.input = p.border_strong;
    c.caret = p.accent;
    c.ring = p.accent;
    c.selection = with_alpha(p.accent, if dark { 0.35 } else { 0.22 });

    c.popover = p.surface;
    c.popover_foreground = p.text;
    c.accent = p.hover();
    c.accent_foreground = p.text;
    c.secondary = p.sunken;
    c.secondary_hover = toward_text(p.sunken, 0.05);
    c.secondary_active = toward_text(p.sunken, 0.10);
    c.secondary_foreground = p.text;
    c.group_box = p.sunken;
    c.group_box_foreground = p.text;

    c.primary = p.accent;
    c.primary_hover = accent_shade(0.14);
    c.primary_active = accent_shade(0.26);
    c.primary_foreground = p.on_accent;
    c.button_primary = p.accent;
    c.button_primary_hover = c.primary_hover;
    c.button_primary_active = c.primary_active;
    c.button_primary_foreground = p.on_accent;
    c.link = p.link();
    c.link_hover = toward_text(p.link(), 0.15);
    c.link_active = toward_text(p.link(), 0.25);
    c.progress_bar = p.accent;
    c.slider_bar = p.accent;
    c.slider_thumb = p.accent;
    c.switch = p.border_strong;
    c.switch_thumb = hex(0xFFFFFF);

    for (fill, hover, active, solid) in [
        (
            &mut c.danger,
            &mut c.danger_hover,
            &mut c.danger_active,
            p.danger,
        ),
        (
            &mut c.success,
            &mut c.success_hover,
            &mut c.success_active,
            p.success,
        ),
        (
            &mut c.warning,
            &mut c.warning_hover,
            &mut c.warning_active,
            p.warning,
        ),
        (&mut c.info, &mut c.info_hover, &mut c.info_active, p.info),
    ] {
        *fill = solid;
        *hover = toward_text(solid, 0.12);
        *active = toward_text(solid, 0.22);
    }
    let on_status = if dark { hex(0x1A1917) } else { hex(0xFFFFFF) };
    c.danger_foreground = on_status;
    c.success_foreground = on_status;
    c.warning_foreground = on_status;
    c.info_foreground = on_status;
    c.button_danger = c.danger;
    c.button_danger_hover = c.danger_hover;
    c.button_danger_active = c.danger_active;
    c.button_danger_foreground = on_status;

    c.sidebar = p.sidebar;
    c.sidebar_foreground = p.text;
    c.sidebar_border = p.border;
    c.sidebar_primary = p.accent;
    c.sidebar_primary_foreground = p.on_accent;
    c.sidebar_accent = p.accent_soft();
    c.sidebar_accent_foreground = p.text;
    c.title_bar = p.background;
    c.title_bar_border = p.border;
    c.status_bar = p.background;
    c.status_bar_border = p.border;

    c.list = hex_alpha_transparent();
    c.list_even = hex_alpha_transparent();
    c.list_head = p.sunken;
    c.list_hover = p.hover();
    c.list_active = p.accent_soft();
    c.list_active_border = p.accent;
    c.table = hex_alpha_transparent();
    c.table_even = hex_alpha_transparent();
    c.table_head = p.sunken;
    c.table_head_foreground = p.text_muted;
    c.table_foot = p.sunken;
    c.table_foot_foreground = p.text_muted;
    c.table_hover = p.hover();
    c.table_active = p.accent_soft();
    c.table_active_border = p.accent;
    c.table_row_border = p.border;
    c.tab = hex_alpha_transparent();
    c.tab_foreground = p.text_muted;
    c.tab_active = p.surface;
    c.tab_active_foreground = p.text;
    c.tab_bar = p.sunken;
    c.tab_bar_segmented = p.sunken;
    c.skeleton = p.sunken;
    c.scrollbar = hex_alpha_transparent();
    c.scrollbar_thumb = with_alpha(p.text_muted, 0.35);
    c.scrollbar_thumb_hover = with_alpha(p.text_muted, 0.55);
    c.drag_border = p.accent;
    c.drop_target = p.accent_soft();
    c.window_border = p.border;
    c.description_list_label = p.sunken;
    c.description_list_label_foreground = p.text_muted;

    theme.radius = RADIUS_SM;
    theme.radius_lg = RADIUS_MD;
    theme.highlight_theme = std::sync::Arc::new(highlight_theme(&p));
}

fn hex_alpha_transparent() -> Hsla {
    with_alpha(hex(0x000000), 0.0)
}

/// Syntax colors for fenced code, tuned to the warm palettes. Built from
/// JSON so it goes through the same deserializer as shipped theme files.
fn highlight_theme(p: &RelayPalette) -> gpui_kit::component::highlighter::HighlightTheme {
    let (keyword, string, function, number, comment, type_, property, tag, punct) = if p.dark {
        (
            "#B59DBE", "#A3B98B", "#8DB5AE", "#CCA173", "#8A8478", "#CDB382", "#93A9C7", "#CD8F82",
            "#A9A398",
        )
    } else {
        (
            "#7D4F75", "#52703F", "#2F6A66", "#9A6024", "#7E766A", "#83602A", "#465F85", "#93473A",
            "#6B665E",
        )
    };
    let fg = |color: &str| serde_json::json!({ "color": color });
    let value = serde_json::json!({
        "name": if p.dark { "Relay Warm Dark" } else { "Relay Warm Light" },
        "appearance": if p.dark { "dark" } else { "light" },
        "style": {
            "syntax": {
                "attribute": fg(property),
                "boolean": fg(number),
                "comment": { "color": comment, "font_style": "italic" },
                "comment.doc": { "color": comment, "font_style": "italic" },
                "constant": fg(number),
                "constructor": fg(type_),
                "embedded": fg(punct),
                "emphasis": { "font_style": "italic" },
                "emphasis.strong": { "font_weight": 700 },
                "enum": fg(type_),
                "function": fg(function),
                "keyword": fg(keyword),
                "label": fg(property),
                "link_text": fg(function),
                "link_uri": fg(function),
                "number": fg(number),
                "operator": fg(punct),
                "property": fg(property),
                "punctuation": fg(punct),
                "punctuation.bracket": fg(punct),
                "punctuation.delimiter": fg(punct),
                "punctuation.list_marker": fg(keyword),
                "punctuation.special": fg(keyword),
                "string": fg(string),
                "string.escape": fg(number),
                "string.regex": fg(tag),
                "string.special": fg(string),
                "string.special.symbol": fg(string),
                "tag": fg(tag),
                "title": { "color": function, "font_weight": 600 },
                "type": fg(type_),
                "variable": fg(if p.dark { "#ECE8E1" } else { "#1F1D1A" }),
                "variable.special": fg(tag),
                "variant": fg(type_),
            }
        }
    });
    serde_json::from_value(value).unwrap_or_else(|error| {
        tracing::warn!(%error, "invalid Relay highlight theme; using the default");
        (*gpui_kit::component::highlighter::HighlightTheme::default_light()).clone()
    })
}

/// The fill every card uses (tool results, welcome cards, the composer,
/// approval cards). One token keeps cards consistent in both modes.
pub fn surface(theme: &Theme) -> Hsla {
    theme.popover
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlight_theme_parses_in_both_modes() {
        for dark in [false, true] {
            let p = RelayPalette::new(dark, Accent::DEFAULT);
            let theme = highlight_theme(&p);
            assert!(theme.name.starts_with("Relay Warm"));
            assert!(theme.keyword.is_some());
        }
    }

    #[test]
    fn default_accent_is_neutral_ink_and_off_white() {
        assert_eq!(Accent::DEFAULT, Accent::Neutral);
        assert_eq!(Accent::DEFAULT.color(false), hex(0x2B2824));
        assert_eq!(Accent::DEFAULT.color(true), hex(0xE6E1D8));
        assert!(RelayPalette::new(false, Accent::DEFAULT).accent_is_neutral());
        assert!(RelayPalette::new(true, Accent::DEFAULT).accent_is_neutral());
        assert!(!RelayPalette::new(false, Accent::Teal).accent_is_neutral());
    }

    #[test]
    fn neutral_accent_text_contrasts_and_links_stay_blue() {
        for dark in [false, true] {
            let p = RelayPalette::new(dark, Accent::DEFAULT);
            assert!((p.accent.l - p.on_accent.l).abs() > 0.6);
            assert_eq!(p.link(), p.info);
        }
        let teal = RelayPalette::new(false, Accent::Teal);
        assert_eq!(teal.link(), teal.accent);
    }

    #[test]
    fn status_colors_differ_between_modes() {
        let light = RelayPalette::new(false, Accent::DEFAULT);
        let dark = RelayPalette::new(true, Accent::DEFAULT);
        assert_ne!(light.danger, dark.danger);
        assert_ne!(light.background, dark.background);
    }
}
