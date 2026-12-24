//! Manual verification command: Windows outer-edge detection (`edges`).
//!
//! # What it does
//! Initializes [`WindowsCaptureBackend`] (`WH_MOUSE_LL`, `WH_KEYBOARD_LL`, and
//! Raw Input on its dedicated Win32 message-loop thread), prints detected
//! physical monitor rectangles, and prints each [`EdgeHit`] (`edge`,
//! desktop position) when the cursor enters a monitored outer
//! desktop perimeter edge. This example **never** calls `CaptureBackend::grab`
//! and never grabs or suppresses keyboard or pointer input.
//!
//! # Usage
//! - `cargo run -p omniput-backend-windows --example windows-edges`
//! - Optional flags: `--edge <left|right|top|bottom>` (repeatable), `--seconds <N>` (default `20`)
//!
//! # How it stops
//! Stops automatically after `--seconds` (default 20 s), or immediately if you
//! press `Ctrl+C` in the console (since input is never grabbed).

#[cfg(target_os = "windows")]
mod windows {
    use std::ops::ControlFlow;
    use std::process::ExitCode;
    use std::time::{Duration, Instant};

    use omniput_backend::{Edge, EdgeGate, EdgeMonitor};
    use omniput_backend_windows::{WindowsCaptureBackend, WindowsCaptureConfig};

    fn parse_args() -> Result<(Vec<Edge>, u64), String> {
        let mut edges = Vec::new();
        let mut seconds = 20u64;
        let mut args = std::env::args().skip(1);

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--edge" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--edge requires <left|right|top|bottom>".to_owned())?;
                    let edge = match val.to_ascii_lowercase().as_str() {
                        "left" => Edge::Left,
                        "right" => Edge::Right,
                        "top" => Edge::Top,
                        "bottom" => Edge::Bottom,
                        other => return Err(format!("unknown edge `{other}`")),
                    };
                    edges.push(edge);
                }
                "--seconds" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "--seconds requires an integer".to_owned())?;
                    seconds = val
                        .parse()
                        .map_err(|_| format!("invalid --seconds value `{val}`"))?;
                }
                "--help" | "-h" => {
                    return Err(
                        "usage: edges [--edge left|right|top|bottom] [--seconds N]".to_owned()
                    );
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
        }

        if edges.is_empty() {
            edges = vec![Edge::Left, Edge::Right, Edge::Top, Edge::Bottom];
        }
        Ok((edges, seconds))
    }

    pub fn run() -> ExitCode {
        let (edges, seconds) = match parse_args() {
            Ok(parsed) => parsed,
            Err(msg) => {
                eprintln!("{msg}");
                return ExitCode::FAILURE;
            }
        };

        let mut backend = match WindowsCaptureBackend::connect(WindowsCaptureConfig::default()) {
            Ok(b) => b,
            Err(err) => {
                eprintln!("failed to initialize Windows capture backend: {err}");
                return ExitCode::FAILURE;
            }
        };

        println!("Detected monitors:");
        for m in backend.monitors() {
            println!(
                "  id={} primary={} rect={}x{}+{}+{}",
                m.id,
                m.is_primary,
                m.width(),
                m.height(),
                m.left,
                m.top
            );
        }

        let gates: Vec<EdgeGate> = backend
            .monitors()
            .iter()
            .flat_map(|display| {
                edges
                    .iter()
                    .map(|&edge| EdgeGate::whole(display.rect(), edge))
            })
            .collect();
        if let Err(err) = backend.set_gates(&gates) {
            eprintln!("failed to set monitored edges: {err}");
            return ExitCode::FAILURE;
        }

        println!(
            "Monitoring outer edges {:?} (no grab) for {seconds}s. Move cursor to an outer screen edge...",
            edges
        );

        let deadline = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if let Err(err) = backend.dispatch_edges(Some(remaining), &mut |hit| {
                println!("EDGE ENTER: edge={:?} at ({}, {})", hit.edge, hit.x, hit.y);
                ControlFlow::Continue(())
            }) {
                eprintln!("edge monitoring error: {err}");
                return ExitCode::FAILURE;
            }
        }

        println!("edges example finished.");
        ExitCode::SUCCESS
    }
}

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "windows")]
    {
        windows::run()
    }
    #[cfg(not(target_os = "windows"))]
    {
        eprintln!("omniput-backend-windows `edges` example only runs on Windows.");
        std::process::ExitCode::FAILURE
    }
}
