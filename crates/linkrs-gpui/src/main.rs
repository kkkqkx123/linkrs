mod app;
mod components;
mod connection;
mod design_tokens;
mod error_report;
mod format;
mod i18n;
mod metrics;
mod runtime;
mod services;
mod settings;
mod state;
mod syntax;
mod theme;
mod tray;
mod ui_conventions;
mod views;

fn main() {
    env_logger::builder()
        .filter_level(log::LevelFilter::Info)
        .parse_default_env()
        .init();

    let settings = settings::Settings::load();
    app::run(settings);
}
