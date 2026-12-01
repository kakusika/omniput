//! `omniput`: command-line interface for omniput.
//!
//! In P2, only `omniput config check <files...>` is implemented. Other
//! subcommands (daemon, pairing, status, layout) arrive in later phases.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "omniput",
    version,
    about = "Share keyboard, mouse, and sound across PCs"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Configuration tools.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Validate `.ctmt` configuration files without applying them.
    Check {
        /// Paths to `.ctmt` configuration files to validate.
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
    },
}

fn check_files(files: &[PathBuf], out: &mut dyn Write, err_out: &mut dyn Write) -> bool {
    let mut all_ok = true;
    for path in files {
        match fs::read_to_string(path) {
            Ok(src) => match omniput_config::check_str(Some(path), &src) {
                Ok(ruleset) => {
                    let _ = writeln!(
                        out,
                        "{}: ok ({} rule(s))",
                        path.display(),
                        ruleset.rules.len()
                    );
                }
                Err(err) => {
                    all_ok = false;
                    let _ = writeln!(err_out, "{err}");
                }
            },
            Err(io_err) => {
                all_ok = false;
                let _ = writeln!(err_out, "{}: {io_err}", path.display());
            }
        }
    }
    all_ok
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Config {
            command: ConfigCommand::Check { files },
        } => {
            let mut stdout = std::io::stdout().lock();
            let mut stderr = std::io::stderr().lock();
            if check_files(&files, &mut stdout, &mut stderr) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(suffix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("omniput-test-{nanos}-{suffix}.ctmt"))
    }

    #[test]
    fn cli_parses_config_check_files() {
        let cli = Cli::try_parse_from(["omniput", "config", "check", "a.ctmt", "b.ctmt"]).unwrap();
        let Command::Config {
            command: ConfigCommand::Check { files },
        } = cli.command;
        assert_eq!(
            files,
            vec![PathBuf::from("a.ctmt"), PathBuf::from("b.ctmt")]
        );
    }

    #[test]
    fn cli_requires_at_least_one_file() {
        assert!(Cli::try_parse_from(["omniput", "config", "check"]).is_err());
    }

    #[test]
    fn check_files_validates_valid_and_invalid_files_with_locations() {
        let valid_path = unique_temp_path("valid");
        let bad_syntax_path = unique_temp_path("bad-syntax");

        fs::write(
            &valid_path,
            "caps:\n  (when: (app: \"*\"), do: (remap: (CapsLock, Esc)))\n",
        )
        .unwrap();
        fs::write(&bad_syntax_path, "caps: (\n  when: \"unterminated\n)\n").unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();

        assert!(check_files(
            std::slice::from_ref(&valid_path),
            &mut out,
            &mut err
        ));
        assert!(String::from_utf8(out).unwrap().contains("ok (1 rule(s))"));
        assert!(err.is_empty());

        let mut out = Vec::new();
        let mut err = Vec::new();
        assert!(!check_files(
            std::slice::from_ref(&bad_syntax_path),
            &mut out,
            &mut err
        ));
        let err_str = String::from_utf8(err).unwrap();
        assert!(
            err_str.contains(&format!("{}:2:", bad_syntax_path.display())),
            "expected file:line location in `{err_str}`"
        );

        let _ = fs::remove_file(&valid_path);
        let _ = fs::remove_file(&bad_syntax_path);
    }
}
