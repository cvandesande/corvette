//! The worker's own cpu and memory figures; a missing file gives [`FIGURE_ABSENT`].

use std::fs;
use std::path::{Path, PathBuf};

/// A figure the machine does not provide, or an unlimited limit.
pub const FIGURE_ABSENT: u64 = u64::MAX;

/// utime and stime count clock ticks; the kernel's `USER_HZ` is 100 on Linux.
const TICK_US: u64 = 10_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WorkerUsage {
    pub cpu_usec: u64,
    pub mem_current: u64,
    pub mem_max: u64,
}

impl WorkerUsage {
    #[must_use]
    pub fn read() -> Self {
        let (mem_current, mem_max) = memory();
        Self {
            cpu_usec: cpu_usec(),
            mem_current,
            mem_max,
        }
    }
}

fn cpu_usec() -> u64 {
    let Ok(stat) = fs::read_to_string("/proc/self/stat") else {
        return FIGURE_ABSENT;
    };
    stat_usec(&stat)
}

fn stat_usec(stat: &str) -> u64 {
    let Some(tail) = stat.rsplit_once(')').map(|(_, tail)| tail) else {
        return FIGURE_ABSENT;
    };
    let fields: Vec<&str> = tail.split_whitespace().collect();
    let ticks = match (
        fields.get(11).and_then(|text| text.parse::<u64>().ok()),
        fields.get(12).and_then(|text| text.parse::<u64>().ok()),
    ) {
        (Some(utime), Some(stime)) => utime.saturating_add(stime),
        _ => return FIGURE_ABSENT,
    };
    ticks.saturating_mul(TICK_US)
}

fn memory() -> (u64, u64) {
    let Some(dir) = cgroup_dir() else {
        return (FIGURE_ABSENT, FIGURE_ABSENT);
    };
    let Some(current) = read_number(&dir.join("memory.current")) else {
        return (FIGURE_ABSENT, FIGURE_ABSENT);
    };
    let inactive_file = read_stat_value(&dir.join("memory.stat"), "inactive_file");
    let mem_current = current.saturating_sub(inactive_file.unwrap_or(0));
    let mem_max = match fs::read_to_string(dir.join("memory.max")) {
        Ok(text) if text.trim() == "max" => FIGURE_ABSENT,
        Ok(text) => text.trim().parse::<u64>().unwrap_or(FIGURE_ABSENT),
        Err(_) => FIGURE_ABSENT,
    };
    (mem_current, mem_max)
}

fn cgroup_dir() -> Option<PathBuf> {
    let line = fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = line.lines().find_map(|entry| entry.strip_prefix("0::"))?;
    let dir = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
    dir.is_dir().then_some(dir)
}

fn read_number(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse::<u64>().ok()
}

fn read_stat_value(path: &Path, key: &str) -> Option<u64> {
    fs::read_to_string(path)
        .ok()?
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find(|(name, _)| *name == key)
        .and_then(|(_, value)| value.trim().parse::<u64>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_usec_is_present_and_only_grows() {
        let first = cpu_usec();
        assert_ne!(first, FIGURE_ABSENT, "the worker has its own /proc entry");
        assert!(cpu_usec() >= first, "process cpu time never moves back");
    }

    #[test]
    fn stat_usec_counts_user_and_system_time() {
        let line = "1234 (weird (name) here) S 1 1 1 0 0 0 10 0 0 0 1500 250 0 0\n";
        assert_eq!(stat_usec(line), (1500 + 250) * 10_000);
    }

    #[test]
    fn a_short_stat_line_gives_the_absent_marker() {
        assert_eq!(stat_usec("1234 (x) S 1"), FIGURE_ABSENT);
    }

    #[test]
    fn memory_reads_match_the_files_named_by_proc() {
        let Some(dir) = cgroup_dir() else {
            assert_eq!(memory(), (FIGURE_ABSENT, FIGURE_ABSENT));
            return;
        };
        let current = read_number(&dir.join("memory.current"));
        let (mem_current, _) = memory();
        match current {
            Some(_) => assert_ne!(mem_current, FIGURE_ABSENT, "the file gives a figure"),
            None => assert_eq!(mem_current, FIGURE_ABSENT),
        }
    }

    #[test]
    fn a_missing_file_gives_the_absent_marker() {
        assert_eq!(read_number(Path::new("/proc/self/no_such_file")), None);
        assert_eq!(
            read_stat_value(Path::new("/proc/self/no_such_file"), "inactive_file"),
            None
        );
    }
}
