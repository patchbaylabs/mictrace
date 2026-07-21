//! Command-line flags for the `mictrace` binary. A hand-rolled loop beats
//! pulling in a parser crate for this small a surface (the workspace stays
//! light on dependencies per spec/01-architecture.md).

/// Options parsed from the command line, threaded into `MictraceApp`.
// `connect: Option<(String, u16)>` isn't `Copy` (unlike every previous
// field here), so this struct dropped `Copy` when that field was added
// (TODO M4.8) -- every existing call site already used `.clone()` or moved
// a fresh `CliOptions::default()`/`parse()` result, so this wasn't a
// breaking change to any caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOptions {
    /// Replay window length in seconds (spec/01 §memory budget: "the replay
    /// window length is configurable so smaller machines can trade duration
    /// for memory"). Defaults to the spec's standard 300 s window.
    pub replay_window_secs: u64,
    /// QUIC control-plane port a server-mode session binds (spec/03
    /// §"one UDP port"), TODO M4.2. Defaults to spec/03's standard port.
    pub network_port: u16,
    /// `--no-network` (TODO M4.2's "minimal" desktop wiring): skips
    /// starting the QUIC server entirely when a session starts — useful on
    /// a locked-down machine/network, or for isolating whether a bug is in
    /// networking at all.
    pub network_enabled: bool,
    /// `--connect=<host[:port]>` (TODO M4.8, spec/05 §5.1: "chosen at
    /// launch (or via `--server` / `--connect <host>`)"): CLI sugar for
    /// launching straight into **client mode** — `mictrace-desktop::app`
    /// starts a connection attempt to this address (port defaults to
    /// `mictrace_server::net::DEFAULT_PORT` if omitted, same as manual
    /// Connect-window entry) as soon as the app opens, instead of an
    /// operator having to open the Connect window and type it in. Parsed
    /// (not resolved — see `connect_window::parse_manual_target`'s own doc
    /// comment on why hostname resolution is deliberately left to the
    /// apply site, an I/O operation) here as plain `(host, port)` text;
    /// `app.rs`'s startup path does the actual DNS resolution and
    /// `ClientSession::connect` call. Conflicts with `--port`/
    /// `--no-network` (this flag implies client mode, which never starts a
    /// local QUIC server or capture session — spec/01's "same picture
    /// minus capture" — so a local server port/no-network choice is
    /// meaningless alongside it); combining them is a usage error rather
    /// than silently picking a precedence, so a technician who fat-fingers
    /// the command line finds out immediately.
    pub connect: Option<(String, u16)>,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            replay_window_secs: mictrace_engine::replay::REPLAY_SECONDS,
            network_port: mictrace_server::net::DEFAULT_PORT,
            network_enabled: true,
            connect: None,
        }
    }
}

pub const USAGE: &str = "usage: mictrace [--replay-seconds=N] [--port=N] [--no-network] \
[--connect=<host[:port]>] [--version]";

/// What `main` should do once the command line is parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Print the version string and exit, without starting the app.
    PrintVersion,
    Run(CliOptions),
}

/// Splits `--connect=`'s value into `(host, port)`: `host:port` uses the
/// given port; a bare `host` (no `:`) falls back to
/// `mictrace_server::net::DEFAULT_PORT` — spec/03's standard port, same
/// default the Connect window's manual-entry field documents (TODO M4.4).
/// Pure text splitting only, same "no DNS resolution here" scope as
/// `connect_window::parse_manual_target`'s own doc comment (`app.rs`'s
/// startup path resolves the hostname).
fn parse_connect_target(value: &str) -> Result<(String, u16), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("--connect requires a host[:port] value\n{USAGE}"));
    }
    match trimmed.rsplit_once(':') {
        Some((host, port_str)) if !host.is_empty() => {
            let port: u16 = port_str
                .parse()
                .map_err(|_| format!("invalid --connect port `{port_str}`\n{USAGE}"))?;
            if port == 0 {
                return Err(format!("--connect port must be nonzero\n{USAGE}"));
            }
            Ok((host.to_string(), port))
        }
        // No `:` at all (a bare host, e.g. `--connect=foh-server.local`) or
        // a leading `:` with an empty host (`--connect=:48620`, meaningless
        // — treated as "no host given" rather than silently accepted).
        _ if !trimmed.contains(':') => {
            Ok((trimmed.to_string(), mictrace_server::net::DEFAULT_PORT))
        }
        _ => Err(format!(
            "\"{trimmed}\" is missing a host before the ':'\n{USAGE}"
        )),
    }
}

/// Parses the arguments *after* the program name (`std::env::args().skip(1)`).
/// Unknown arguments — and a non-positive `--replay-seconds` — are an error,
/// not a warning: a tech who typos a flag before a show must find out at
/// launch, not after replay silently isn't the length they expected.
/// `--connect` conflicting with `--port`/`--no-network` (`CliOptions::
/// connect`'s own doc comment) is likewise a hard usage error rather than a
/// silently chosen precedence.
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
    let mut port_flag_given = false;
    let mut no_network_flag_given = false;
    for arg in args {
        if let Some(value) = arg.strip_prefix("--replay-seconds=") {
            let secs: u64 = value
                .parse()
                .map_err(|_| format!("invalid --replay-seconds value `{value}`\n{USAGE}"))?;
            if secs == 0 {
                return Err(format!("--replay-seconds must be nonzero\n{USAGE}"));
            }
            options.replay_window_secs = secs;
        } else if let Some(value) = arg.strip_prefix("--port=") {
            let port: u16 = value
                .parse()
                .map_err(|_| format!("invalid --port value `{value}`\n{USAGE}"))?;
            options.network_port = port;
            port_flag_given = true;
        } else if arg == "--no-network" {
            options.network_enabled = false;
            no_network_flag_given = true;
        } else if let Some(value) = arg.strip_prefix("--connect=") {
            options.connect = Some(parse_connect_target(value)?);
        } else {
            return Err(format!("unknown argument `{arg}`\n{USAGE}"));
        }
    }
    if options.connect.is_some() && (port_flag_given || no_network_flag_given) {
        return Err(format!(
            "--connect conflicts with --port/--no-network (client mode never starts a local \
             server, spec/01's \"same picture minus capture\")\n{USAGE}"
        ));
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
                replay_window_secs: 60,
                ..CliOptions::default()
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
    fn port_flag_overrides_the_default() {
        assert_eq!(
            parse(["--port=9999".to_string()]),
            Ok(Action::Run(CliOptions {
                network_port: 9999,
                ..CliOptions::default()
            }))
        );
    }

    #[test]
    fn port_rejects_out_of_range_and_garbage() {
        let err = parse(["--port=99999".to_string()]).unwrap_err();
        assert!(err.contains("invalid"), "got: {err}");
        let err = parse(["--port=nope".to_string()]).unwrap_err();
        assert!(err.contains("invalid"), "got: {err}");
    }

    #[test]
    fn no_network_flag_disables_networking() {
        assert_eq!(
            parse(["--no-network".to_string()]),
            Ok(Action::Run(CliOptions {
                network_enabled: false,
                ..CliOptions::default()
            }))
        );
    }

    #[test]
    fn unknown_arguments_error_with_usage() {
        let err = parse(["--replay-ram".to_string()]).unwrap_err();
        assert!(err.contains("--replay-ram"), "got: {err}");
        assert!(err.contains(USAGE), "got: {err}");
        // Positional junk is rejected too.
        assert!(parse(["show.mictrace".to_string()]).is_err());
    }

    #[test]
    fn connect_flag_with_explicit_port_parses_both_parts() {
        let Action::Run(options) = parse(["--connect=foh-server.local:9000".to_string()]).unwrap()
        else {
            panic!("expected Action::Run");
        };
        assert_eq!(
            options.connect,
            Some(("foh-server.local".to_string(), 9000))
        );
    }

    #[test]
    fn connect_flag_without_a_port_falls_back_to_the_spec_default() {
        let Action::Run(options) = parse(["--connect=192.168.1.50".to_string()]).unwrap() else {
            panic!("expected Action::Run");
        };
        assert_eq!(
            options.connect,
            Some((
                "192.168.1.50".to_string(),
                mictrace_server::net::DEFAULT_PORT
            ))
        );
        assert_eq!(mictrace_server::net::DEFAULT_PORT, 48620);
    }

    #[test]
    fn connect_flag_rejects_empty_missing_host_or_bad_port() {
        assert!(parse(["--connect=".to_string()]).is_err());
        let err = parse(["--connect=:9000".to_string()]).unwrap_err();
        assert!(err.contains("host"), "got: {err}");
        let err = parse(["--connect=host:not-a-port".to_string()]).unwrap_err();
        assert!(err.contains("invalid"), "got: {err}");
        let err = parse(["--connect=host:0".to_string()]).unwrap_err();
        assert!(err.contains("nonzero"), "got: {err}");
    }

    #[test]
    fn connect_flag_conflicts_with_port_and_no_network() {
        let err =
            parse(["--connect=host:9000".to_string(), "--port=1234".to_string()]).unwrap_err();
        assert!(err.contains("conflicts"), "got: {err}");

        let err = parse([
            "--connect=host:9000".to_string(),
            "--no-network".to_string(),
        ])
        .unwrap_err();
        assert!(err.contains("conflicts"), "got: {err}");

        // Order shouldn't matter -- the same conflict either way round.
        let err =
            parse(["--port=1234".to_string(), "--connect=host:9000".to_string()]).unwrap_err();
        assert!(err.contains("conflicts"), "got: {err}");
    }

    #[test]
    fn connect_flag_alone_does_not_conflict_with_defaults() {
        // `--connect` alone is fine -- the conflict is only with an
        // *explicit* `--port`/`--no-network`, not with their (unused,
        // client-mode-irrelevant) default values.
        assert!(parse(["--connect=host:9000".to_string()]).is_ok());
    }
}
