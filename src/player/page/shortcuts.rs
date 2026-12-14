use super::subtitles::{SUBTITLE_SCALE_STEP, subtitle_vertical_adjust_step};
use super::*;
use crate::player::model::shortcuts::{
    LONG_SEEK_STEP_SECONDS, PlaybackShortcut, SEEK_STEP_SECONDS,
};
use crate::player::queue::QueueAction;
use tiny_playback::PlaybackRateChange;

#[cfg(test)]
mod interaction_tests;

impl PlaybackPage {
    pub(super) fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(shortcut) = playback_shortcut_for_event(event) else {
            return;
        };
        if self.dispatch_playback_shortcut(shortcut, window, cx) {
            cx.stop_propagation();
        }
    }

    pub(super) fn dispatch_playback_shortcut(
        &mut self,
        shortcut: PlaybackShortcut,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match shortcut {
            PlaybackShortcut::TogglePlayback => self.toggle_playback_pause_command(cx),
            PlaybackShortcut::ToggleFullscreen => {
                self.reset_fullscreen_controls();
                window.toggle_fullscreen();
                cx.notify();
            }
            PlaybackShortcut::Escape => {
                if self.close_episode_list(cx) {
                    return true;
                }
                if window.is_fullscreen() {
                    self.reset_fullscreen_controls();
                    window.toggle_fullscreen();
                    cx.notify();
                } else {
                    self.back_to_detail(window, cx);
                }
            }
            PlaybackShortcut::Back => {
                if self.close_episode_list(cx) || self.close_track_select(cx) {
                    self.schedule_fullscreen_controls_hide(cx);
                } else if self.presentation.active_overlay.take().is_some() {
                    cx.notify();
                } else {
                    self.back_to_detail(window, cx);
                }
            }
            PlaybackShortcut::ToggleControls => {
                self.presentation.fullscreen.controls_visible =
                    !self.presentation.fullscreen.controls_visible;
                if self.presentation.fullscreen.controls_visible {
                    self.schedule_fullscreen_controls_hide(cx);
                } else {
                    self.presentation
                        .presentation_timers
                        .cancel(PresentationTimer::Controls);
                }
                cx.notify();
            }
            PlaybackShortcut::SeekRelative(seconds) => {
                self.presentation.fullscreen.controls_visible = true;
                self.schedule_fullscreen_controls_hide(cx);
                self.seek_relative(f64::from(seconds), window, cx);
                cx.notify();
            }
            PlaybackShortcut::ToggleInfoOverlay => self.toggle_overlay(PlaybackOverlay::Info, cx),
            PlaybackShortcut::ToggleEpisodeList => self.toggle_episode_list_command(cx),
            PlaybackShortcut::NextSubtitleTrack => {
                self.cycle_playback_track(PlaybackTrackKind::Subtitle, false, window, cx);
            }
            PlaybackShortcut::PreviousSubtitleTrack => {
                self.cycle_playback_track(PlaybackTrackKind::Subtitle, true, window, cx);
            }
            PlaybackShortcut::ToggleSubtitleVisibility => self.toggle_subtitle_visibility(cx),
            PlaybackShortcut::CycleAudioTrack => {
                self.cycle_playback_track(PlaybackTrackKind::Audio, false, window, cx);
            }
            PlaybackShortcut::PreviousEpisode => {
                self.begin_queue_switch(QueueAction::Previous, false, window, cx);
            }
            PlaybackShortcut::NextEpisode => {
                self.begin_queue_switch(QueueAction::Next, false, window, cx);
            }
            PlaybackShortcut::RaiseSubtitle => {
                self.adjust_subtitle_vertical_offset_fraction(subtitle_vertical_adjust_step(), cx);
            }
            PlaybackShortcut::LowerSubtitle => {
                self.adjust_subtitle_vertical_offset_fraction(-subtitle_vertical_adjust_step(), cx);
            }
            PlaybackShortcut::DecreaseSubtitleScale => {
                self.adjust_subtitle_scale(-SUBTITLE_SCALE_STEP, cx);
            }
            PlaybackShortcut::IncreaseSubtitleScale => {
                self.adjust_subtitle_scale(SUBTITLE_SCALE_STEP, cx);
            }
            PlaybackShortcut::DecreaseVolume => {
                self.adjust_playback_volume(-PLAYBACK_VOLUME_STEP, cx);
            }
            PlaybackShortcut::IncreaseVolume => {
                self.adjust_playback_volume(PLAYBACK_VOLUME_STEP, cx);
            }
            PlaybackShortcut::ToggleMute => self.toggle_playback_mute(cx),
            PlaybackShortcut::ChangeRate(change) => self.change_playback_rate(change, cx),
        }
        true
    }
}

fn playback_shortcut_for_event(event: &KeyDownEvent) -> Option<PlaybackShortcut> {
    let keystroke = &event.keystroke;
    let modifiers = keystroke.modifiers;
    if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
        return None;
    }

    let key = if modifiers.shift {
        // Platforms may report either the typed symbol or the unshifted key.
        keystroke
            .key_char
            .as_deref()
            .or(match keystroke.key.as_str() {
                "[" => Some("{"),
                "]" => Some("}"),
                "f" | "F" => Some("F"),
                "g" | "G" => Some("G"),
                "j" | "J" => Some("J"),
                "3" => Some("#"),
                "," => Some("<"),
                "." => Some(">"),
                "/" | "*" | "{" | "}" | "#" | "<" | ">" => Some(keystroke.key.as_str()),
                _ => None,
            })?
    } else {
        &keystroke.key
    };
    let shortcut = playback_shortcut_for_key(key)?;
    let adjusts_volume_or_subtitle_scale = matches!(
        shortcut,
        PlaybackShortcut::DecreaseVolume
            | PlaybackShortcut::IncreaseVolume
            | PlaybackShortcut::DecreaseSubtitleScale
            | PlaybackShortcut::IncreaseSubtitleScale
    );
    let adjusts_rate = matches!(shortcut, PlaybackShortcut::ChangeRate(_));
    if modifiers.shift
        && !adjusts_volume_or_subtitle_scale
        && !(adjusts_rate && matches!(key, "[" | "]" | "{" | "}"))
        && !matches!(key, "J" | "#" | "<" | ">")
    {
        return None;
    }
    if event.is_held
        && !adjusts_volume_or_subtitle_scale
        && !matches!(
            shortcut,
            PlaybackShortcut::SeekRelative(_)
                | PlaybackShortcut::ChangeRate(
                    PlaybackRateChange::Decrease
                        | PlaybackRateChange::Increase
                        | PlaybackRateChange::Halve
                        | PlaybackRateChange::Double
                )
        )
    {
        return None;
    }
    Some(shortcut)
}

pub(super) fn playback_shortcut_for_key(key: &str) -> Option<PlaybackShortcut> {
    if key == " " || key.eq_ignore_ascii_case("space") {
        return Some(PlaybackShortcut::TogglePlayback);
    }

    if key.eq_ignore_ascii_case("p") {
        Some(PlaybackShortcut::TogglePlayback)
    } else if key == "f" {
        Some(PlaybackShortcut::ToggleFullscreen)
    } else if key == "F" {
        Some(PlaybackShortcut::DecreaseSubtitleScale)
    } else if key == "G" {
        Some(PlaybackShortcut::IncreaseSubtitleScale)
    } else if key.eq_ignore_ascii_case("escape") {
        Some(PlaybackShortcut::Escape)
    } else if key.eq_ignore_ascii_case("left") {
        Some(PlaybackShortcut::SeekRelative(-SEEK_STEP_SECONDS))
    } else if key.eq_ignore_ascii_case("right") {
        Some(PlaybackShortcut::SeekRelative(SEEK_STEP_SECONDS))
    } else if key.eq_ignore_ascii_case("up") {
        Some(PlaybackShortcut::SeekRelative(LONG_SEEK_STEP_SECONDS))
    } else if key.eq_ignore_ascii_case("down") {
        Some(PlaybackShortcut::SeekRelative(-LONG_SEEK_STEP_SECONDS))
    } else if key.eq_ignore_ascii_case("i") {
        Some(PlaybackShortcut::ToggleInfoOverlay)
    } else if key.eq_ignore_ascii_case("f8") {
        Some(PlaybackShortcut::ToggleEpisodeList)
    } else if key == "j" {
        Some(PlaybackShortcut::NextSubtitleTrack)
    } else if key == "J" {
        Some(PlaybackShortcut::PreviousSubtitleTrack)
    } else if key.eq_ignore_ascii_case("v") {
        Some(PlaybackShortcut::ToggleSubtitleVisibility)
    } else if key == "#" {
        Some(PlaybackShortcut::CycleAudioTrack)
    } else if key == "<" {
        Some(PlaybackShortcut::PreviousEpisode)
    } else if key == ">" || key.eq_ignore_ascii_case("enter") {
        Some(PlaybackShortcut::NextEpisode)
    } else if key.eq_ignore_ascii_case("r") {
        Some(PlaybackShortcut::RaiseSubtitle)
    } else if key.eq_ignore_ascii_case("t") {
        Some(PlaybackShortcut::LowerSubtitle)
    } else if matches!(key, "9" | "/")
        || key.eq_ignore_ascii_case("divide")
        || key.eq_ignore_ascii_case("kp_divide")
    {
        Some(PlaybackShortcut::DecreaseVolume)
    } else if matches!(key, "0" | "*")
        || key.eq_ignore_ascii_case("multiply")
        || key.eq_ignore_ascii_case("kp_multiply")
    {
        Some(PlaybackShortcut::IncreaseVolume)
    } else if key == "[" {
        Some(PlaybackShortcut::ChangeRate(PlaybackRateChange::Decrease))
    } else if key == "]" {
        Some(PlaybackShortcut::ChangeRate(PlaybackRateChange::Increase))
    } else if key == "{" {
        Some(PlaybackShortcut::ChangeRate(PlaybackRateChange::Halve))
    } else if key == "}" {
        Some(PlaybackShortcut::ChangeRate(PlaybackRateChange::Double))
    } else if key.eq_ignore_ascii_case("backspace") {
        Some(PlaybackShortcut::ChangeRate(PlaybackRateChange::Reset))
    } else if key.eq_ignore_ascii_case("m") {
        Some(PlaybackShortcut::ToggleMute)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shortcut_for_keystroke(key: &str, is_held: bool) -> Option<PlaybackShortcut> {
        playback_shortcut_for_event(&KeyDownEvent {
            keystroke: gpui::Keystroke::parse_with_os(key, gpui::OperatingSystem::Unknown).unwrap(),
            is_held,
            prefer_character_input: false,
        })
    }

    #[test]
    fn mpv_volume_shortcuts_support_the_number_row_and_keypad() {
        for key in ["9", "/", "divide", "KP_DIVIDE"] {
            assert_eq!(
                shortcut_for_keystroke(key, false),
                Some(PlaybackShortcut::DecreaseVolume),
                "{key}"
            );
        }
        for key in ["0", "*", "multiply", "KP_MULTIPLY"] {
            assert_eq!(
                shortcut_for_keystroke(key, false),
                Some(PlaybackShortcut::IncreaseVolume),
                "{key}"
            );
        }
        assert_eq!(
            shortcut_for_keystroke("m", false),
            Some(PlaybackShortcut::ToggleMute)
        );
    }

    #[test]
    fn mpv_speed_shortcuts_handle_symbols_shift_and_repeat() {
        use PlaybackRateChange::*;
        for (key, change) in [
            ("[", Decrease),
            ("]", Increase),
            ("{", Halve),
            ("}", Double),
            ("shift-[->{", Halve),
            ("shift-]->}", Double),
            ("shift-[", Halve),
            ("shift-]", Double),
            ("shift-{", Halve),
            ("shift-}", Double),
        ] {
            for held in [false, true] {
                assert_eq!(
                    shortcut_for_keystroke(key, held),
                    Some(PlaybackShortcut::ChangeRate(change)),
                    "{key}"
                );
            }
        }
        assert_eq!(
            shortcut_for_keystroke("backspace", false),
            Some(PlaybackShortcut::ChangeRate(Reset))
        );
        assert_eq!(shortcut_for_keystroke("backspace", true), None);
        assert_eq!(shortcut_for_keystroke("shift-backspace", false), None);
        assert_eq!(
            shortcut_for_keystroke("shift-backspace->backspace", false),
            None
        );
        for modifier in ["ctrl", "alt", "super", "fn"] {
            for key in ["[", "]", "{", "}", "backspace"] {
                assert_eq!(
                    shortcut_for_keystroke(&format!("{modifier}-{key}"), false),
                    None
                );
            }
        }
    }

    #[test]
    fn shifted_volume_shortcuts_match_the_typed_character() {
        for key in ["shift-8->*", "shift-*", "shift-0->0"] {
            assert_eq!(
                shortcut_for_keystroke(key, false),
                Some(PlaybackShortcut::IncreaseVolume),
                "{key}"
            );
        }
        for key in ["shift-9->9", "shift-7->/"] {
            assert_eq!(
                shortcut_for_keystroke(key, false),
                Some(PlaybackShortcut::DecreaseVolume),
                "{key}"
            );
        }
        for key in [
            "shift-9->(",
            "shift-0->)",
            "shift-/->?",
            "shift-m->M",
            "shift-9",
        ] {
            assert_eq!(shortcut_for_keystroke(key, false), None, "{key}");
        }
    }

    #[test]
    fn mpv_track_and_playlist_shortcuts_support_typed_and_shifted_keys() {
        for (keys, shortcut) in [
            (vec!["f8", "F8"], PlaybackShortcut::ToggleEpisodeList),
            (vec!["j"], PlaybackShortcut::NextSubtitleTrack),
            (
                vec!["J", "shift-j", "shift-j->J", "shift-J"],
                PlaybackShortcut::PreviousSubtitleTrack,
            ),
            (vec!["v"], PlaybackShortcut::ToggleSubtitleVisibility),
            (
                vec!["#", "shift-3", "shift-3->#", "shift-#"],
                PlaybackShortcut::CycleAudioTrack,
            ),
            (
                vec!["<", "shift-,", "shift-,-><", "shift-<"],
                PlaybackShortcut::PreviousEpisode,
            ),
            (
                vec![">", "shift-.", "shift-.->>", "shift->", "enter"],
                PlaybackShortcut::NextEpisode,
            ),
        ] {
            for key in keys {
                assert_eq!(shortcut_for_keystroke(key, false), Some(shortcut), "{key}");
                assert_eq!(shortcut_for_keystroke(key, true), None, "held {key}");
            }
        }
        for key in [
            ",",
            ".",
            "3",
            "shift-3->£",
            "shift-,->;",
            "shift-.->:",
            "shift-v->V",
            "shift-enter",
            "shift-enter->enter",
            "shift-f8",
            "shift-f8->f8",
        ] {
            assert_eq!(shortcut_for_keystroke(key, false), None, "{key}");
        }
    }

    #[test]
    fn mpv_subtitle_size_shortcuts_use_shifted_letters_and_repeat() {
        for (keys, shortcut) in [
            (
                ["F", "shift-f", "shift-f->F", "shift-F->F"],
                PlaybackShortcut::DecreaseSubtitleScale,
            ),
            (
                ["G", "shift-g", "shift-g->G", "shift-G->G"],
                PlaybackShortcut::IncreaseSubtitleScale,
            ),
        ] {
            for key in keys {
                assert_eq!(shortcut_for_keystroke(key, false), Some(shortcut), "{key}");
                assert_eq!(shortcut_for_keystroke(key, true), Some(shortcut), "{key}");
            }
        }
        assert_eq!(
            shortcut_for_keystroke("f", false),
            Some(PlaybackShortcut::ToggleFullscreen)
        );
        assert_eq!(shortcut_for_keystroke("g", false), None);
    }

    #[test]
    fn playback_shortcuts_ignore_control_alt_platform_and_function_modifiers() {
        for modifier in ["ctrl", "alt", "super", "fn"] {
            for key in [
                "9",
                "0",
                "/",
                "*",
                "m",
                "shift-8->*",
                "left",
                "right",
                "up",
                "down",
                "j",
                "shift-j->J",
                "shift-f->F",
                "shift-g->G",
                "v",
                "#",
                "shift-3->#",
                "<",
                ">",
                "enter",
                "f8",
            ] {
                let keystroke = format!("{modifier}-{key}");
                assert_eq!(
                    shortcut_for_keystroke(&keystroke, false),
                    None,
                    "{keystroke}"
                );
            }
        }
    }

    #[test]
    fn held_keys_repeat_volume_adjustment_and_seek_but_not_toggles() {
        for key in ["9", "0", "/", "*", "divide", "multiply", "shift-8->*"] {
            assert!(shortcut_for_keystroke(key, true).is_some(), "{key}");
        }
        for key in ["m", "space", "p", "f", "escape", "i", "r", "t"] {
            assert_eq!(shortcut_for_keystroke(key, true), None, "{key}");
        }
    }

    #[test]
    fn arrow_shortcuts_seek_with_mpv_intervals() {
        for (key, seconds) in [("left", -5), ("right", 5), ("up", 60), ("down", -60)] {
            for is_held in [false, true] {
                assert_eq!(
                    shortcut_for_keystroke(key, is_held),
                    Some(PlaybackShortcut::SeekRelative(seconds)),
                    "{key}: held={is_held}"
                );
            }
            assert_eq!(
                playback_shortcut_for_key(&key.to_uppercase()),
                Some(PlaybackShortcut::SeekRelative(seconds))
            );
            assert_eq!(shortcut_for_keystroke(&format!("shift-{key}"), false), None);
        }
    }

    #[test]
    fn playback_shortcut_keys_map_to_player_actions() {
        assert_eq!(
            playback_shortcut_for_key("space"),
            Some(PlaybackShortcut::TogglePlayback)
        );
        assert_eq!(
            playback_shortcut_for_key(" "),
            Some(PlaybackShortcut::TogglePlayback)
        );
        assert_eq!(
            playback_shortcut_for_key("p"),
            Some(PlaybackShortcut::TogglePlayback)
        );
        assert_eq!(
            playback_shortcut_for_key("f"),
            Some(PlaybackShortcut::ToggleFullscreen)
        );
        assert_eq!(
            playback_shortcut_for_key("escape"),
            Some(PlaybackShortcut::Escape)
        );
        assert_eq!(
            playback_shortcut_for_key("left"),
            Some(PlaybackShortcut::SeekRelative(-5))
        );
        assert_eq!(
            playback_shortcut_for_key("right"),
            Some(PlaybackShortcut::SeekRelative(5))
        );
        assert_eq!(
            playback_shortcut_for_key("i"),
            Some(PlaybackShortcut::ToggleInfoOverlay)
        );
        assert_eq!(
            playback_shortcut_for_key("r"),
            Some(PlaybackShortcut::RaiseSubtitle)
        );
        assert_eq!(
            playback_shortcut_for_key("t"),
            Some(PlaybackShortcut::LowerSubtitle)
        );
        assert_eq!(
            playback_shortcut_for_key("enter"),
            Some(PlaybackShortcut::NextEpisode)
        );
    }
}
