//! Markdown presentation for chat: serif headings, tinted inline code chips,
//! and warm code blocks, installed once as the app-wide `TextView` default.
//!
//! gpui-component's per-view `TextViewStyle` cannot set a heading font, so
//! this builds the underlying `gpui-base` style and installs it through
//! `TextViewDefaults`, keeping the syntax highlighter the theme installed.

use gpui_kit::base::{TextViewDefaults, TextViewStyle};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{App, HighlightStyle, StyleRefinement, Styled as _, px, rems};

use crate::tokens::{self, RADIUS_MD, RADIUS_XS, SERIF_FAMILY};

/// Build Relay's markdown style from the active theme and palette.
fn style(cx: &App) -> TextViewStyle {
    let theme = cx.theme();
    let p = tokens::palette(cx);

    let mut code_block = StyleRefinement::default()
        .bg(p.surface)
        .border_color(p.border)
        .rounded(RADIUS_MD)
        // Room for the language label and copy button in the top corner.
        .pt(px(34.));
    code_block.corner_radii.top_left = Some(RADIUS_MD.into());
    code_block.corner_radii.top_right = Some(RADIUS_MD.into());
    code_block.corner_radii.bottom_left = Some(RADIUS_MD.into());
    code_block.corner_radii.bottom_right = Some(RADIUS_MD.into());

    let table = StyleRefinement {
        corner_radii: code_block.corner_radii.clone(),
        ..StyleRefinement::default()
    };

    let inline_code = StyleRefinement::default()
        .bg(if p.dark { p.sunken } else { p.accent_soft() })
        .text_color(p.text)
        .rounded(RADIUS_XS)
        .px(px(5.))
        .py(px(1.))
        .text_size((theme.mono_font_size - px(0.5)).max(px(11.)));

    TextViewStyle::default()
        .with_foreground(p.text)
        .with_muted_foreground(p.text_muted)
        .with_link(p.link())
        .with_selection(theme.selection)
        .with_code_background(p.surface)
        .with_border(p.border)
        .with_paragraph_gap(rems(0.8))
        .with_heading(|_| {
            StyleRefinement::default()
                .font_family(SERIF_FAMILY)
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        })
        .with_code_block(code_block)
        .with_table(table)
        .with_table_head(
            StyleRefinement::default()
                .bg(p.sunken)
                .text_color(p.text_muted),
        )
        .with_table_row_hover(theme.table_hover)
        .with_inline_code(HighlightStyle::default())
        .with_inline_code_style(inline_code)
        .with_blockquote_style(StyleRefinement::default().border_color(p.accent))
        .with_dark(p.dark)
}

/// Install Relay's markdown style as the app default. Call after every
/// `Theme::update`/`Theme::change`, which reinstall the stock style.
pub fn install(cx: &mut App) {
    // Fall back to the stock defaults (and their highlighter) for everything
    // this style does not set.
    let defaults = TextViewDefaults::global(cx).with_style(style(cx));
    defaults.install(cx);
}
