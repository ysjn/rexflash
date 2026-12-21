//! rexflash: capture the text of a Rex pane, show it with labels, then copy, paste or open what you pick.
//!
//! Usage: rexflash <hint|flash> --session S --block B [--cwd DIR] [--config JSON]
//!
//! The pane is captured once and shown in this terminal. The pane itself is never drawn on.

mod actions;
mod app;
mod config;
mod flash;
mod hints;
mod input;
mod open;
mod patterns;
mod render;
mod rex;
mod screen;

use app::{LaunchOpts, Mode};
use config::Config;
use rex::Target;

const USAGE: &str = "usage: rexflash <hint|flash> --session S --block B [--cwd DIR] [--config JSON]";

struct Args {
    mode: Mode,
    target: Target,
    cwd: Option<String>,
    /// JSON text, parsed when the overlay starts so that a bad config shows in the overlay.
    config: Option<String>,
    launch: LaunchOpts,
}

fn parse_args_from(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mode = match args.next().as_deref() {
        Some("hint") => Mode::Hint,
        Some("flash") => Mode::Flash,
        _ => return Err(USAGE.into()),
    };
    let (mut session, mut block, mut cwd, mut config) = (None, None, None, None);
    let mut launch = LaunchOpts::default();
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--capture-live" => {
                launch.capture_live = true;
                continue;
            }
            "--no-history" => {
                launch.no_history = true;
                continue;
            }
            _ => {}
        }
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--session" => session = Some(value),
            "--block" => block = Some(value),
            "--cwd" => cwd = Some(value),
            "--config" => config = Some(value),
            "--cols" => {
                let n = value.parse::<usize>().ok().filter(|&n| n > 0).ok_or("--cols must be a positive integer")?;
                launch.cols = Some(n);
            }
            "--rows" => {
                let n = value.parse::<usize>().ok().filter(|&n| n > 0).ok_or("--rows must be a positive integer")?;
                launch.rows = Some(n);
            }
            "--capture-file" => launch.capture_file = Some(value),
            _ => return Err(format!("unknown option {flag}\n{USAGE}")),
        }
    }
    Ok(Args {
        mode,
        target: Target {
            session: session.ok_or("--session is required")?,
            block: block.ok_or("--block is required")?,
        },
        cwd,
        config,
        launch,
    })
}

fn parse_args() -> Result<Args, String> {
    parse_args_from(std::env::args().skip(1))
}

/// A failure shows in the overlay until a key is pressed; otherwise Rex would close it at once.
fn show_error(message: &str) {
    eprintln!("rexflash: {message}\n\npress any key");
    if crossterm::terminal::enable_raw_mode().is_ok() {
        let _ = crossterm::event::read();
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            show_error(&e);
            std::process::exit(2);
        }
    };
    let result = match Config::from_optional_json(args.config.as_deref()) {
        Ok(config) => app::run(args.mode, &args.target, &config, args.cwd.as_deref(), &args.launch),
        Err(e) => {
            if let Some(path) = args.launch.capture_file.as_deref() {
                let _ = std::fs::remove_file(path);
            }
            Err(e)
        }
    };
    if let Err(e) = &result {
        show_error(e);
    }
    match &result {
        Ok(Some(editor)) => editor.focus(),
        _ => args.target.focus(),
    }
    std::process::exit(i32::from(result.is_err()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, String> {
        parse_args_from(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses_prefetch_and_history_flags() {
        let parsed = parse(&[
            "hint", "--session", "s1", "--block", "b1", "--cwd", "/tmp",
            "--cols", "122", "--rows", "76", "--capture-file", "/tmp/cap.vt",
            "--capture-live", "--no-history",
        ]).unwrap();
        assert_eq!(parsed.target.session, "s1");
        assert_eq!(parsed.target.block, "b1");
        assert_eq!(parsed.cwd.as_deref(), Some("/tmp"));
        assert_eq!(parsed.launch.cols, Some(122));
        assert_eq!(parsed.launch.rows, Some(76));
        assert_eq!(parsed.launch.capture_file.as_deref(), Some("/tmp/cap.vt"));
        assert!(parsed.launch.capture_live);
        assert!(parsed.launch.no_history);
    }

    #[test]
    fn rejects_invalid_cols_and_rows() {
        for bad in [
            &["hint", "--session", "s", "--block", "b", "--cols", "0"][..],
            &["hint", "--session", "s", "--block", "b", "--rows", "abc"][..],
            &["flash", "--session", "s", "--block", "b", "--cols"][..],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
