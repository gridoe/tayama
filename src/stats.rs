//! Process-level RSS/CPU sampling straight from /proc, so the numbers in
//! RESULTS.md don't rely on an external monitor that might not be installed.

use std::time::Duration;

use tracing::info;

/// `sysconf(_SC_CLK_TCK)` is 100 on every Linux this will ever run on.
const TICKS_PER_SEC: f64 = 100.0;
const SAMPLE_EVERY: Duration = Duration::from_secs(5);

pub fn spawn_stats() {
    tokio::spawn(async move {
        let mut last = cpu_ticks();
        loop {
            tokio::time::sleep(SAMPLE_EVERY).await;
            let now = cpu_ticks();
            let rss_mb = rss_mb();
            let cpu_pct =
                now.saturating_sub(last) as f64 / TICKS_PER_SEC / SAMPLE_EVERY.as_secs_f64()
                    * 100.0;
            last = now;
            info!(target: "stats", rss_mb, cpu_pct, "STATS");
        }
    });
}

/// Resident set size in MiB from /proc/self/statm (second field is resident pages).
fn rss_mb() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: u64 = statm
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    pages * 4096 / 1024 / 1024
}

/// utime + stime in clock ticks. The command name can contain spaces and
/// parentheses, so parse from the last ')'.
fn cpu_ticks() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let Some(close) = stat.rfind(')') else {
        return 0;
    };
    let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    // rest[0] is state (field 3), so utime (field 14) is rest[11], stime rest[12].
    let utime: u64 = rest.get(11).and_then(|s| s.parse().ok()).unwrap_or(0);
    let stime: u64 = rest.get(12).and_then(|s| s.parse().ok()).unwrap_or(0);
    utime + stime
}
