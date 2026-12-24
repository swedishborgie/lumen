//! Deterministic Wayland fixture for lumen e2e input tests.
//!
//! Renders a 4×3 grid of distinctly-colored cells. Listens to pointer and
//! keyboard events on its own surface; when an event arrives it inverts the
//! corresponding cell and paints a banner describing the last event, so the
//! test can assert on exact pixel regions after injecting input via lumen's
//! WebRTC data channel.

mod events;
mod renderer;
mod wayland_app;

use std::process::ExitCode;

fn main() -> ExitCode {
    // Parse optional args: --width N --height N --events PATH (defaults 1920x1080).
    let mut width = 1920u32;
    let mut height = 1080u32;
    let mut events_path = std::path::PathBuf::from("/tmp/lumen-e2e-fixture-events.jsonl");
    let mut timer_mode = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--timer" => {
                timer_mode = true;
            }
            "--width" => {
                if let Some(v) = args.next() {
                    width = v.parse().unwrap_or(1920);
                }
            }
            "--height" => {
                if let Some(v) = args.next() {
                    height = v.parse().unwrap_or(1080);
                }
            }
            "--events" => {
                if let Some(v) = args.next() {
                    events_path = std::path::PathBuf::from(v);
                }
            }
            other => {
                eprintln!("unknown arg: {other}");
                return ExitCode::FAILURE;
            }
        }
    }

    match wayland_app::run(width, height, &events_path, timer_mode) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fixture error: {e}");
            ExitCode::FAILURE
        }
    }
}
