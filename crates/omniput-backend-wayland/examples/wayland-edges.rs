//! Manual verification command: edge strip detection (`edges`).
//!
//! # What it does
//! Connects to the active Wayland compositor, places visible 1-pixel amber
//! `zwlr_layer_surface_v1` strips along the outer edges of connected outputs,
//! and prints each `EdgeHit` (`edge`, desktop position) when
//! the pointer enters a strip. This example **never** calls
//! `CaptureBackend::grab` and never grabs keyboard or pointer input.
//!
//! # Usage
//! - `cargo run -p omniput-backend-wayland --example wayland-edges`
//! - Optional flags: `--edge <left|right|top|bottom>` (repeatable), `--seconds <N>` (default `20`)
//!
//! # How it stops
//! Stops automatically after `--seconds` (default 20 s), or immediately if you
//! press `Ctrl+C` in the terminal (since input is never grabbed).

#[cfg(target_os = "linux")]
mod linux {
    use std::ops::ControlFlow;
    use std::process::ExitCode;
    use std::time::{Duration, Instant};

    use omniput_backend::{Edge, EdgeGate, EdgeMonitor};
    use omniput_backend_wayland::{StripAppearance, WaylandCaptureBackend, WaylandCaptureConfig};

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

        let config = WaylandCaptureConfig {
            strip_appearance: StripAppearance::VISIBLE_AMBER,
        };

        let mut backend = match WaylandCaptureBackend::connect(config) {
            Ok(b) => b,
            Err(err) => {
                eprintln!("failed to initialize Wayland capture backend: {err}");
                return ExitCode::FAILURE;
            }
        };

        println!("Connected outputs:");
        for out in backend.outputs() {
            println!(
                "  id={} name={:?} geometry={}x{}+{}+{}",
                out.id, out.name, out.width, out.height, out.x, out.y
            );
        }

        let gates: Vec<EdgeGate> = backend
            .outputs()
            .iter()
            .flat_map(|display| {
                edges
                    .iter()
                    .map(|&edge| EdgeGate::whole(display.rect(), edge))
            })
            .collect();
        if let Err(err) = backend.set_gates(&gates) {
            eprintln!("failed to configure edge strips: {err}");
            return ExitCode::FAILURE;
        }

        println!(
            "Monitoring edges {:?} (visible 1px strips, no grab) for {seconds}s. Move pointer to a screen edge...",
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
    #[cfg(target_os = "linux")]
    {
        linux::run()
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("omniput-backend-wayland `edges` example only runs on Linux.");
        std::process::ExitCode::FAILURE
    }
}
