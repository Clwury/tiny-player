use super::*;
use crate::{
    player::{HardwareDecodeMode, TrackLanguage},
    settings::{SettingsPersistenceAdapter, memory_budget::MemoryBudget},
};

fn controller(mode: SettingsMode) -> SettingsController {
    SettingsController::from_snapshot(
        SettingsSnapshot {
            playback: PlaybackCacheConfig {
                cache_secs: 12.345678901,
                http_cache_max_bytes: 33 * BYTES_PER_MIB + 123,
                disk_cache_max_bytes: 3 * 1024 * BYTES_PER_MIB + 123,
                cache_dir: Some("custom-cache".into()),
                ..Default::default()
            },
            color_theme: ColorTheme::ALL[0],
            app_language: AppLanguage::default(),
            track_languages: PlaybackLanguagePreferences::default(),
            playback_debug_log: false,
            subtitle_appearance: Default::default(),
        },
        mode,
    )
}

fn edit(controller: &mut SettingsController, field: NumericSetting, input: &str) -> SettingsChange {
    controller.dispatch(SettingsIntent::EditNumber {
        field,
        input: input.into(),
    })
}

#[test]
fn playback_debug_logging_persists_in_both_modes_without_changing_other_preferences() {
    for mode in [SettingsMode::Development, SettingsMode::User] {
        let mut controller = controller(mode);
        let original = controller.snapshot();
        assert!(!original.playback_debug_log);
        let change = controller.dispatch(SettingsIntent::PlaybackDebugLog(true));
        assert!(change.persist && change.view_changed);
        assert!(controller.view_model().playback_debug_log);
        assert_eq!(
            controller.snapshot(),
            SettingsSnapshot {
                playback_debug_log: true,
                ..original.clone()
            }
        );
        assert!(
            !controller
                .dispatch(SettingsIntent::PlaybackDebugLog(true))
                .persist
        );
        let mut config = crate::config::GlobalConfig::split(crate::storage::ServerCache::empty()).0;
        SettingsPersistenceAdapter::apply(controller.snapshot(), &mut config);
        assert!(config.playback_debug_log);
        let reopened = SettingsController::from_snapshot(controller.snapshot(), mode);
        assert!(reopened.view_model().playback_debug_log);
        assert!(
            controller
                .dispatch(SettingsIntent::PlaybackDebugLog(false))
                .persist
        );
        assert_eq!(controller.snapshot(), original);
        controller.dispatch(SettingsIntent::Close);
        assert!(
            !controller
                .dispatch(SettingsIntent::PlaybackDebugLog(true))
                .persist
        );
        assert!(!controller.view_model().playback_debug_log);
    }
}

#[test]
fn interface_language_changes_save_once_and_preserve_playback_and_track_preferences() {
    for mode in [SettingsMode::Development, SettingsMode::User] {
        let mut controller = controller(mode);
        assert_eq!(controller.view_model().category, SettingsCategory::General);
        let original = controller.snapshot();
        for language in [
            AppLanguage::ChineseTraditional,
            AppLanguage::English,
            AppLanguage::ChineseSimplified,
        ] {
            let change = controller.dispatch(SettingsIntent::AppLanguage(language));
            assert!(change.persist && change.view_changed);
            assert_eq!(change.app_language, Some(language));
            assert_eq!(
                controller.snapshot(),
                SettingsSnapshot {
                    app_language: language,
                    ..original.clone()
                }
            );
            let repeated = controller.dispatch(SettingsIntent::AppLanguage(language));
            assert!(!repeated.persist && !repeated.view_changed);
        }
        controller.dispatch(SettingsIntent::Close);
        assert!(
            !controller
                .dispatch(SettingsIntent::AppLanguage(AppLanguage::English))
                .persist
        );
        assert_eq!(controller.snapshot(), original);
    }
}

#[test]
fn subtitle_style_changes_persist_apply_and_preserve_other_preferences() {
    use crate::media::{SubtitleBackground, SubtitleOutline, SubtitleTextColor};

    for mode in [SettingsMode::Development, SettingsMode::User] {
        let mut controller = controller(mode);
        let original = controller.snapshot();

        let change =
            controller.dispatch(SettingsIntent::SubtitleTextColor(SubtitleTextColor::Yellow));
        assert!(change.persist && change.view_changed);
        assert_eq!(
            change
                .subtitle_appearance
                .map(|appearance| appearance.text_color),
            Some(SubtitleTextColor::Yellow)
        );
        assert_eq!(
            controller.view_model().subtitle_appearance.text_color,
            SubtitleTextColor::Yellow
        );
        assert_eq!(controller.snapshot().playback, original.playback);

        controller.dispatch(SettingsIntent::SubtitleOutline(SubtitleOutline::On));
        controller.dispatch(SettingsIntent::SubtitleBackground(
            SubtitleBackground::Strong,
        ));
        assert_eq!(
            controller.view_model().subtitle_appearance,
            crate::media::SubtitleAppearance {
                text_color: SubtitleTextColor::Yellow,
                outline: SubtitleOutline::On,
                background: SubtitleBackground::Strong,
            }
        );

        let mut config = crate::config::GlobalConfig::split(crate::storage::ServerCache::empty()).0;
        SettingsPersistenceAdapter::apply(controller.snapshot(), &mut config);
        assert_eq!(
            config.subtitle_style.appearance,
            controller.snapshot().subtitle_appearance
        );

        let reopened = SettingsController::from_snapshot(controller.snapshot(), mode);
        assert_eq!(
            reopened.view_model().subtitle_appearance,
            controller.snapshot().subtitle_appearance
        );

        controller.dispatch(SettingsIntent::SubtitleTextColor(SubtitleTextColor::White));
        controller.dispatch(SettingsIntent::SubtitleOutline(SubtitleOutline::Off));
        controller.dispatch(SettingsIntent::SubtitleBackground(SubtitleBackground::Off));
        assert_eq!(controller.snapshot(), original);
    }
}

#[test]
fn settings_search_accepts_the_current_interface_language() {
    let mut controller = controller(SettingsMode::Development);
    let item = SettingDescriptor {
        category: SettingsCategory::General,
        section: "界面",
        title: "语言",
        description: "应用界面语言",
        keywords: "app_language locale",
    };
    for (language, query) in [
        (AppLanguage::English, "Application interface"),
        (AppLanguage::ChineseTraditional, "應用介面"),
        (AppLanguage::ChineseSimplified, "应用界面"),
    ] {
        controller.dispatch(SettingsIntent::AppLanguage(language));
        controller.dispatch(SettingsIntent::Search(query.into()));
        assert!(controller.view_model().includes(&item));
        controller.dispatch(SettingsIntent::Search("not a setting".into()));
        assert!(!controller.view_model().includes(&item));
    }
}

#[test]
fn both_modes_keep_unedited_precision_when_applying_theme_language_and_decoder() {
    for mode in [SettingsMode::Development, SettingsMode::User] {
        let mut controller = controller(mode);
        let original = controller.snapshot();
        let theme = ColorTheme::ALL[1];
        let change = controller.dispatch(SettingsIntent::Theme(theme));
        assert!(change.persist && change.view_changed);
        assert_eq!(change.theme, Some(theme));
        assert!(!controller.dispatch(SettingsIntent::Theme(theme)).persist);
        assert_eq!(controller.snapshot().playback, original.playback);
        let language = TrackLanguage::ALL[1];
        let change = controller.dispatch(SettingsIntent::Language {
            language,
            audio: true,
        });
        assert!(change.persist);
        assert_eq!(change.languages.unwrap().audio, language);
        assert_eq!(controller.snapshot().playback, original.playback);
        controller.dispatch(SettingsIntent::HardwareDecode(HardwareDecodeMode::Off));
        let expected = PlaybackCacheConfig {
            hardware_decode: HardwareDecodeMode::Off,
            ..original.playback
        };
        assert_eq!(controller.snapshot().playback, expected);
    }
}

#[test]
fn auto_selection_persists_the_settings_modes_copyback_policy() {
    for (mode, expected) in [
        (SettingsMode::User, HardwareDecodeMode::Auto),
        (
            SettingsMode::Development,
            if cfg!(target_os = "macos") {
                HardwareDecodeMode::Auto
            } else {
                HardwareDecodeMode::AutoWithCopyback
            },
        ),
    ] {
        let mut controller = controller(mode);
        controller.dispatch(SettingsIntent::HardwareDecode(HardwareDecodeMode::Off));
        let original = controller.snapshot();
        let auto = mode.auto_hardware_decode();
        assert_eq!(auto, expected);
        let change = controller.dispatch(SettingsIntent::HardwareDecode(auto));
        assert!(change.persist && change.view_changed);
        assert_eq!(
            controller.snapshot().playback,
            PlaybackCacheConfig {
                hardware_decode: expected,
                ..original.playback
            }
        );
        assert!(
            !controller
                .dispatch(SettingsIntent::HardwareDecode(auto))
                .persist
        );
        let reopened = SettingsController::from_snapshot(controller.snapshot(), mode);
        assert_eq!(reopened.view_model().config.hardware_decode, expected);
    }
}

#[test]
fn user_settings_preserve_development_values_until_an_allowed_decoder_is_selected() {
    for hardware_decode in [
        HardwareDecodeMode::ForceVaapi,
        #[cfg(target_os = "macos")]
        HardwareDecodeMode::ForceVulkan,
        #[cfg(not(target_os = "macos"))]
        HardwareDecodeMode::AutoWithCopyback,
    ] {
        let mut snapshot = controller(SettingsMode::Development).snapshot();
        snapshot.playback.hardware_decode = hardware_decode;
        let mut controller =
            SettingsController::from_snapshot(snapshot.clone(), SettingsMode::User);
        assert_eq!(controller.snapshot(), snapshot);
        for hidden in [
            HardwareDecodeMode::ForceVaapi,
            HardwareDecodeMode::AutoWithCopyback,
        ] {
            let change = controller.dispatch(SettingsIntent::HardwareDecode(hidden));
            assert!(!change.persist && !change.view_changed);
            assert_eq!(controller.snapshot(), snapshot);
        }
        controller.dispatch(SettingsIntent::Theme(ColorTheme::ALL[1]));
        assert_eq!(controller.snapshot().playback, snapshot.playback);
        assert!(
            controller
                .dispatch(SettingsIntent::HardwareDecode(HardwareDecodeMode::Auto))
                .persist
        );
        assert_eq!(
            controller.view_model().config.hardware_decode,
            HardwareDecodeMode::Auto
        );
    }
}

#[test]
fn invalid_numeric_edits_never_enter_snapshot_and_retry_updates_only_the_edited_field() {
    let mut controller = controller(SettingsMode::Development);
    let original = controller.snapshot();
    for (field, inputs) in [
        (
            NumericSetting::CacheSecs,
            vec!["", ".", "-", "NaN", "inf", "-1", "1e"],
        ),
        (NumericSetting::MaxRanges, vec!["0", "65", "-1", "abc"]),
        (NumericSetting::HttpCacheChunkMib, vec!["0", "17"]),
        (NumericSetting::RangeRequestMib, vec!["0", "129"]),
        (
            NumericSetting::DiskCacheGib,
            vec!["0", "-1", "18446744073709551615"],
        ),
    ] {
        for input in inputs {
            assert!(
                !edit(&mut controller, field, input).persist,
                "{field:?}: {input}"
            );
            assert_eq!(controller.snapshot(), original);
            assert_eq!(
                controller.view_model().validation(field),
                SettingValidation::Invalid
            );
        }
    }
    let change = edit(&mut controller, NumericSetting::CacheSecs, "12.345678901");
    assert!(
        !change.persist && change.view_changed,
        "recovering the saved value only clears validation"
    );
    assert_eq!(
        controller
            .view_model()
            .validation(NumericSetting::CacheSecs),
        SettingValidation::Valid
    );
    assert!(edit(&mut controller, NumericSetting::CacheSecs, "42.987654321").persist);
    assert_eq!(controller.view_model().config.cache_secs, 42.987654321);
    assert_eq!(
        controller.view_model().config.disk_cache_max_bytes,
        original.playback.disk_cache_max_bytes
    );
    assert_eq!(
        controller
            .view_model()
            .validation(NumericSetting::DiskCacheGib),
        SettingValidation::Invalid
    );
}

#[test]
fn validation_projection_tracks_only_the_edited_field_and_notifies_on_transitions() {
    for mode in [SettingsMode::Development, SettingsMode::User] {
        let mut controller = controller(mode);
        let original = controller.snapshot();
        assert!(controller.view_model().editable);
        let field = NumericSetting::DiskCacheGib;
        assert_eq!(
            controller.view_model().validation(field),
            SettingValidation::Valid
        );
        let change = edit(&mut controller, field, "0");
        assert!(change.view_changed && !change.persist);
        let change = edit(&mut controller, field, "invalid");
        assert!(!change.view_changed && !change.persist);
        assert_eq!(controller.snapshot(), original);
        controller.dispatch(SettingsIntent::Category(SettingsCategory::Disk));
        controller.dispatch(SettingsIntent::Search("cache".into()));
        assert_eq!(
            controller.view_model().validation(field),
            SettingValidation::Invalid
        );
        assert_eq!(
            controller
                .view_model()
                .validation(NumericSetting::CacheSecs),
            SettingValidation::Valid
        );
        let change = edit(&mut controller, field, "5");
        assert!(change.view_changed && change.persist);
        assert_eq!(
            controller.view_model().validation(field),
            SettingValidation::Valid
        );
        let change = edit(&mut controller, field, "5");
        assert!(!change.view_changed && !change.persist);
        controller.dispatch(SettingsIntent::Close);
        assert!(!controller.view_model().editable);
        let change = edit(&mut controller, field, "invalid");
        assert!(!change.view_changed && !change.persist);
        assert_eq!(
            controller.view_model().validation(field),
            SettingValidation::Valid
        );
    }
}

#[test]
fn integer_edit_normalizes_dependencies_without_changing_the_requested_value() {
    let mut controller = SettingsController::from_snapshot(
        SettingsSnapshot {
            playback: PlaybackCacheConfig {
                http_cache_chunk_bytes: BYTES_PER_MIB,
                http_cache_max_bytes: BYTES_PER_MIB,
                http_cache_range_request_bytes: BYTES_PER_MIB,
                ..Default::default()
            },
            color_theme: ColorTheme::ALL[0],
            app_language: AppLanguage::default(),
            track_languages: PlaybackLanguagePreferences::default(),
            playback_debug_log: false,
            subtitle_appearance: Default::default(),
        },
        SettingsMode::Development,
    );
    assert!(edit(&mut controller, NumericSetting::HttpCacheChunkMib, "16").persist);
    let config = controller.view_model().config;
    assert_eq!(config.http_cache_chunk_bytes, 16 * BYTES_PER_MIB);
    assert_eq!(config.http_cache_max_bytes, 16 * BYTES_PER_MIB);
    assert_eq!(config.http_cache_range_request_bytes, 16 * BYTES_PER_MIB);
    let previous = controller.snapshot();
    assert!(!edit(&mut controller, NumericSetting::HttpCacheMib, "1").persist);
    assert_eq!(controller.snapshot(), previous);
}

#[test]
fn navigation_and_close_do_not_save_or_undo_already_applied_settings() {
    for mode in [SettingsMode::User, SettingsMode::Development] {
        let mut controller = controller(mode);
        let original = controller.snapshot();
        assert!(
            !controller
                .dispatch(SettingsIntent::Search("  HTTP 内存  ".into()))
                .persist
        );
        assert_eq!(controller.view_model().query, "HTTP 内存");
        assert!(
            !controller
                .dispatch(SettingsIntent::Category(SettingsCategory::Disk))
                .persist
        );
        assert_eq!(controller.view_model().category, SettingsCategory::Disk);
        assert!(controller.view_model().query.is_empty());
        controller.dispatch(SettingsIntent::Category(SettingsCategory::Readahead));
        assert_eq!(
            controller.view_model().category,
            if mode == SettingsMode::User {
                SettingsCategory::Disk
            } else {
                SettingsCategory::Readahead
            }
        );
        assert_eq!(controller.snapshot(), original);
        assert!(
            controller
                .dispatch(SettingsIntent::Toggle(ToggleSetting::DiskCache))
                .persist
        );
        let changed = controller.snapshot();
        assert!(!controller.dispatch(SettingsIntent::Close).persist);
        assert!(
            !controller
                .dispatch(SettingsIntent::Toggle(ToggleSetting::DiskCache))
                .persist
        );
        assert_eq!(controller.snapshot(), changed);
    }
}

#[test]
fn capacity_and_persistence_adapter_preserve_unrelated_global_and_catalog_data() {
    let mut controller = controller(SettingsMode::User);
    let original = controller.snapshot();
    controller.dispatch(SettingsIntent::MemoryBudget(Some(MemoryBudget::Gib1)));
    assert_eq!(
        controller.view_model().config.cache_secs,
        original.playback.cache_secs
    );
    assert_eq!(
        controller.view_model().config.disk_cache_max_bytes,
        original.playback.disk_cache_max_bytes
    );
    assert_eq!(
        controller.view_model().config.cache_dir,
        original.playback.cache_dir
    );
    let mut cache = crate::storage::ServerCache::empty();
    cache.playback_volume.level = 0.47;
    cache.set_window_size(1234, 789);
    cache.auto_start_server_id = Some("unchanged".into());
    let (mut global, catalog) = crate::config::GlobalConfig::split(cache);
    SettingsPersistenceAdapter::apply(controller.snapshot(), &mut global);
    let saved = global.snapshot(&catalog);
    assert_eq!(saved.playback, controller.snapshot().playback);
    assert_eq!(saved.playback_volume.level, 0.47);
    assert_eq!(saved.window_size().unwrap().width, 1234);
    assert_eq!(saved.auto_start_server_id.as_deref(), Some("unchanged"));
}

#[test]
fn subtitle_appearance_updates_preserve_vertical_position() {
    use crate::media::{SubtitleAppearance, SubtitleTextColor};

    let mut config = crate::config::GlobalConfig::split(crate::storage::ServerCache::empty()).0;
    config.subtitle_style.vertical_offset_fraction = Some(0.02);
    let snapshot = SettingsSnapshot {
        playback_debug_log: false,
        playback: PlaybackCacheConfig::default(),
        color_theme: ColorTheme::default(),
        app_language: AppLanguage::default(),
        track_languages: PlaybackLanguagePreferences::default(),
        subtitle_appearance: SubtitleAppearance {
            text_color: SubtitleTextColor::Yellow,
            ..Default::default()
        },
    };

    SettingsPersistenceAdapter::apply(snapshot, &mut config);

    assert_eq!(
        config.subtitle_style.appearance.text_color,
        SubtitleTextColor::Yellow
    );
    assert_eq!(config.subtitle_style.vertical_offset_fraction, Some(0.02));
}

#[test]
fn search_selector_matches_all_words_across_metadata_and_restores_category_filter() {
    let mut controller = controller(SettingsMode::Development);
    let item = SettingDescriptor {
        category: SettingsCategory::Memory,
        section: "共享预算",
        title: "HTTP 内存缓存",
        description: "缓存网络媒体数据",
        keywords: "http_cache_max_bytes transport",
    };
    assert!(!controller.view_model().includes(&item));
    controller.dispatch(SettingsIntent::Search(" Http   TRANSPORT 内存 ".into()));
    assert!(controller.view_model().includes(&item));
    controller.dispatch(SettingsIntent::Search("HTTP 不存在的选项".into()));
    assert!(!controller.view_model().includes(&item));
    controller.dispatch(SettingsIntent::Category(SettingsCategory::Memory));
    assert!(controller.view_model().includes(&item));
    assert!(controller.view_model().query.is_empty());
}

#[test]
fn theme_fallback_result_is_the_value_persisted_and_exposed_to_the_view() {
    let mut controller = controller(SettingsMode::User);
    let previous = controller.snapshot().playback;
    let change = controller.dispatch(SettingsIntent::Theme(ColorTheme::Frappe));
    assert!(change.persist);
    assert_eq!(change.theme, Some(ColorTheme::Frappe));
    controller.finish_theme_selection(ColorTheme::Mocha);
    assert_eq!(controller.view_model().color_theme, ColorTheme::Mocha);
    assert_eq!(controller.snapshot().color_theme, ColorTheme::Mocha);
    assert_eq!(controller.snapshot().playback, previous);
    controller.dispatch(SettingsIntent::Close);
    controller.finish_theme_selection(ColorTheme::Frappe);
    assert_eq!(controller.snapshot().color_theme, ColorTheme::Mocha);
}
