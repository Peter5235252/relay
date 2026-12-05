//! Relay's mark. A placeholder accent-colored rounded square; the real logo
//! replaces the body of [`mark`] and every call site follows.

use gpui_kit::component::Theme;
use gpui_kit::{Div, ParentElement as _, Pixels, Styled as _, div, px};

/// The brand mark at `size` pixels square, in the theme's primary color.
pub fn mark(theme: &Theme, size: Pixels) -> Div {
    let radius = (size * 0.28).max(px(4.));
    let inner = size * 0.42;
    div()
        .flex_none()
        .size(size)
        .rounded(radius)
        .bg(theme.primary)
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .size(inner)
                .rounded(inner * 0.3)
                .bg(theme.primary_foreground),
        )
}
