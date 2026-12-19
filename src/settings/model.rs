use super::{AppLanguage, memory_budget::MemoryBudget};
use crate::{
    media::{
        PlaybackLanguagePreferences, SubtitleAppearance, SubtitleBackground, SubtitleOutline,
        SubtitleTextColor, TrackLanguage,
    },
    theme::ColorTheme,
};
use tiny_playback::{
    CacheUnlinkPolicy, HardwareDecodeMode, PlaybackCacheConfig, PlaybackCacheMode,
    PlaybackSeekableCacheMode,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingsMode {
    Development,
    User,
}

impl SettingsMode {
    pub(crate) fn resolve(debug_build: bool, override_value: Option<&str>) -> Self {
        match override_value
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("1" | "true" | "on") => Self::Development,
            Some("0" | "false" | "off") => Self::User,
            _ if debug_build => Self::Development,
            _ => Self::User,
        }
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Development => "开发设置",
            Self::User => "设置",
        }
    }

    pub(crate) fn auto_hardware_decode(self) -> HardwareDecodeMode {
        match self {
            Self::Development if !cfg!(target_os = "macos") => HardwareDecodeMode::AutoWithCopyback,
            _ => HardwareDecodeMode::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SettingsCategory {
    #[default]
    General,
    Appearance,
    Playback,
    Cache,
    Memory,
    Disk,
    Readahead,
    About,
}

impl SettingsCategory {
    pub(crate) const USER: [Self; 6] = [
        Self::General,
        Self::Appearance,
        Self::Playback,
        Self::Memory,
        Self::Disk,
        Self::About,
    ];
    pub(crate) const ALL: [Self; 8] = [
        Self::General,
        Self::Appearance,
        Self::Playback,
        Self::Cache,
        Self::Memory,
        Self::Disk,
        Self::Readahead,
        Self::About,
    ];

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::General => "常规",
            Self::Appearance => "外观",
            Self::Playback => "播放",
            Self::Cache => "缓存策略",
            Self::Memory => "内存缓存",
            Self::Disk => "磁盘缓存",
            Self::Readahead => "预读策略",
            Self::About => "关于",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ToggleSetting {
    DecoderFramedrop,
    DiskCache,
    CachePause,
    CachePauseInitial,
    DonateBuffer,
    AdaptiveReadahead,
    AutomaticHysteresis,
    DemuxerCacheWait,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NumericSetting {
    TotalCacheMib,
    HttpCacheMib,
    HttpCacheChunkMib,
    DemuxerForwardMib,
    DemuxerBackMib,
    RangeRequestMib,
    CacheSecs,
    ReadaheadSecs,
    PacketReadaheadSecs,
    HysteresisSecs,
    CachePauseWaitSecs,
    MaxRanges,
    DiskCacheGib,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingValidation {
    Valid,
    Invalid,
}

pub(crate) enum SettingsIntent {
    PlaybackDebugLog(bool),
    AppLanguage(AppLanguage),
    Theme(ColorTheme),
    Language {
        language: TrackLanguage,
        audio: bool,
    },
    HardwareDecode(HardwareDecodeMode),
    MemoryBudget(Option<MemoryBudget>),
    Mode(PlaybackCacheMode),
    SeekableCache(PlaybackSeekableCacheMode),
    UnlinkFiles(CacheUnlinkPolicy),
    SubtitleScale(f32),
    SubtitleTextColor(SubtitleTextColor),
    SubtitleOutline(SubtitleOutline),
    SubtitleBackground(SubtitleBackground),
    Toggle(ToggleSetting),
    EditNumber {
        field: NumericSetting,
        input: String,
    },
    Category(SettingsCategory),
    Search(String),
    Close,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SettingsSnapshot {
    pub(crate) playback_debug_log: bool,
    pub(crate) playback: PlaybackCacheConfig,
    pub(crate) color_theme: ColorTheme,
    pub(crate) app_language: AppLanguage,
    pub(crate) track_languages: PlaybackLanguagePreferences,
    pub(crate) subtitle_appearance: SubtitleAppearance,
}

#[derive(Default)]
pub(crate) struct SettingsChange {
    pub(crate) persist: bool,
    pub(crate) view_changed: bool,
    pub(crate) theme: Option<ColorTheme>,
    pub(crate) app_language: Option<AppLanguage>,
    pub(crate) languages: Option<PlaybackLanguagePreferences>,
    pub(crate) subtitle_appearance: Option<SubtitleAppearance>,
}

/// Search/category metadata is independent of the concrete GPUI control.
pub(crate) struct SettingDescriptor {
    pub(crate) category: SettingsCategory,
    pub(crate) section: &'static str,
    pub(crate) title: &'static str,
    pub(crate) description: &'static str,
    pub(crate) keywords: &'static str,
}
