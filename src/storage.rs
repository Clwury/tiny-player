use std::{fs, path::Path};
use tiny_playback::{PlaybackCacheConfig, PlaybackVolumeSettings};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    app_metadata,
    media::{ItemSortPreferences, PlaybackLanguagePreferences, SubtitleStyle},
    search_history::SearchHistory,
    server::CachedServer,
    settings::AppLanguage,
    theme::ColorTheme,
};

const CACHE_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerCache {
    pub version: u32,
    pub device_id: String,
    pub servers: Vec<CachedServer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_start_server_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) icon_catalog_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) window: Option<WindowState>,
    /// Global playback tuning persisted alongside the server list. The
    /// `default` attribute keeps older cache files backward compatible.
    #[serde(default)]
    pub playback: PlaybackCacheConfig,
    #[serde(default)]
    pub color_theme: ColorTheme,
    #[serde(default)]
    pub(crate) app_language: AppLanguage,
    #[serde(default)]
    pub track_languages: PlaybackLanguagePreferences,
    #[serde(default)]
    pub playback_volume: PlaybackVolumeSettings,
    #[serde(default)]
    pub search_history: SearchHistory,
    #[serde(default)]
    pub items_sort: ItemSortPreferences,
    #[serde(default)]
    pub subtitle_style: SubtitleStyle,
    #[serde(default)]
    pub playback_debug_log: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowState {
    pub width: u32,
    pub height: u32,
}

impl ServerCache {
    pub fn empty() -> Self {
        Self {
            version: CACHE_VERSION,
            device_id: Uuid::new_v4().to_string(),
            servers: Vec::new(),
            auto_start_server_id: None,
            icon_catalog_url: None,
            window: None,
            playback: PlaybackCacheConfig::default(),
            color_theme: ColorTheme::default(),
            app_language: AppLanguage::default(),
            track_languages: PlaybackLanguagePreferences::default(),
            playback_volume: PlaybackVolumeSettings::default(),
            search_history: SearchHistory::default(),
            items_sort: ItemSortPreferences::default(),
            subtitle_style: SubtitleStyle::default(),
            playback_debug_log: false,
        }
    }

    pub fn window_size(&self) -> Option<WindowState> {
        self.window
            .as_ref()
            .filter(|window| window.width > 0 && window.height > 0)
            .cloned()
    }

    #[cfg(test)]
    pub fn set_window_size(&mut self, width: u32, height: u32) -> bool {
        if width == 0 || height == 0 {
            return false;
        }

        let next = WindowState { width, height };
        if self.window.as_ref() == Some(&next) {
            return false;
        }

        self.window = Some(next);
        true
    }
}

pub fn load_or_init() -> Result<ServerCache> {
    load_or_init_from(&cache_path()?)
}

pub fn save(cache: &ServerCache) -> Result<()> {
    save_to(cache, &cache_path()?)
}

#[cfg(test)]
pub fn upsert_server(cache: &mut ServerCache, server: CachedServer) -> String {
    with_catalog(cache, |catalog| {
        crate::server::feature::catalog::upsert_server(catalog, server)
    })
}
#[cfg(test)]
pub fn update_server_by_id(cache: &mut ServerCache, server: CachedServer) -> Result<()> {
    with_catalog(cache, |catalog| {
        crate::server::feature::catalog::update_server_by_id(catalog, server)
    })
}
#[cfg(test)]
pub fn delete_server_by_id(cache: &mut ServerCache, id: &str) -> bool {
    with_catalog(cache, |catalog| {
        crate::server::feature::catalog::delete_server_by_id(catalog, id)
    })
}
fn deduplicate_servers(cache: &mut ServerCache) {
    with_catalog(cache, crate::server::feature::catalog::deduplicate_servers);
}
fn with_catalog<R>(
    cache: &mut ServerCache,
    f: impl FnOnce(&mut crate::server::feature::ServerCatalog) -> R,
) -> R {
    let mut catalog = crate::server::feature::ServerCatalog {
        servers: std::mem::take(&mut cache.servers),
        auto_start_server_id: cache.auto_start_server_id.take(),
    };
    let result = f(&mut catalog);
    cache.servers = catalog.servers;
    cache.auto_start_server_id = catalog.auto_start_server_id;
    result
}

fn cache_path() -> Result<std::path::PathBuf> {
    Ok(app_metadata::config_dir()?.join("servers.json"))
}

pub(crate) fn load_or_init_from(path: &Path) -> Result<ServerCache> {
    if !path.exists() {
        return Ok(ServerCache::empty());
    }

    let bytes =
        fs::read(path).with_context(|| format!("读取服务器缓存失败：{}", path.display()))?;
    let mut cache: ServerCache = serde_json::from_slice(&bytes)
        .with_context(|| format!("解析服务器缓存失败：{}", path.display()))?;

    if cache.device_id.is_empty() {
        cache.device_id = Uuid::new_v4().to_string();
    }
    deduplicate_servers(&mut cache);
    // Normalize both newly added and hand-edited settings before they reach
    // the playback worker. This also makes old cache files (without a
    // `playback` field) behave exactly like a fresh configuration.
    cache.playback = cache.playback.clone().normalized();
    cache.playback_volume = cache.playback_volume.normalized();
    cache.subtitle_style = cache.subtitle_style.normalized();
    cache.search_history.normalize();

    Ok(cache)
}

pub(crate) fn save_to(cache: &ServerCache, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建服务器缓存目录失败：{}", parent.display()))?;
        set_dir_permissions(parent)?;
    }

    let temp_path = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(cache).context("序列化服务器缓存失败")?;
    fs::write(&temp_path, bytes)
        .with_context(|| format!("写入服务器缓存失败：{}", temp_path.display()))?;
    set_file_permissions(&temp_path)?;
    fs::rename(&temp_path, path)
        .with_context(|| format!("保存服务器缓存失败：{}", path.display()))?;

    Ok(())
}

#[cfg(unix)]
fn set_dir_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("设置服务器缓存目录权限失败：{}", path.display()))
}

#[cfg(not(unix))]
fn set_dir_permissions(_: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_file_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("设置服务器缓存文件权限失败：{}", path.display()))
}

#[cfg(not(unix))]
fn set_file_permissions(_: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{CachedItemCounts, Protocol, ServerEndpoint};

    fn server(id: &str, token: &str) -> CachedServer {
        CachedServer {
            id: id.to_string(),
            endpoint: ServerEndpoint {
                protocol: Protocol::Https,
                address: "example.com".to_string(),
                port: 443,
                path: String::new(),
            },
            username: "luv".to_string(),
            password: "secret".to_string(),
            user_id: Some("user-1".to_string()),
            server_id: Some("server-1".to_string()),
            server_name: Some("Home".to_string()),
            icon_url: None,
            icon_is_custom: false,
            access_token: Some(token.to_string()),
            item_counts: None,
            added_at_unix: 123,
        }
    }

    #[test]
    fn initializes_missing_cache() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");

        let cache = load_or_init_from(&path).unwrap();

        assert_eq!(cache.version, CACHE_VERSION);
        assert!(!cache.device_id.is_empty());
        assert!(cache.servers.is_empty());
        assert_eq!(cache.items_sort, ItemSortPreferences::default());
        assert!(!cache.playback_debug_log);
    }

    #[test]
    fn playback_debug_logging_defaults_off_in_old_settings_and_round_trips() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut json = serde_json::to_value(ServerCache::empty()).unwrap();
        json.as_object_mut().unwrap().remove("playback_debug_log");
        fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
        let mut cache = load_or_init_from(&path).unwrap();
        assert!(!cache.playback_debug_log);
        cache.playback.cache_secs = 42.125;
        for enabled in [true, false] {
            cache.playback_debug_log = enabled;
            save_to(&cache, &path).unwrap();
            let loaded = load_or_init_from(&path).unwrap();
            assert_eq!(loaded.playback_debug_log, enabled);
            assert_eq!(loaded.playback, cache.playback);
            assert_eq!(loaded.device_id, cache.device_id);
        }
    }

    #[test]
    fn old_caches_default_to_ascending_name_and_server_changes_preserve_saved_sort() {
        use crate::emby::{SortOrder, UserItemsSort};

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut json = serde_json::to_value(ServerCache::empty()).unwrap();
        json.as_object_mut().unwrap().remove("items_sort");
        fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
        let mut cache = load_or_init_from(&path).unwrap();
        assert_eq!(cache.items_sort.sort_by, UserItemsSort::SortName);
        assert_eq!(cache.items_sort.sort_order, SortOrder::Ascending);

        cache.items_sort = ItemSortPreferences {
            sort_by: UserItemsSort::PremiereDate,
            sort_order: SortOrder::Descending,
        };
        let mut other_server = server("second", "second-token");
        other_server.endpoint.path = "/second".into();
        cache.servers = vec![server("first", "first-token"), other_server];
        save_to(&cache, &path).unwrap();
        let mut loaded = load_or_init_from(&path).unwrap();
        assert_eq!(loaded.servers.len(), 2);
        assert_eq!(loaded.items_sort, cache.items_sort);
        assert!(delete_server_by_id(&mut loaded, "first"));
        save_to(&loaded, &path).unwrap();
        assert_eq!(
            load_or_init_from(&path).unwrap().items_sort,
            cache.items_sort
        );
    }

    #[test]
    fn search_history_loads_old_caches_normalizes_entries_and_persists_clear() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut json = serde_json::to_value(ServerCache::empty()).unwrap();
        json.as_object_mut().unwrap().remove("search_history");
        fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
        assert!(
            load_or_init_from(&path)
                .unwrap()
                .search_history
                .entries()
                .is_empty()
        );

        let mut entries = vec!["  Dune  ".to_string(), " ".into(), "Dune".into()];
        entries.extend((0..35).map(|i| format!("电影 {i}")));
        json["search_history"] = serde_json::to_value(entries).unwrap();
        fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
        let mut cache = load_or_init_from(&path).unwrap();
        assert_eq!(cache.search_history.entries().len(), 30);
        assert_eq!(cache.search_history.entries()[0], "Dune");
        assert_eq!(cache.search_history.entries()[29], "电影 28");
        save_to(&cache, &path).unwrap();
        assert_eq!(
            load_or_init_from(&path).unwrap().search_history,
            cache.search_history
        );

        cache.search_history.clear();
        save_to(&cache, &path).unwrap();
        assert!(
            load_or_init_from(&path)
                .unwrap()
                .search_history
                .entries()
                .is_empty()
        );
    }

    #[test]
    fn saves_and_loads_cache() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut cache = ServerCache::empty();
        cache.servers.push(server("server-local", "token"));

        save_to(&cache, &path).unwrap();
        let loaded = load_or_init_from(&path).unwrap();

        assert_eq!(loaded.device_id, cache.device_id);
        assert_eq!(loaded.servers.len(), 1);
        assert_eq!(loaded.servers[0].access_token.as_deref(), Some("token"));
    }

    #[test]
    fn loaded_subtitle_style_is_normalized() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        for (stored, expected) in [(12.0, Some(1.0)), (0.005, None), (-0.29, None)] {
            let mut cache = ServerCache::empty();
            cache.subtitle_style.vertical_offset_fraction = Some(stored);
            save_to(&cache, &path).unwrap();
            let loaded = load_or_init_from(&path).unwrap();
            assert_eq!(
                loaded.subtitle_style.vertical_offset_fraction, expected,
                "{stored}"
            );
        }
    }

    #[test]
    fn legacy_cache_without_subtitle_style_uses_defaults() {
        let mut cache = ServerCache::empty();
        cache.subtitle_style.appearance.text_color = crate::media::SubtitleTextColor::Yellow;
        cache.subtitle_style.vertical_offset_fraction = Some(0.02);
        let mut json = serde_json::to_value(&cache).unwrap();
        json.as_object_mut().unwrap().remove("subtitle_style");
        let loaded: ServerCache = serde_json::from_value(json).unwrap();
        assert_eq!(
            loaded.subtitle_style,
            crate::media::SubtitleStyle::default()
        );
    }

    #[test]
    fn legacy_auth_refresh_flag_is_ignored_and_removed_on_save() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut cache = ServerCache::empty();
        cache.servers.push(server("server-local", "token"));
        let mut legacy = serde_json::to_value(&cache).unwrap();
        legacy["servers"][0]["needs_auth_refresh"] = serde_json::json!(true);
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let loaded = load_or_init_from(&path).unwrap();
        assert_eq!(loaded.servers[0].access_token.as_deref(), Some("token"));
        save_to(&loaded, &path).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(saved["servers"][0].get("needs_auth_refresh").is_none());
    }

    #[test]
    fn loading_duplicate_cards_preserves_first_card_order_and_auto_start() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut cache = ServerCache::empty();
        let mut first = server("first", "first-token");
        first.icon_url = Some("https://example.com/custom.png".into());
        first.icon_is_custom = true;
        let mut other = server("other", "other-token");
        other.endpoint.path = "/other".into();
        cache.servers = vec![
            first.clone(),
            other,
            server("duplicate", "duplicate-token"),
            server("another-duplicate", "another-token"),
        ];
        cache.auto_start_server_id = Some("another-duplicate".into());
        save_to(&cache, &path).unwrap();

        let loaded = load_or_init_from(&path).unwrap();

        assert_eq!(loaded.servers.len(), 2);
        assert_eq!(loaded.servers[0].id, "first");
        assert_eq!(loaded.servers[1].id, "other");
        assert_eq!(loaded.auto_start_server_id.as_deref(), Some("first"));
        assert_eq!(
            serde_json::to_value(&loaded.servers[0]).unwrap(),
            serde_json::to_value(first).unwrap()
        );
        save_to(&loaded, &path).unwrap();
        assert_eq!(
            serde_json::to_value(load_or_init_from(&path).unwrap()).unwrap(),
            serde_json::to_value(loaded).unwrap()
        );
    }

    #[test]
    fn saves_and_loads_playback_settings() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut cache = ServerCache::empty();
        cache.playback.cache_secs = 42.5;
        cache.playback.adaptive_readahead = false;
        cache.playback.total_cache_max_bytes = 96 * 1024 * 1024;

        save_to(&cache, &path).unwrap();
        let loaded = load_or_init_from(&path).unwrap();

        assert_eq!(loaded.playback.cache_secs, 42.5);
        assert!(!loaded.playback.adaptive_readahead);
        assert_eq!(loaded.playback.total_cache_max_bytes, 96 * 1024 * 1024);
    }

    #[test]
    fn saves_and_restores_color_theme() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut cache = ServerCache::empty();
        for selection in ColorTheme::ALL {
            cache.color_theme = selection;
            save_to(&cache, &path).unwrap();
            assert_eq!(load_or_init_from(&path).unwrap().color_theme, selection);
        }
    }

    #[test]
    fn interface_language_round_trips_and_old_or_unknown_values_keep_other_settings() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut cache = ServerCache::empty();
        cache.device_id = "existing-device".into();
        cache.playback.cache_secs = 42.123456789;
        cache.servers.push(server("server-local", "token"));
        for language in AppLanguage::ALL {
            cache.app_language = language;
            save_to(&cache, &path).unwrap();
            let loaded = load_or_init_from(&path).unwrap();
            assert_eq!(loaded.app_language, language);
            assert_eq!(loaded.playback, cache.playback);
            assert_eq!(loaded.servers[0].id, "server-local");
        }
        for value in [None, Some("unknown-locale")] {
            let mut json = serde_json::to_value(&cache).unwrap();
            json.as_object_mut().unwrap().remove("app_language");
            if let Some(value) = value {
                json["app_language"] = value.into();
            }
            fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
            let loaded = load_or_init_from(&path).unwrap();
            assert_eq!(loaded.app_language, AppLanguage::ChineseSimplified);
            assert_eq!(loaded.device_id, "existing-device");
            assert_eq!(loaded.playback, cache.playback);
            assert_eq!(loaded.servers[0].id, "server-local");
        }
    }

    #[test]
    fn saves_and_restores_track_languages() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut cache = ServerCache::empty();
        for language in crate::media::TrackLanguage::ALL {
            cache.track_languages.audio = language;
            cache.track_languages.subtitle = language;
            save_to(&cache, &path).unwrap();
            assert_eq!(
                load_or_init_from(&path).unwrap().track_languages,
                cache.track_languages
            );
        }
    }

    #[test]
    fn missing_or_unknown_track_languages_preserve_other_settings() {
        let mut json = serde_json::to_value(ServerCache::empty()).unwrap();
        json["device_id"] = "existing-device".into();
        json["track_languages"] = serde_json::json!({"audio": "unknown-language"});
        let cache: ServerCache = serde_json::from_value(json).unwrap();
        assert_eq!(
            cache.track_languages,
            PlaybackLanguagePreferences::default()
        );
        assert_eq!(cache.device_id, "existing-device");
    }

    #[test]
    fn saves_and_restores_volume_and_the_unmuted_level() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut cache = ServerCache::empty();
        for level in [0.42, 0.0] {
            cache.playback_volume = PlaybackVolumeSettings {
                level,
                unmuted_level: 0.42,
            };
            save_to(&cache, &path).unwrap();
            assert_eq!(
                load_or_init_from(&path).unwrap().playback_volume,
                cache.playback_volume
            );
        }
    }

    #[test]
    fn loaded_volume_is_normalized_without_changing_other_settings() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut cache = ServerCache::empty();
        cache.device_id = "existing-device".into();
        cache.playback.cache_secs = 42.5;
        for (level, unmuted_level, expected_level, expected_unmuted_level) in [
            (2.0, 0.42, 1.0, 1.0),
            (-0.1, 0.42, 0.0, 0.42),
            (0.0, 0.0, 0.0, 1.0),
            (0.0, 2.0, 0.0, 1.0),
        ] {
            cache.playback_volume = PlaybackVolumeSettings {
                level,
                unmuted_level,
            };
            save_to(&cache, &path).unwrap();
            let loaded = load_or_init_from(&path).unwrap();
            assert_eq!(loaded.playback_volume.level, expected_level);
            assert_eq!(loaded.playback_volume.unmuted_level, expected_unmuted_level);
            assert_eq!(loaded.device_id, "existing-device");
            assert_eq!(loaded.playback.cache_secs, 42.5);
        }
    }

    #[test]
    fn unknown_color_theme_falls_back_without_discarding_server_settings() {
        let mut json = serde_json::to_value(ServerCache::empty()).unwrap();
        json["color_theme"] = "removed-theme".into();
        json["device_id"] = "existing-device".into();
        let cache: ServerCache = serde_json::from_value(json).unwrap();
        assert_eq!(cache.color_theme, ColorTheme::Mocha);
        assert_eq!(cache.device_id, "existing-device");
    }

    #[test]
    fn loads_cache_without_window_state() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        fs::write(
            &path,
            r#"{"version":1,"device_id":"device-local","servers":[]}"#,
        )
        .unwrap();

        let loaded = load_or_init_from(&path).unwrap();

        assert_eq!(loaded.device_id, "device-local");
        assert_eq!(loaded.window_size(), None);
        assert_eq!(loaded.auto_start_server_id, None);
        assert_eq!(loaded.playback, PlaybackCacheConfig::default());
        assert_eq!(loaded.color_theme, ColorTheme::Mocha);
        assert_eq!(loaded.playback_volume, PlaybackVolumeSettings::default());
        assert_eq!(
            loaded.track_languages,
            PlaybackLanguagePreferences::default()
        );
    }

    #[test]
    fn saves_and_loads_window_size() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut cache = ServerCache::empty();

        assert!(cache.set_window_size(1280, 800));
        save_to(&cache, &path).unwrap();
        let loaded = load_or_init_from(&path).unwrap();

        assert_eq!(
            loaded.window_size(),
            Some(WindowState {
                width: 1280,
                height: 800,
            })
        );
    }

    #[test]
    fn saves_and_loads_item_counts() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("servers.json");
        let mut cache = ServerCache::empty();
        let mut server = server("server-local", "token");
        server.item_counts = Some(CachedItemCounts {
            movie_count: 16417,
            series_count: 16395,
        });
        cache.servers.push(server);

        save_to(&cache, &path).unwrap();
        let loaded = load_or_init_from(&path).unwrap();

        assert_eq!(
            loaded.servers[0].item_counts,
            Some(CachedItemCounts {
                movie_count: 16417,
                series_count: 16395,
            })
        );
    }

    #[test]
    fn upserts_same_server_and_user() {
        let mut cache = ServerCache::empty();
        upsert_server(&mut cache, server("first", "old"));
        cache.auto_start_server_id = Some("first".into());
        upsert_server(&mut cache, server("second", "new"));

        assert_eq!(cache.servers.len(), 1);
        assert_eq!(cache.servers[0].id, "first");
        assert_eq!(cache.auto_start_server_id.as_deref(), Some("first"));
        assert_eq!(cache.servers[0].access_token.as_deref(), Some("new"));
    }

    #[test]
    fn upsert_matches_endpoint_and_username_without_matching_remote_ids() {
        for (server_id, user_id) in [
            (None, None),
            (Some("different-server"), Some("different-user")),
        ] {
            let mut cache = ServerCache::empty();
            cache.servers.push(server("first", "old"));
            let mut duplicate = server("duplicate", "new");
            duplicate.server_id = server_id.map(str::to_owned);
            duplicate.user_id = user_id.map(str::to_owned);
            duplicate.password = "new-password".into();

            assert_eq!(upsert_server(&mut cache, duplicate), "first");

            assert_eq!(cache.servers.len(), 1);
            assert_eq!(cache.servers[0].password, "new-password");
            assert_eq!(cache.servers[0].access_token.as_deref(), Some("new"));
        }
    }

    #[test]
    fn upsert_removes_all_existing_duplicates_and_redirects_auto_start() {
        let mut cache = ServerCache::empty();
        cache.servers = vec![server("first", "old"), server("duplicate", "old")];
        cache.auto_start_server_id = Some("duplicate".into());

        assert_eq!(upsert_server(&mut cache, server("new", "new")), "first");

        assert_eq!(cache.servers.len(), 1);
        assert_eq!(cache.servers[0].access_token.as_deref(), Some("new"));
        assert_eq!(cache.auto_start_server_id.as_deref(), Some("first"));
    }

    #[test]
    fn endpoint_fields_and_username_distinguish_cards_even_with_identical_remote_ids() {
        for (protocol, address, port, path, username) in [
            (Protocol::Http, "example.com", 443, "", "luv"),
            (Protocol::Https, "other.example.com", 443, "", "luv"),
            (Protocol::Https, "example.com", 8443, "", "luv"),
            (Protocol::Https, "example.com", 443, "/custom", "luv"),
            (Protocol::Https, "example.com", 443, "/emby", "luv"),
            (Protocol::Https, "example.com", 443, "", "other-user"),
            (Protocol::Https, "example.com", 443, "", "Luv"),
        ] {
            let mut cache = ServerCache::empty();
            cache.servers.push(server("first", "first-token"));
            let mut second = server("second", "second-token");
            second.endpoint = ServerEndpoint {
                protocol,
                address: address.into(),
                port,
                path: path.into(),
            };
            second.username = username.into();

            assert_eq!(upsert_server(&mut cache, second.clone()), "second");
            assert_eq!(cache.servers.len(), 2);
            second.access_token = Some("refreshed-token".into());
            update_server_by_id(&mut cache, second).unwrap();
            assert_eq!(cache.servers[0].id, "first");
            assert_eq!(cache.servers[1].id, "second");
            assert_eq!(
                cache.servers[1].access_token.as_deref(),
                Some("refreshed-token")
            );

            let conflict = CachedServer {
                id: "second".into(),
                ..cache.servers[0].clone()
            };
            update_server_by_id(&mut cache, conflict).unwrap();
            assert_eq!(cache.servers.len(), 1);
            assert_eq!(cache.servers[0].id, "second");
        }
    }

    #[test]
    fn editing_overwrites_all_conflicts_preserving_order_and_auto_start() {
        for auto_start in [
            None,
            Some("before"),
            Some("edited"),
            Some("after"),
            Some("other"),
        ] {
            let mut cache = ServerCache::empty();
            let mut edited = server("edited", "edited-token");
            edited.username = "other-user".into();
            edited.icon_url = Some("https://example.com/custom.png".into());
            edited.icon_is_custom = true;
            let mut other = server("other", "other-token");
            other.endpoint.path = "/other".into();
            cache.servers = vec![
                server("before", "before-token"),
                other.clone(),
                edited.clone(),
                server("after", "after-token"),
            ];
            cache.auto_start_server_id = auto_start.map(str::to_owned);
            edited.username = "luv".into();
            edited.password = "edited-password".into();

            update_server_by_id(&mut cache, edited.clone()).unwrap();

            assert_eq!(
                serde_json::to_value(&cache.servers).unwrap(),
                serde_json::to_value(vec![other, edited]).unwrap()
            );
            assert_eq!(
                cache.auto_start_server_id.as_deref(),
                match auto_start {
                    Some("before" | "after") => Some("edited"),
                    other => other,
                }
            );
        }
    }

    #[test]
    fn updates_server_by_id() {
        let mut cache = ServerCache::empty();
        cache.servers.push(server("server-local", "old"));
        cache.auto_start_server_id = Some("server-local".into());
        let mut updated = server("server-local", "new");
        updated.endpoint.address = "updated.example.com".to_string();
        updated.username = "new-user".to_string();
        updated.password = "new-secret".to_string();

        update_server_by_id(&mut cache, updated).unwrap();

        assert_eq!(cache.servers.len(), 1);
        assert_eq!(cache.servers[0].id, "server-local");
        assert_eq!(cache.servers[0].endpoint.address, "updated.example.com");
        assert_eq!(cache.servers[0].username, "new-user");
        assert_eq!(cache.servers[0].password, "new-secret");
        assert_eq!(cache.servers[0].access_token.as_deref(), Some("new"));
        assert_eq!(cache.auto_start_server_id.as_deref(), Some("server-local"));
    }

    #[test]
    fn update_missing_server_by_id_returns_error_without_changing_cache() {
        let mut cache = ServerCache::empty();
        cache.servers.push(server("server-local", "old"));

        assert_eq!(
            update_server_by_id(&mut cache, server("missing", "new"))
                .unwrap_err()
                .to_string(),
            "服务器不存在"
        );

        assert_eq!(cache.servers.len(), 1);
        assert_eq!(cache.servers[0].id, "server-local");
        assert_eq!(cache.servers[0].access_token.as_deref(), Some("old"));
    }

    #[test]
    fn deletes_server_by_id() {
        let mut cache = ServerCache::empty();
        cache.servers.push(server("first", "old"));
        let mut second = server("second", "new");
        second.endpoint.address = "other.example.com".to_string();
        cache.servers.push(second);
        cache.auto_start_server_id = Some("second".into());

        assert!(delete_server_by_id(&mut cache, "first"));

        assert_eq!(cache.servers.len(), 1);
        assert_eq!(cache.servers[0].id, "second");
        assert_eq!(cache.auto_start_server_id.as_deref(), Some("second"));
        assert!(delete_server_by_id(&mut cache, "second"));
        assert_eq!(cache.auto_start_server_id, None);
    }

    #[test]
    fn delete_missing_server_by_id_returns_false() {
        let mut cache = ServerCache::empty();
        cache.servers.push(server("server-local", "old"));

        assert!(!delete_server_by_id(&mut cache, "missing"));

        assert_eq!(cache.servers.len(), 1);
        assert_eq!(cache.servers[0].id, "server-local");
    }
}
