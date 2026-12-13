use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement,
    Styled, StyledImage, Window, div, img, px, svg,
};
use uuid::Uuid;

use crate::images::server_icon_assets::{IconPreviewAsset, ServerIconAsset};

pub(crate) fn auto_start_badge(cx: &App) -> gpui::Stateful<gpui::Div> {
    div()
        .id("server-auto-start")
        .aria_label(crate::i18n::tr("自动启动", cx))
        .flex()
        .flex_none()
        .size(px(16.0))
        .child(
            svg()
                .path("icons/zap.svg")
                .size_full()
                .text_color(crate::theme::get(cx).accent),
        )
}

pub(crate) fn server_icon(url: Option<&str>, size: f32) -> AnyElement {
    let Some(url) = url else {
        return default_icon(size);
    };
    let url = url.to_owned();
    img(move |window: &mut Window, cx: &mut App| window.use_asset::<ServerIconAsset>(&url, cx))
        .size(px(size))
        .flex_none()
        .with_loading(move || default_icon(size))
        .with_fallback(move || default_icon(size))
        .into_any_element()
}

pub(crate) fn icon_preview(session: Uuid, url: &str, size: f32) -> AnyElement {
    let source = (session, url.to_owned());
    img(move |window: &mut Window, cx: &mut App| window.use_asset::<IconPreviewAsset>(&source, cx))
        .size(px(size))
        .flex_none()
        .with_loading(move || default_icon(size))
        .with_fallback(move || default_icon(size))
        .into_any_element()
}

fn default_icon(size: f32) -> AnyElement {
    div()
        .debug_selector(|| "server-icon-default".into())
        .size(px(size))
        .flex_none()
        .child(img("icons/emby.png").size_full())
        .into_any_element()
}

#[cfg(test)]
pub(crate) mod tests;
