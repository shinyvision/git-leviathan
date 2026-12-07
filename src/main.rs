#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod app;
mod assets;
mod config;
mod core;
mod executor;
mod message;
mod perf;
pub mod plugin;
mod screens;
mod services;
mod style;
mod theme;
mod toast;
mod utils;
mod view_model;
mod widgets;
mod work;

const JETBRAINS_MONO_REG: &[u8] = include_bytes!("assets/fonts/JetBrainsMono-Regular.ttf");
const JETBRAINS_MONO_BOLD: &[u8] = include_bytes!("assets/fonts/JetBrainsMono-Bold.ttf");
const APP_ICON_PNG: &[u8] = include_bytes!("../packaging/icons/git-leviathan.png");

use app::App;

fn main() -> iced::Result {
    configure_wgpu_backend();
    unsafe { services::git_detect::configure_libgit2() };

    iced::application(App::new, App::update, App::view)
        .settings(graphics_settings())
        .title(|_: &App| "Git Leviathan".to_string())
        .subscription(App::subscription)
        .theme(App::theme)
        .executor::<executor::BoundedTokioExecutor>()
        .antialiasing(true)
        .font(JETBRAINS_MONO_REG)
        .font(JETBRAINS_MONO_BOLD)
        .window(iced::window::Settings {
            size: iced::Size::new(1400.0, 900.0),
            min_size: Some(iced::Size::new(900.0, 600.0)),
            icon: iced::window::icon::from_file_data(APP_ICON_PNG, None).ok(),
            platform_specific: platform_specific(),
            exit_on_close_request: false,
            ..Default::default()
        })
        .run()
}

fn graphics_settings() -> iced::Settings {
    let settings = iced::Settings::default();
    #[cfg(target_os = "linux")]
    {
        let wayland = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
            .iter()
            .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()));
        if wayland
            && std::fs::read_to_string("/sys/module/nvidia/version")
                .is_ok_and(|version| nvidia_fifo_timing_bug(&version))
        {
            // After idle, NVIDIA can schedule FIFO frames far into the future.
            // AutoNoVsync negotiates a supported mode; iced still honors ICED_PRESENT_MODE.
            return iced::Settings {
                vsync: false,
                ..settings
            };
        }
    }
    settings
}

#[cfg(target_os = "linux")]
fn nvidia_fifo_timing_bug(version: &str) -> bool {
    // Reported on the 615 and 620 branches, fixed in 620.85.02.
    // https://forums.developer.nvidia.com/t/386504
    let mut parts = version.trim().split('.').map(str::parse::<u32>);
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(Ok(615)), Some(Ok(_)), Some(Ok(_)), None) => true,
        (Some(Ok(620)), Some(Ok(minor)), Some(Ok(patch)), None) => (minor, patch) < (85, 2),
        _ => false,
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn fifo_workaround_matches_affected_driver_versions() {
    for version in ["615.78.08", "620.73.04\n", "620.85.01"] {
        assert!(nvidia_fifo_timing_bug(version), "{version}");
    }
    for version in ["595.104.02", "620.85.02", "620.100.01", "625.10.01", ""] {
        assert!(!nvidia_fifo_timing_bug(version), "{version}");
    }
}

#[cfg(target_os = "linux")]
fn platform_specific() -> iced::window::settings::PlatformSpecific {
    iced::window::settings::PlatformSpecific {
        application_id: "git-leviathan".to_string(),
        ..Default::default()
    }
}

#[cfg(not(target_os = "linux"))]
fn platform_specific() -> iced::window::settings::PlatformSpecific {
    iced::window::settings::PlatformSpecific::default()
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn configure_wgpu_backend() {
    if std::env::var_os("WGPU_BACKEND").is_none() {
        std::env::set_var("WGPU_BACKEND", "vulkan");
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
fn configure_wgpu_backend() {}
