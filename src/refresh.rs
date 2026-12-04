//! Refreshing quota data. The picker never probes in-process: it starts a detached
//! `ccs refresh --quiet` and watches the cache file. That way picking an account is instant,
//! and probes already in flight still finish (and fill the cache) after the picker exits.

use crate::{cache, fmt, probe, store};
use std::collections::HashSet;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

/// Probe stale accounts (all of them with `force`) and record the results. Without `force`,
/// accounts the cache already shows as used up are skipped until their reset time.
/// Returns the number of accounts probed, or None if another refresher is already running.
pub fn run(force: bool, mut progress: impl FnMut(usize, usize)) -> Result<Option<usize>, String> {
    let Some(_lock) = cache::try_lock() else { return Ok(None) };
    let accounts = store::load(&store::path()?)?;
    let now = fmt::now_secs();
    let snapshot = cache::load();

    let jobs: Vec<(usize, String)> = accounts
        .iter()
        .enumerate()
        .filter(|(_, a)| cache::needs_probe(cache::lookup(&snapshot, a), now, force))
        .map(|(i, a)| (i, a.token.clone()))
        .collect();
    let total = jobs.len();
    progress(0, total);
    let mut done = 0;
    probe::run_many(jobs, &cache::probe_cwd(), |i, outcome| {
        let _ = cache::update(|c| cache::record(c, &accounts[i], &outcome, fmt::now_secs()));
        done += 1;
        progress(done, total);
    });

    // Drop entries of accounts that no longer exist.
    let names: HashSet<&str> = accounts.iter().map(|a| a.account.as_str()).collect();
    if snapshot.keys().any(|k| !names.contains(k.as_str())) {
        let _ = cache::update(|c| c.retain(|k, _| names.contains(k.as_str())));
    }
    Ok(Some(total))
}

/// Start `ccs refresh --quiet` in its own session (no controlling terminal), so neither
/// closing the picker nor terminal job control can stop it or its `claude` children.
pub fn spawn_background(force: bool) -> Option<Child> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = Command::new(exe);
    cmd.args(["refresh", "--quiet"]);
    if force {
        cmd.arg("--force");
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: setsid(2) is async-signal-safe and touches no Rust state.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().ok()
}
