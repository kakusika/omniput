//! Manual verification command: virtual pointer & keyboard injection (`emit`).
//!
//! # What it does
//! 1. Connects [`WaylandEmitBackend`], creates persistent
//!    `zwlr_virtual_pointer_v1` and `zwp_virtual_keyboard_v1` devices, and
//!    mirrors the seat's `wl_keyboard::keymap`.
//! 2. Prints a visible 3-second countdown (`3... 2... 1...`) so you can focus
//!    a target window if using `--type`.
//! 3. Moves the pointer in a small 80x80 square via `Event::PointerMotion`,
//!    then injects four quarter-detent upward scroll steps (`+30` each ->
//!    smooth `axis` + `axis_discrete` on detent completion) and one downward
//!    detent (`-120`).
//! 4. If `--type` is passed explicitly, types the fixed word `"omniput"` into
//!    the currently focused window.
//! 5. Calls `release_all()` and exits.
//!
//! # Usage
//! - `cargo run -p omniput-backend-wayland --example wayland-emit`
//! - `cargo run -p omniput-backend-wayland --example wayland-emit -- --type`
//!
//! # How it stops
//! Runs its short fixed sequence (~2 s after the 3 s countdown), calls
//! `release_all()` unconditionally at completion or on any error, and exits
//! automatically.

#[cfg(target_os = "linux")]
mod linux {
    use std::process::ExitCode;
    use std::thread;
    use std::time::Duration;

    use omniput_backend::EmitBackend;
    use omniput_backend_wayland::WaylandEmitBackend;
    use omniput_proto::{Event, KeyCode, KeyState};

    const FIXED_WORD: &[KeyCode] = &[
        KeyCode::O,
        KeyCode::M,
        KeyCode::N,
        KeyCode::I,
        KeyCode::P,
        KeyCode::U,
        KeyCode::T,
    ];

    fn parse_type_flag() -> Result<bool, String> {
        let mut do_type = false;
        for arg in std::env::args().skip(1) {
            match arg.as_str() {
                "--type" => do_type = true,
                "--help" | "-h" => return Err("usage: emit [--type]".to_owned()),
                other => return Err(format!("unknown argument `{other}`")),
            }
        }
        Ok(do_type)
    }

    fn run_sequence(backend: &mut WaylandEmitBackend, do_type: bool) -> Result<(), String> {
        println!(
            "Seat keymap mirrored: {}. Starting in...",
            backend.has_mirrored_seat_keymap()
        );
        for n in (1..=3).rev() {
            println!("  {n}...");
            thread::sleep(Duration::from_secs(1));
        }

        println!("Moving pointer in a small 80x80 square...");
        let sides = [(10, 0), (0, 10), (-10, 0), (0, -10)];
        for (dx, dy) in sides {
            for _ in 0..8 {
                backend
                    .emit(Event::PointerMotion { dx, dy })
                    .map_err(|e| e.to_string())?;
                thread::sleep(Duration::from_millis(16));
            }
            thread::sleep(Duration::from_millis(80));
        }

        println!("Injecting 4x +30 fractional upward scrolls and 1x -120 downward detent...");
        for _ in 0..4 {
            backend
                .emit(Event::Scroll {
                    vertical: 30,
                    horizontal: 0,
                })
                .map_err(|e| e.to_string())?;
            thread::sleep(Duration::from_millis(60));
        }
        thread::sleep(Duration::from_millis(150));
        backend
            .emit(Event::Scroll {
                vertical: -120,
                horizontal: 0,
            })
            .map_err(|e| e.to_string())?;

        if do_type {
            println!("Typing fixed word into focused window (--type enabled)...");
            for &code in FIXED_WORD {
                backend
                    .emit(Event::Key {
                        code,
                        state: KeyState::Press,
                    })
                    .map_err(|e| e.to_string())?;
                thread::sleep(Duration::from_millis(20));
                backend
                    .emit(Event::Key {
                        code,
                        state: KeyState::Release,
                    })
                    .map_err(|e| e.to_string())?;
                thread::sleep(Duration::from_millis(20));
            }
        }

        Ok(())
    }

    pub fn run() -> ExitCode {
        let do_type = match parse_type_flag() {
            Ok(v) => v,
            Err(msg) => {
                eprintln!("{msg}");
                return ExitCode::FAILURE;
            }
        };

        let mut backend = match WaylandEmitBackend::connect() {
            Ok(b) => b,
            Err(err) => {
                eprintln!("failed to initialize Wayland emit backend: {err}");
                return ExitCode::FAILURE;
            }
        };

        let res = run_sequence(&mut backend, do_type);
        if let Err(rel_err) = backend.release_all() {
            eprintln!("warning: release_all failed: {rel_err}");
        }

        match res {
            Ok(()) => {
                println!("emit example complete (all keys/buttons released).");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("emit error: {err}");
                ExitCode::FAILURE
            }
        }
    }
}

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    {
        linux::run()
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("omniput-backend-wayland `emit` example only runs on Linux.");
        std::process::ExitCode::FAILURE
    }
}
