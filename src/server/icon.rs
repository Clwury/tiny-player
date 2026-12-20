use std::{collections::HashSet, sync::Arc};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use url::Url;

pub(crate) const DEFAULT_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/lige47/lige_icon/main/lige-emby-icon.json";

#[derive(Deserialize)]
struct Catalog {
    icons: Vec<serde_json::Value>,
}

#[derive(Debug)]
pub(crate) struct Icon {
    pub(crate) name: String,
    pub(crate) url: String,
    key: String,
}

pub(crate) fn valid_icon_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

pub(crate) fn parse_catalog(bytes: &[u8]) -> Result<Arc<[Icon]>> {
    let Catalog { icons } =
        serde_json::from_slice(bytes).context("图标库格式无效，请检查 JSON 中的 icons 数组")?;
    let icons: Arc<[Icon]> = icons
        .into_iter()
        .filter_map(|entry| {
            let name = entry.get("name")?.as_str()?.trim();
            let url = entry.get("url")?.as_str()?.trim();
            if name.is_empty() || !valid_icon_url(url) {
                return None;
            }
            Some(Icon {
                name: name.to_owned(),
                url: url.to_owned(),
                key: name_tokens(name).concat(),
            })
        })
        .collect();
    ensure!(!icons.is_empty(), "图标库中没有可用的图标");
    Ok(icons)
}

// Keep the original order and all variants in the picker. Only automatic
// matching prefers Emby artwork and the original over numbered variants.
pub(crate) fn match_icon_url<'a>(server_name: &str, icons: &'a [Icon]) -> Option<&'a str> {
    let mut candidates: Vec<_> = icons.iter().filter(|icon| !icon.key.is_empty()).collect();
    candidates.sort_by_cached_key(|icon| {
        (
            !icon.name.to_ascii_lowercase().contains("emby"),
            icon.name.contains('('),
            icon.name.len(),
        )
    });
    let mut names = HashSet::new();
    candidates.retain(|icon| names.insert(icon.key.as_str()));
    best_match(server_name, candidates).map(|icon| icon.url.as_str())
}

fn best_match<'a>(
    server_name: &str,
    icons: impl IntoIterator<Item = &'a Icon>,
) -> Option<&'a Icon> {
    let tokens = name_tokens(server_name);
    let key = tokens.concat();
    if key.is_empty() {
        return None;
    }

    let mut best = None;
    let mut best_score = 0.0;
    let mut runner_up: f64 = 0.0;
    for icon in icons {
        let score = match_score(&key, &tokens, &icon.key);
        if score > best_score {
            runner_up = best_score;
            best_score = score;
            best = Some(icon);
        } else {
            runner_up = runner_up.max(score);
        }
    }
    // Similar names should not silently pick an unrelated server's artwork.
    best.filter(|_| best_score == 1.0 || best_score - runner_up >= 0.03)
}

fn match_score(server: &str, tokens: &[String], icon: &str) -> f64 {
    if server == icon {
        return 1.0;
    }
    let icon_len = icon.chars().count();
    let server_len = server.chars().count();
    if icon_len >= 3 && tokens.iter().any(|token| token == icon) {
        return 0.97;
    }
    let coverage = icon_len as f64 / server_len as f64;
    if icon_len >= 4 && coverage >= 0.6 && server.contains(icon) {
        return 0.92 + coverage * 0.04;
    }
    if (5..=256).contains(&icon_len) && (5..=256).contains(&server_len) {
        let similarity = strsim::normalized_damerau_levenshtein(server, icon);
        if similarity >= 0.85 {
            return similarity * 0.95;
        }
    }
    0.0
}

fn name_tokens(name: &str) -> Vec<String> {
    let lowercase = name.to_lowercase();
    let mut remainder = lowercase.as_str();
    let mut name = String::new();
    while let Some(start) = remainder.find('(') {
        name.push_str(&remainder[..start]);
        let suffix = &remainder[start + 1..];
        let Some(end) = suffix.find(')') else {
            remainder = suffix;
            break;
        };
        if suffix[..end].is_empty() || !suffix[..end].chars().all(|ch| ch.is_ascii_digit()) {
            name.push(' ');
            name.push_str(&suffix[..end]);
            name.push(' ');
        }
        remainder = &suffix[end + 1..];
    }
    name.push_str(remainder);
    name.split(|ch: char| !ch.is_alphanumeric())
        // Treat attached and separated suffixes alike: OkEmby and Ok-emby.
        .map(|token| token.strip_suffix("emby").unwrap_or(token))
        .filter(|token| {
            !token.is_empty()
                && !matches!(
                    *token,
                    "emby" | "server" | "media" | "服务器" | "影视" | "影音" | "媒体库"
                )
        })
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
pub(crate) static TEST_ICONS: std::sync::LazyLock<Arc<[Icon]>> = std::sync::LazyLock::new(|| {
    let names = [
        "emby",
        "UHD",
        "UHD(1)-emby",
        "UHD-emby",
        "AlphaTV(1)-emby",
        "AlphaTV-emby",
        "Ok-emby",
        "onemby",
        "moli",
        "moli-emby",
        "now",
        "Terminus-emby",
    ];
    let icons = names.into_iter().map(String::from)
        .chain((0..80).map(|i| format!("example-{i}")))
        .map(|name| serde_json::json!({"name": name, "url": format!("https://example.com/{name}.png")}))
        .collect::<Vec<_>>();
    parse_catalog(&serde_json::to_vec(&serde_json::json!({"icons": icons})).unwrap()).unwrap()
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_catalog_preserves_every_icon_and_variant_in_source_order() {
        let icons = parse_catalog(
            br#"{
            "name": "Catalog", "description": "Custom icons",
            "icons": [
                {"name":" emby ", "url":"https:\/\/example.com\/one.png"},
                {"name":"Missing URL"},
                {"name":"Null URL","url":null},
                {"name":false,"url":"https://example.com/not-an-icon"},
                null,
                {"name":"bad", "url":"file:///tmp/icon.png"},
                {"name":" ", "url":"https://example.com/three"},
                {"name":"emby(1)", "url":" http://localhost:8080/two.png?rev=2 "}
            ]
        }"#,
        )
        .unwrap();
        assert_eq!(icons.len(), 2);
        assert_eq!(icons[0].name, "emby");
        assert_eq!(icons[0].url, "https://example.com/one.png");
        assert_eq!(icons[1].name, "emby(1)");
        assert_eq!(icons[1].url, "http://localhost:8080/two.png?rev=2");
    }

    fn icon_file(name: &str) -> Option<&'static str> {
        match_icon_url(name, &TEST_ICONS).and_then(|url| url.rsplit('/').next())
    }

    #[test]
    fn matches_names_ignoring_case_spacing_and_emby_suffix() {
        for name in ["AlphaTV", "alpha tv", "🎬 ALPHA-TV Emby", "AlphaTV(2)-emby"] {
            assert_eq!(icon_file(name), Some("AlphaTV-emby.png"), "{name}");
        }
    }

    #[test]
    fn matches_emby_suffixes_without_a_separator() {
        for name in [
            "OkEmby",
            "okemby",
            "OKEMBY",
            "Ok-emby",
            "Ok Emby",
            "OkEmby(2)",
        ] {
            assert_eq!(icon_file(name), Some("Ok-emby.png"), "{name}");
        }
        assert_eq!(icon_file("AlphaTVEmby"), Some("AlphaTV-emby.png"));
        assert_eq!(icon_file("UHDEmby"), Some("UHD-emby.png"));
        assert_eq!(icon_file("onemby"), Some("onemby.png"));
    }

    #[test]
    fn prefers_emby_artwork_when_multiple_icons_match_the_same_name() {
        for name in ["UHD", "uhd", "UHD-emby", "UHD Emby | 主线路"] {
            assert_eq!(icon_file(name), Some("UHD-emby.png"), "{name}");
        }
        assert_eq!(icon_file("moli"), Some("moli-emby.png"));
        assert_eq!(icon_file("now"), Some("now.png"));
    }

    #[test]
    fn matches_a_small_spelling_error_in_a_distinctive_name() {
        assert_eq!(icon_file("Termni us"), Some("Terminus-emby.png"));
    }

    #[test]
    fn unknown_generic_and_short_partial_names_use_the_default_icon() {
        for name in [
            "",
            "Emby",
            "Emby Server",
            "我的私人影院",
            "xx",
            "family videos",
            "OkEmbyPlus",
            "MyOkEmby",
        ] {
            assert_eq!(match_icon_url(name, &TEST_ICONS), None, "{name}");
        }
    }

    #[test]
    fn ambiguous_similar_names_use_the_default_icon() {
        let icons = ["starcats", "starcuts"].map(|key| Icon {
            name: key.into(),
            url: format!("https://example.com/{key}.png"),
            key: key.into(),
        });
        assert!(best_match("starcots", &icons).is_none());
        assert_eq!(best_match("starcats", &icons).unwrap().name, "starcats");
    }

    #[test]
    fn rejects_invalid_or_unusable_catalogs() {
        for json in [
            "invalid",
            "{}",
            r#"{"icons":[]}"#,
            r#"{"icons":[{"name":"a","url":"https://user:pass@example.org/a"}]}"#,
            r#"{"icons":[{"name":"a","url":"file:///a"}]}"#,
        ] {
            assert!(parse_catalog(json.as_bytes()).is_err(), "{json}");
        }
    }
}
