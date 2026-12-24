#![allow(clippy::type_complexity)]
#[macro_use]
mod i18n;
mod application;
mod canvas_geom;
mod config;
mod export_queue;
mod google;
mod immich;
mod prefs;
mod window;

use application::Application;

fn main() -> glib::ExitCode {
    Application::run()
}
