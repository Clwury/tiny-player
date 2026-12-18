//! Development settings playback rows in their original display order.
use super::*;
use crate::settings::view::controls::{
    SUBTITLE_BACKGROUND_DESCRIPTION, SUBTITLE_BACKGROUND_LABEL, SUBTITLE_OUTLINE_DESCRIPTION,
    SUBTITLE_OUTLINE_LABEL, SUBTITLE_SCALE_DESCRIPTION, SUBTITLE_SCALE_LABEL,
    SUBTITLE_TEXT_COLOR_DESCRIPTION, SUBTITLE_TEXT_COLOR_LABEL, subtitle_background_selector,
    subtitle_outline_selector, subtitle_scale_selector, subtitle_text_color_selector,
};

impl PlaybackSettingsDialogState {
    pub(super) fn playback_items(&self, dialog: Entity<Self>, cx: &App) -> [SettingItem; 9] {
        use SettingsCategory::*;
        [
            SettingItem::new(
                Appearance,
                "主题",
                "颜色主题",
                "切换后立即应用，自动保存你的选择。",
                "color_theme appearance catppuccin latte frappe macchiato mocha",
                selector_row(
                    ("color-theme-dropdown", "颜色主题"),
                    self.dropdown.clone(),
                    ColorTheme::ALL.map(|selection| (selection.id(), selection.name(), selection)),
                    self.controller.view_model().color_theme,
                    {
                        let dialog = dialog.clone();
                        move |selection, cx| {
                            dialog.update(cx, |dialog, cx| dialog.select_color_theme(selection, cx))
                        }
                    },
                ),
            ),
            SettingItem::new(
                Playback,
                "首选语言",
                "音轨语言",
                "播放时优先选择此语言；Default 或无匹配时使用默认音轨。",
                "audio preferred language default 音频 语言",
                track_language_selector(
                    ("audio-language-dropdown", "音轨语言"),
                    self.dropdown.clone(),
                    self.controller.view_model().track_languages.audio,
                    {
                        let dialog = dialog.clone();
                        move |language, cx| {
                            dialog.update(cx, |dialog, cx| {
                                dialog.select_track_language(language, true, cx)
                            })
                        }
                    },
                ),
            ),
            SettingItem::new(
                Playback,
                "首选语言",
                "字幕语言",
                "播放时优先选择此语言；Default 或无匹配时使用默认字幕，可在详情页手动选择。",
                "subtitle preferred language default 字幕 语言",
                track_language_selector(
                    ("subtitle-language-dropdown", "字幕语言"),
                    self.dropdown.clone(),
                    self.controller.view_model().track_languages.subtitle,
                    {
                        let dialog = dialog.clone();
                        move |language, cx| {
                            dialog.update(cx, |dialog, cx| {
                                dialog.select_track_language(language, false, cx)
                            })
                        }
                    },
                ),
            ),
            SettingItem::new(
                Playback,
                "视频解码",
                "硬件解码",
                DEVELOPMENT_HARDWARE_DECODE_DESCRIPTION,
                "hardware_decode hwdec videotoolbox vulkan vaapi va-api 硬解 软解",
                hardware_decode_selector(
                    self.dropdown.clone(),
                    SettingsMode::Development,
                    self.controller.view_model().config.hardware_decode,
                    {
                        let dialog = dialog.clone();
                        move |mode, cx| {
                            dialog.update(cx, |dialog, cx| dialog.select_hardware_decode(mode, cx))
                        }
                    },
                ),
            ),
            SettingItem::new(
                Playback,
                "流畅度",
                "解码器追赶丢帧",
                "视频落后时跳过部分解码以追赶音频，可能降低画面连贯性。默认关闭。",
                "decoder_framedrop framedrop 解码 丢帧",
                toggle(
                    &dialog,
                    cx,
                    ToggleSetting::DecoderFramedrop,
                    "解码器追赶丢帧",
                    self.controller.view_model().config.decoder_framedrop,
                ),
            ),
            SettingItem::new(
                Playback,
                "字幕样式",
                SUBTITLE_SCALE_LABEL,
                SUBTITLE_SCALE_DESCRIPTION,
                "subtitle_scale subtitle size",
                subtitle_scale_selector(
                    self.dropdown.clone(),
                    self.controller.view_model().config.subtitle_scale,
                    {
                        let dialog = dialog.clone();
                        move |scale, cx| {
                            dialog.update(cx, |dialog, cx| {
                                dialog.dispatch(SettingsIntent::SubtitleScale(scale), cx)
                            })
                        }
                    },
                ),
            ),
            SettingItem::new(
                Playback,
                "字幕样式",
                SUBTITLE_TEXT_COLOR_LABEL,
                SUBTITLE_TEXT_COLOR_DESCRIPTION,
                "subtitle color text 字幕 颜色",
                subtitle_text_color_selector(
                    self.dropdown.clone(),
                    self.controller.view_model().subtitle_appearance.text_color,
                    {
                        let dialog = dialog.clone();
                        move |color, cx| {
                            dialog.update(cx, |dialog, cx| {
                                dialog.select_subtitle_text_color(color, cx)
                            })
                        }
                    },
                ),
            ),
            SettingItem::new(
                Playback,
                "字幕样式",
                SUBTITLE_OUTLINE_LABEL,
                SUBTITLE_OUTLINE_DESCRIPTION,
                "subtitle outline edge 字幕 描边",
                subtitle_outline_selector(
                    self.dropdown.clone(),
                    self.controller.view_model().subtitle_appearance.outline,
                    {
                        let dialog = dialog.clone();
                        move |outline, cx| {
                            dialog.update(cx, |dialog, cx| {
                                dialog.select_subtitle_outline(outline, cx)
                            })
                        }
                    },
                ),
            ),
            SettingItem::new(
                Playback,
                "字幕样式",
                SUBTITLE_BACKGROUND_LABEL,
                SUBTITLE_BACKGROUND_DESCRIPTION,
                "subtitle background box 字幕 背景",
                subtitle_background_selector(
                    self.dropdown.clone(),
                    self.controller.view_model().subtitle_appearance.background,
                    {
                        let dialog = dialog.clone();
                        move |background, cx| {
                            dialog.update(cx, |dialog, cx| {
                                dialog.select_subtitle_background(background, cx)
                            })
                        }
                    },
                ),
            ),
        ]
    }
}
