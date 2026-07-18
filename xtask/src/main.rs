mod calibrate;
mod fixture;
mod fixture_gen;
mod fixtures_lock;
mod label_track;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    let result = match args.first().map(String::as_str) {
        Some("fixture") => fixture::run(&args[1..]),
        Some("calibrate") => calibrate::run(&args[1..]),
        Some("fixture-gen") => fixture_gen::run(&args[1..]),
        _ => {
            print_usage();
            Ok(())
        }
    };

    if let Err(err) = result {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn print_usage() {
    println!(
        "usage: cargo xtask <command>\n\
         \n\
         commands:\n\
         \x20 fixture sync                 fetch fixtures.lock's pinned revision into .fixtures/\n\
         \x20 fixture new <class> <slug> [--labels <path>] [--wav <path>] [--mic <str>]\n\
         \x20                            [--method <str>] [--chain <str>] [--rate <hz>]\n\
         \x20                            [--source bench|contributed] [--license <str>]\n\
         \x20                            scaffold a new fixture, converting an external\n\
         \x20                            label-track export into fixture.json regions\n\
         \x20 fixture import <file>        import a *.mtfixture bundle (stub)\n\
         \x20 fixture-gen                  synthesize fixtures at test time (stub)\n\
         \x20 calibrate                    sweep + generate scp_defaults.rs (stub)"
    );
}
