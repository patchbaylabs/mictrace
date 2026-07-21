//! Command-line flags for the `mictrace` binary. A hand-rolled loop beats
//! pulling in a parser crate for this small a surface (the workspace stays
//! light on dependencies per spec/01-architecture.md).

/// Options parsed from the command line, threaded into `MictraceApp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CliOptions {
    /// Replay window length in seconds (spec/01 §memory budget: "the replay
    /// window length is configurable so smaller machines can trade duration
    /// for memory"). Defaults to the spec's standard 300 s window.
    pub replay_window_secs: u64,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            replay_window_secs: mictrace_engine::replay::REPLAY_SECONDS,
        }
    }
}

pub const USAGE: &str = "usage: mictrace [--replay-seconds=N] [--version]";

/// What `main` should do once the command line is parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Print the version string and exit, without starting the app.
    PrintVersion,
    Run(CliOptions),
}

/// Parses the arguments *after* the program name (`std::env::args().skip(1)`).
/// Unknown arguments — and a non-positive `--replay-seconds` — are an error,
/// not a warning: a tech who typos a flag before a show must find out at
/// launch, not after replay silently isn't the length they expected.
///
/// `--version`/`-V` short-circuits before that validation — combined with
/// garbage elsewhere on the line, it still just prints the version, the same
/// way most CLIs treat it.
pub fn parse<I>(args: I) -> Result<Action, String>
where
    I: IntoIterator<Item = String>,
{
    let args: Vec<String> = args.into_iter().collect();
    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        return Ok(Action::PrintVersion);
    }

    let mut options = CliOptions::default();
    for arg in args {
        if let Some(value) = arg.strip_prefix("--replay-seconds=") {
            let secs: u64 = value
                .parse()
                .map_err(|_| format!("invalid --replay-seconds value `{value}`\n{USAGE}"))?;
            if secs == 0 {
                return Err(format!("--replay-seconds must be nonzero\n{USAGE}"));
            }
            options.replay_window_secs = secs;
        } else {
            return Err(format!("unknown argument `{arg}`\n{USAGE}"));
        }
    }
    Ok(Action::Run(options))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_args_parses_to_defaults() {
        assert_eq!(parse([]), Ok(Action::Run(CliOptions::default())));
        assert_eq!(
            CliOptions::default().replay_window_secs,
            mictrace_engine::replay::REPLAY_SECONDS
        );
    }

    #[test]
    fn replay_seconds_flag_overrides_the_default() {
        assert_eq!(
            parse(["--replay-seconds=60".to_string()]),
            Ok(Action::Run(CliOptions {
                replay_window_secs: 60
            }))
        );
    }

    #[test]
    fn version_flag_short_circuits() {
        assert_eq!(parse(["--version".to_string()]), Ok(Action::PrintVersion));
        assert_eq!(parse(["-V".to_string()]), Ok(Action::PrintVersion));
        // Even alongside other (otherwise-invalid) arguments.
        assert_eq!(
            parse(["--replay-ram".to_string(), "--version".to_string()]),
            Ok(Action::PrintVersion)
        );
    }

    #[test]
    fn replay_seconds_rejects_zero_and_garbage() {
        let err = parse(["--replay-seconds=0".to_string()]).unwrap_err();
        assert!(err.contains("nonzero"), "got: {err}");
        let err = parse(["--replay-seconds=nope".to_string()]).unwrap_err();
        assert!(err.contains("invalid"), "got: {err}");
    }

    #[test]
    fn unknown_arguments_error_with_usage() {
        let err = parse(["--replay-ram".to_string()]).unwrap_err();
        assert!(err.contains("--replay-ram"), "got: {err}");
        assert!(err.contains(USAGE), "got: {err}");
        // Positional junk is rejected too.
        assert!(parse(["show.mictrace".to_string()]).is_err());
    }
}
