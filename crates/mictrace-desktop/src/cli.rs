//! Command-line flags for the `mictrace` binary. No flags exist today (a
//! hand-rolled loop beats pulling in a parser crate the moment one is
//! needed — the workspace stays light on dependencies per
//! spec/01-architecture.md).

/// Options parsed from the command line, threaded into `MictraceApp`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CliOptions {}

pub const USAGE: &str = "usage: mictrace";

/// Parses the arguments *after* the program name (`std::env::args().skip(1)`).
/// Unknown arguments are an error, not a warning.
pub fn parse<I>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = String>,
{
    match args.into_iter().next() {
        Some(arg) => Err(format!("unknown argument `{arg}`\n{USAGE}")),
        None => Ok(CliOptions::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_args_parses_to_defaults() {
        assert_eq!(parse([]), Ok(CliOptions::default()));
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
