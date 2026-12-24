//! Manual verification command: edge-triggered Windows exclusive capture (`capture`).
//!
//! # What it does
//! 1. Monitors outer screen edges (default: all four edges, or `--edge
//!    <left|right|top|bottom>`) for up to 20 s without grabbing input.
//! 2. On edge hit, acquires an exclusive grab via
//!    [`omniput_backend::run_guarded`] (suppressing local input in
//!    `WH_KEYBOARD_LL`/`WH_MOUSE_LL`, reading unaccelerated relative mouse motion
//!    from Raw Input `WM_INPUT`, swallowing `WM_MOUSEMOVE` in `WH_MOUSE_LL`,
//!    and hiding the parked cursor in a 1×1 topmost layered tool window with
//!    `SetCursor(NULL)`).
//! 3. Prints **only event kinds and aggregate counts** (`key`, `button`,
//!    `motion`, `scroll`) — per `AGENTS.md`, key codes and key names are never
//!    logged.
//!
//! # Usage
//! - `cargo run -p omniput-backend-windows --example windows-capture`
//! - Optional flags: `--edge <left|right|top|bottom>` (repeatable)
//!
//! # How it stops
//! - **Hard 5-second timeout:** enforced directly on the capture thread via
//!   `run_guarded`'s `next_timeout` / `on_tick` deadline (requires no user
//!   input to fire), unconditionally dropping `GrabGuard` and releasing
//!   input suppression.
//! - **Emergency way home:** pressing `Esc` triggers `GuardVerdict::TriggerHome`
//!   in `RawGuard` before any downstream handler and releases immediately.
//! - **Any error or panic:** `GrabGuard` drops on unwind/return and releases
//!   everything cleanly.

#[cfg(target_os = "windows")]
mod windows {
    use std::ops::ControlFlow;
    use std::process::ExitCode;
    use std::time::{Duration, Instant};

    use omniput_backend::{
        Edge, EdgeGate, EdgeMonitor, ExitReason, GuardVerdict, RawGuard, run_guarded,
    };
    use omniput_backend_windows::{WindowsCaptureBackend, WindowsCaptureConfig};
    use omniput_proto::{Event, KeyCode, KeyState};

    const WAIT_EDGE_TIMEOUT: Duration = Duration::from_secs(20);
    const HARD_GRAB_TIMEOUT: Duration = Duration::from_secs(5);

    struct EscHomeGuard;

    impl RawGuard for EscHomeGuard {
        fn inspect_raw(&mut self, event: Event) -> GuardVerdict {
            if matches!(
                event,
                Event::Key {
                    code: KeyCode::ESC,
                    state: KeyState::Press,
                }
            ) {
                GuardVerdict::TriggerHome
            } else {
                GuardVerdict::Pass
            }
        }
    }

    #[derive(Default)]
    struct KindCounts {
        key: u64,
        button: u64,
        motion: u64,
        scroll: u64,
    }

    fn parse_edges() -> Result<Vec<Edge>, String> {
        let mut edges = Vec::new();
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
                "--help" | "-h" => {
                    return Err("usage: capture [--edge left|right|top|bottom]".to_owned());
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
        }
        if edges.is_empty() {
            edges = vec![Edge::Left, Edge::Right, Edge::Top, Edge::Bottom];
        }
        Ok(edges)
    }

    pub fn run() -> ExitCode {
        let edges = match parse_edges() {
            Ok(e) => e,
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
            eprintln!("failed to configure monitored edges: {err}");
            return ExitCode::FAILURE;
        }

        println!(
            "Waiting up to {}s for cursor to hit outer edge {:?}...",
            WAIT_EDGE_TIMEOUT.as_secs(),
            edges
        );

        let mut triggered = None;
        let wait_deadline = Instant::now() + WAIT_EDGE_TIMEOUT;
        while Instant::now() < wait_deadline {
            let remaining = wait_deadline.saturating_duration_since(Instant::now());
            match backend.dispatch_edges(Some(remaining), &mut |hit| {
                triggered = Some(hit);
                ControlFlow::Break(())
            }) {
                Ok(ControlFlow::Break(())) => break,
                Ok(ControlFlow::Continue(())) => {}
                Err(err) => {
                    eprintln!("edge wait error: {err}");
                    return ExitCode::FAILURE;
                }
            }
        }

        let Some(hit) = triggered else {
            println!("No edge entered within timeout; exiting without grabbing.");
            return ExitCode::SUCCESS;
        };

        println!(
            "Edge {:?} hit (pos={:.3}, output={}); grabbing for at most {}s (or press Esc)...",
            hit.edge,
            hit.x,
            hit.y,
            HARD_GRAB_TIMEOUT.as_secs()
        );

        let grab_deadline = Instant::now() + HARD_GRAB_TIMEOUT;
        let mut guard = EscHomeGuard;
        let mut counts = KindCounts::default();

        let reason = match run_guarded(
            &mut backend,
            &mut guard,
            |now| Some(grab_deadline.saturating_duration_since(now)),
            |now| {
                if now >= grab_deadline {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
            |ev| {
                // Log ONLY event kind and aggregate counts — never key or button codes.
                let kind = match ev {
                    Event::Key { .. } => {
                        counts.key += 1;
                        "key"
                    }
                    Event::Button { .. } => {
                        counts.button += 1;
                        "button"
                    }
                    Event::PointerMotion { .. } => {
                        counts.motion += 1;
                        "motion"
                    }
                    Event::Scroll { .. } => {
                        counts.scroll += 1;
                        "scroll"
                    }
                };
                let total = counts.key + counts.button + counts.motion + counts.scroll;
                println!(
                    "event kind={kind} (totals: key={}, button={}, motion={}, scroll={}, all={total})",
                    counts.key, counts.button, counts.motion, counts.scroll
                );

                if Instant::now() >= grab_deadline {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        ) {
            Ok(r) => r,
            Err(err) => {
                eprintln!("capture error (grab released): {err}");
                return ExitCode::FAILURE;
            }
        };

        println!(
            "Grab released (reason={:?}). Totals: key={}, button={}, motion={}, scroll={}",
            reason, counts.key, counts.button, counts.motion, counts.scroll
        );
        let _ = ExitReason::Stopped;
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
        eprintln!("omniput-backend-windows `capture` example only runs on Windows.");
        std::process::ExitCode::FAILURE
    }
}
