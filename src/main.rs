mod app;
mod bus;
mod config;
mod edit;
mod fuse;
mod i18n;
mod listing;
mod loc;
mod ops;
mod perf;
mod smb;
mod text;
mod ui;
mod window;

use std::process::ExitCode;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use loc::Loc;

const USAGE: &str = "Usage: sokudir [DIRECTORY | FILE | smb://[USER@]HOST[/SHARE[/PATH]]]";

fn main() -> ExitCode {
    perf::start();
    let arg = std::env::args_os().nth(1);
    let here = Loc::Local(std::env::current_dir().unwrap_or_else(|_| loc::home()));
    let start = match arg.as_ref().map(|a| a.to_str()) {
        None => here,
        Some(Some("-h" | "--help")) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some(Some("-V" | "--version")) => {
            println!("sokudir {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some(Some(s)) if s.starts_with("file://") => Loc::from_uri(s).unwrap_or(here),
        Some(Some(s)) => Loc::parse(s, &here),
        // Not UTF-8, so it can only be a path.
        Some(None) => here.join(std::os::unix::ffi::OsStrExt::as_bytes(arg.unwrap().as_os_str())),
    };
    match run(start) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sokudir: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(start: Loc) -> Result<(), String> {
    let config = config::Config::load();
    let locale = i18n::locale();
    let fonts = {
        let (font, locale) = (config.font.clone(), locale.clone());
        std::thread::spawn(move || {
            let files = text::Fonts::find(&font, &locale);
            let _span = perf::span("fonts");
            let mut text = text::Text::new(files, &locale);
            text.set_size(config.font_size);
            text
        })
    };
    let display = {
        let _span = perf::span("connect");
        window::Display::connect()?
    };
    let (tx, rx) = bus::channel();
    let (dir, focus) = app::split_file(start);
    let app = app::App::new(&config, dir, focus, i18n::strings(), tx.clone());
    let text = fonts.join().map_err(|_| "cannot load fonts")?;
    let theme = if config.light { &ui::LIGHT } else { &ui::DARK };
    let app = window::Window::run(display, app, text, theme, config.font_size, tx, rx)?;

    // The window is gone, but copies run to their end and opened SMB files stay readable.
    while app.jobs.iter().any(|j| !j.finished.load(Relaxed)) {
        std::thread::sleep(Duration::from_millis(50));
    }
    app.mount.finish();
    Ok(())
}
