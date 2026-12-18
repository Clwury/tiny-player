#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    #[cfg(target_os = "macos")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--check-bundle")) {
        if let Err(error) = tiny_player::check_bundle() {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
        return;
    }
    tiny_player::run();
}
