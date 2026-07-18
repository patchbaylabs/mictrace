//! System RAM query for the replay low-memory guard (spec/01 §memory
//! budget, spec/02 §2.3, M2.8): "warn when window length × channel count
//! exceeds available RAM." Isolated to this one module so the `sysinfo`
//! dependency's cost doesn't spread through the crate.

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

/// Bytes of RAM currently available for new allocations — not "total"; this
/// already accounts for what the OS and other processes are holding, which
/// is the number the guard actually cares about. `None` if the platform
/// report itself looks broken (zero total memory reported), since warning
/// off bad data would be worse than not warning at all.
pub fn available_bytes() -> Option<u64> {
    let mut system = System::new();
    system.refresh_memory();
    if system.total_memory() == 0 {
        return None;
    }
    Some(system.available_memory())
}

/// This process's own resident memory (RSS, in bytes) — the app's actual
/// footprint (UI + engine + everything else), as opposed to
/// `available_bytes`'s system-wide free-RAM query or the replay rings'
/// theoretical allocation size. Shown in Diagnostics alongside "Replay RAM"
/// so the operator can see the whole app's usage, not just the rings'.
/// `None` if the platform can't find this process (shouldn't happen in
/// practice; a query failure returns `None` rather than a misleading zero,
/// same convention as `available_bytes`).
pub fn process_ram_bytes() -> Option<u64> {
    let pid = Pid::from_u32(std::process::id());
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_memory(),
    );
    system.process(pid).map(|process| process.memory())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn available_bytes_reports_a_plausible_value_on_this_machine() {
        // Can't assert an exact figure (machine-dependent), but a real
        // report should never be implausibly tiny — this is a sanity check
        // that the query itself works, not a memory-budget assertion.
        let available = available_bytes().expect("this dev/CI machine reports total memory");
        assert!(
            available > 64 * 1024 * 1024,
            "available RAM reported as suspiciously low: {available} bytes"
        );
    }

    #[test]
    fn process_ram_bytes_finds_this_running_process() {
        // Can't assert an exact figure (test-harness-dependent), but this
        // process is definitely running and definitely holds more than a
        // trivial amount of RAM by the time the test harness gets here.
        let used = process_ram_bytes().expect("this process must find itself");
        assert!(
            used > 1024 * 1024,
            "this process's own RSS reported as suspiciously low: {used} bytes"
        );
    }
}
