//! Process-level RSS/CPU sampling straight from /proc, so the numbers in
//! RESULTS.md don't rely on an external monitor that might not be installed.

use std::time::Duration;

use tracing::info;

/// `sysconf(_SC_CLK_TCK)` is 100 on every Linux this will ever run on.
const TICKS_PER_SEC: f64 = 100.0;
const SAMPLE_EVERY: Duration = Duration::from_secs(5);

pub fn spawn_stats() {
    let enabled = parse_stats_enabled(
        std::env::var("TAYAMA_STATS").ok().as_deref(),
        std::env::var("TAYAMA_SECONDS").is_ok(),
    );
    if !enabled {
        return;
    }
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

fn parse_stats_enabled(value: Option<&str>, has_seconds: bool) -> bool {
    has_seconds
        || value
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Resident set size in MiB from /proc/self/status (`VmRSS:` in kB), falling
/// back to /proc/self/statm (assuming 4 KiB pages) if unavailable.
fn rss_mb() -> u64 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status")
        && let Some(kb) = parse_vm_rss_kb(&status)
    {
        return kb / 1024;
    }
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: u64 = statm
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    pages * 4096 / 1024 / 1024
}

fn parse_vm_rss_kb(status: &str) -> Option<u64> {
    status.lines().find_map(|line| {
        let rest = line.strip_prefix("VmRSS:")?;
        rest.split_whitespace().next()?.parse::<u64>().ok()
    })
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

#[cfg(test)]
mod tests {
    use super::{parse_stats_enabled, parse_vm_rss_kb};

    #[test]
    fn stats_enabled_only_when_requested_or_timed() {
        assert!(!parse_stats_enabled(None, false));
        assert!(parse_stats_enabled(None, true));
        assert!(parse_stats_enabled(Some("1"), false));
        assert!(parse_stats_enabled(Some("true"), false));
        assert!(parse_stats_enabled(Some(" YES "), false));
        assert!(!parse_stats_enabled(Some("false"), false));
        assert!(!parse_stats_enabled(Some("0"), false));
        assert!(!parse_stats_enabled(Some(""), false));
    }

    #[test]
    fn parses_vm_rss_from_proc_status() {
        let sample = "\
Name:\ttayama
State:\tS (sleeping)
VmPeak:\t   98765 kB
VmRSS:\t   15360 kB
Threads:\t4
";
        assert_eq!(parse_vm_rss_kb(sample), Some(15360));
        assert_eq!(parse_vm_rss_kb(sample).map(|kb| kb / 1024), Some(15));
        assert_eq!(parse_vm_rss_kb("Name:\ttayama\n"), None);
        assert_eq!(parse_vm_rss_kb("VmRSS:\tnotanumber kB\n"), None);
    }
}
