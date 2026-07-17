//! Command-line flags for the `mictrace` binary. Deliberately tiny — one
//! flag exists today, so a hand-rolled loop beats pulling in a parser crate
//! (the workspace stays light on dependencies per spec/01-architecture.md).

/// Options parsed from the command line, threaded into `MictraceApp`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CliOptions {
    /// `--replay-ram` (spec/01-architecture.md §memory budget): keep every
    /// replay ring in RAM instead of mmap'd files — for machines with
    /// ≥ 16 GB free where zero disk wear on a show-critical SSD matters
    /// more than the ~3.7 GB of memory at 128 channels.
    pub replay_ram: bool,
}

pub const USAGE: &str = "usage: mictrace [--replay-ram]";

/// Parses the arguments *after* the program name (`std::env::args().skip(1)`).
/// Unknown arguments are an error, not a warning — a tech who typos
/// `--replay-rma` before a show must find out at launch, not after a crash
/// wore through the SSD they meant to spare.
pub fn parse<I>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = String>,
{
    let mut options = CliOptions::default();
    for arg in args {
        match arg.as_str() {
            "--replay-ram" => options.replay_ram = true,
            other => return Err(format!("unknown argument `{other}`\n{USAGE}")),
        }
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_args_means_disk_backed_replay() {
        assert_eq!(parse([]), Ok(CliOptions { replay_ram: false }));
    }

    #[test]
    fn replay_ram_flag_is_recognized() {
        assert_eq!(
            parse(["--replay-ram".to_string()]),
            Ok(CliOptions { replay_ram: true })
        );
        // Repeating the flag is harmless, like every idempotent boolean flag.
        assert_eq!(
            parse(["--replay-ram".to_string(), "--replay-ram".to_string()]),
            Ok(CliOptions { replay_ram: true })
        );
    }

    #[test]
    fn unknown_arguments_error_with_usage() {
        let err = parse(["--replay-rma".to_string()]).unwrap_err();
        assert!(err.contains("--replay-rma"), "got: {err}");
        assert!(err.contains(USAGE), "got: {err}");
        // Positional junk is rejected too.
        assert!(parse(["show.mictrace".to_string()]).is_err());
    }
}
