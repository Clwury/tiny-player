//! Server icon picker presentation. Shell callbacks own IO and overlay lifetime.
use crate::{
    server::{feature::IconPickerVm, icon::Icon},
    theme,
    ui::{editor::Editor, radius, scrollbar::Scrollbar, server_icon::icon_preview},
};
use gpui::{
    App, Context, Corners, Entity, FocusHandle, InteractiveElement, IntoElement, ParentElement,
    Pixels, StatefulInteractiveElement, Styled, UniformListScrollHandle, Window, div,
    prelude::FluentBuilder, px, uniform_list,
};
use std::rc::Rc;
use uuid::Uuid;

pub(crate) enum IconPickerIntent {
    Close,
    Refresh,
    Reset,
    Select(usize),
}
pub(crate) type IconPickerListener = Rc<dyn Fn(IconPickerIntent, &mut Window, &mut App)>;

pub(crate) struct IconPickerProps<'a> {
    pub(crate) session: Uuid,
    pub(crate) focus: FocusHandle,
    pub(crate) scroll: UniformListScrollHandle,
    pub(crate) search: Entity<Editor>,
    pub(crate) source: Entity<Editor>,
    pub(crate) corners: Corners<Pixels>,
    pub(crate) view: IconPickerVm<'a>,
}

/// Read at virtual-list delivery after the caller validates the picker identity.
pub(crate) struct IconPickerSelection {
    pub(crate) selected_url: Option<String>,
    pub(crate) pending_url: Option<String>,
}

pub(crate) fn icon_picker<T: 'static>(
    props: IconPickerProps<'_>,
    on_intent: IconPickerListener,
    read_selection: impl Fn(&T) -> Option<IconPickerSelection> + 'static,
    window: &Window,
    cx: &Context<T>,
) -> gpui::AnyElement {
    let vm = props.view;
    let theme = theme::get(cx);
    let width = (window.viewport_size().width - px(48.0)).min(px(760.0));
    let columns = ((f32::from(width) - 56.0) / 96.0).floor().max(1.0) as usize;
    let cell_width = (f32::from(width) - 56.0) / columns as f32;
    let catalog = vm.icons.clone();
    let on_select = on_intent.clone();
    let scroll = props.scroll.0.borrow().base_handle.clone();
    let query = vm.query;
    let matching_icons = vm.matching_icons.clone();
    let match_count = matching_icons.len();

    let grid = uniform_list(
        "server-icon-grid",
        match_count.div_ceil(columns),
        cx.processor(move |owner, rows: std::ops::Range<usize>, _, cx| {
            let Some(selection) = read_selection(owner) else {
                return Vec::new();
            };
            rows.map(|row| {
                div().flex().h(px(96.0)).children(
                    (row * columns..((row + 1) * columns).min(matching_icons.len())).map(
                        |position| {
                            icon_choice(
                                props.session,
                                &catalog,
                                matching_icons[position],
                                cell_width,
                                &selection,
                                on_select.clone(),
                                cx,
                            )
                        },
                    ),
                )
            })
            .collect()
        }),
    )
    .size_full()
    .track_scroll(&props.scroll);
    let on_refresh = on_intent.clone();
    let on_reset = on_intent.clone();
    let on_close: super::DialogDismiss = Rc::new(move |window, cx| {
        on_intent(IconPickerIntent::Close, window, cx);
    });
    let header = super::dialog_header(
        "选择图标",
        "close-server-icon-picker",
        "关闭图标选择器",
        on_close.clone(),
        cx,
    );
    let panel = div()
        .id("server-icon-picker")
        .debug_selector(|| "server-icon-picker".into())
        .flex()
        .flex_col()
        .w(width)
        .h_full()
        .max_h(px(600.0))
        .p_5()
        .gap_3()
        .rounded(radius::SURFACE)
        .border_1()
        .border_color(theme.input_border)
        .bg(theme.dialog_background)
        .shadow_lg()
        .child(header)
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_none()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(crate::i18n::tr("图标库链接", cx)),
                )
                .child(
                    div()
                        .id("server-icon-source")
                        .debug_selector(|| "server-icon-source".into())
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .child(props.source),
                )
                .child(
                    super::form::dialog_button("refresh-icon-catalog", "刷新", false, false, cx)
                        .debug_selector(|| "refresh-icon-catalog".into())
                        .flex_none()
                        .on_click(move |_, window, cx| {
                            on_refresh(IconPickerIntent::Refresh, window, cx)
                        }),
                )
                .child(
                    super::form::dialog_button("reset-icon-catalog", "恢复默认", false, false, cx)
                        .debug_selector(|| "reset-icon-catalog".into())
                        .flex_none()
                        .on_click(move |_, window, cx| {
                            on_reset(IconPickerIntent::Reset, window, cx)
                        }),
                ),
        )
        .child(
            div()
                .id("server-icon-search")
                .debug_selector(|| "server-icon-search".into())
                .flex()
                .flex_none()
                .child(props.search.clone()),
        )
        .when(!vm.icons.is_empty(), |this| {
            this.child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(crate::i18n::tr(
                        if query.is_empty() {
                            format!("共 {match_count} 个图标")
                        } else {
                            format!("找到 {match_count} 个图标")
                        },
                        cx,
                    )),
            )
        })
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .when(match_count > 0, |this| {
                    this.child(grid).child(Scrollbar::vertical(&scroll))
                })
                .when(match_count == 0, |this| {
                    let (id, message, color) = if vm.loading {
                        (
                            "server-icon-loading",
                            "正在加载图标库…",
                            theme.muted_foreground,
                        )
                    } else if let Some(error) = vm.error.filter(|_| vm.icons.is_empty()) {
                        ("server-icon-source-error", error, theme.error)
                    } else {
                        (
                            "server-icon-search-empty",
                            "没有找到匹配的图标",
                            theme.muted_foreground,
                        )
                    };
                    this.child(
                        div()
                            .id(id)
                            .debug_selector(move || id.into())
                            .flex()
                            .size_full()
                            .items_center()
                            .justify_center()
                            .text_sm()
                            .text_color(color)
                            .child(crate::i18n::tr(message.to_owned(), cx)),
                    )
                }),
        )
        .when(vm.pending_url.is_some(), |this| {
            this.child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(crate::i18n::tr("正在应用图标…", cx)),
            )
        })
        .when_some(
            vm.error.filter(|_| !vm.icons.is_empty()).map(str::to_owned),
            |this, error| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(theme.error)
                        .child(crate::i18n::tr(error, cx)),
                )
            },
        );

    super::dialog_overlay(
        "server-icon-overlay",
        props.corners,
        &props.focus,
        on_close,
        cx,
    )
    .py(px(24.0))
    .child(panel)
    .into_any_element()
}

fn icon_choice(
    session: Uuid,
    catalog: &[Icon],
    index: usize,
    width: f32,
    selection: &IconPickerSelection,
    on_intent: IconPickerListener,
    cx: &App,
) -> impl IntoElement {
    let theme = theme::get(cx);
    let icon = &catalog[index];
    let selected = selection.selected_url.as_deref() == Some(icon.url.as_str());
    let pending = selection.pending_url.as_deref() == Some(icon.url.as_str());
    let choice = div()
        .id(("server-icon-choice", index))
        .debug_selector(move || format!("server-icon-choice-{index}"))
        .aria_label(icon.name.clone())
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .size_full()
        .gap_1()
        .px_1()
        .rounded(radius::CONTROL)
        .when(selected, |this| this.bg(theme.element_selected))
        .when(pending, |this| this.opacity(0.5))
        .cursor_default()
        .when(selection.pending_url.is_none(), |this| {
            this.cursor_pointer()
                .hover(move |style| {
                    style.bg(if selected {
                        theme.element_selected_hover
                    } else {
                        theme.secondary_hover
                    })
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_intent(IconPickerIntent::Select(index), window, cx);
                })
        })
        .child(icon_preview(session, &icon.url, 48.0))
        .child(
            div()
                .w_full()
                .text_xs()
                .text_center()
                .text_ellipsis()
                .text_color(theme.foreground)
                .child(icon.name.clone()),
        );
    div().w(px(width)).h_full().p_1().child(choice)
}
