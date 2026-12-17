//! The NVR container's own resource figures, read from its cgroup v2 files and `/proc/stat`; a file or key this machine does not provide yields `None`, never a zero.

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemLimit {
    Unlimited,
    Mib(u32),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostUsage {
    pub cpu_usec: Option<u64>,
    pub cpu_limit_cores_permille: Option<u32>,
    pub working_set_bytes: Option<u64>,
    pub mem_limit: Option<MemLimit>,
}

#[derive(Clone, Debug)]
pub struct HostFiles {
    cgroup_root: PathBuf,
    proc_stat: PathBuf,
}

impl HostFiles {
    #[must_use]
    pub fn system() -> Self {
        Self {
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            proc_stat: PathBuf::from("/proc/stat"),
        }
    }

    #[must_use]
    pub const fn with_paths(cgroup_root: PathBuf, proc_stat: PathBuf) -> Self {
        Self {
            cgroup_root,
            proc_stat,
        }
    }

    #[must_use]
    pub fn read(&self) -> HostUsage {
        let cpu_usec =
            read_text(&self.cgroup_root.join("cpu.stat")).and_then(|text| parse_usage_usec(&text));
        let quota = read_text(&self.cgroup_root.join("cpu.max"))
            .and_then(|text| parse_cpu_max_permille(&text));
        let cores = read_text(&self.proc_stat).and_then(|text| parse_online_cores(&text));
        let cpu_limit_cores_permille = match quota {
            Some(CpuMax::Quota(permille)) => Some(permille),
            Some(CpuMax::Unlimited) => cores.map(|cores| cores.saturating_mul(1000)),
            None => None,
        };
        let working_set_bytes = match (
            read_text(&self.cgroup_root.join("memory.current")),
            read_text(&self.cgroup_root.join("memory.stat")),
        ) {
            (Some(current), Some(stat)) => parse_working_set_bytes(&current, &stat),
            _ => None,
        };
        let mem_limit =
            read_text(&self.cgroup_root.join("memory.max")).and_then(|text| parse_mem_limit(&text));
        HostUsage {
            cpu_usec,
            cpu_limit_cores_permille,
            working_set_bytes,
            mem_limit,
        }
    }
}

fn read_text(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

fn parse_key_value(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (name, value) = line.split_once(' ')?;
        (name == key).then(|| value.trim().parse::<u64>().ok())?
    })
}

fn parse_usage_usec(text: &str) -> Option<u64> {
    parse_key_value(text, "usage_usec")
}

enum CpuMax {
    Quota(u32),
    Unlimited,
}

fn parse_cpu_max_permille(text: &str) -> Option<CpuMax> {
    let mut words = text.split_whitespace();
    let quota = words.next()?;
    let period = words.next()?.parse::<u64>().ok()?;
    if quota == "max" {
        return Some(CpuMax::Unlimited);
    }
    let quota = quota.parse::<u64>().ok()?;
    let permille = quota.saturating_mul(1000).checked_div(period)?;
    Some(CpuMax::Quota(u32::try_from(permille).unwrap_or(u32::MAX)))
}

fn parse_working_set_bytes(current: &str, stat: &str) -> Option<u64> {
    let current = current.trim().parse::<u64>().ok()?;
    let inactive_file = parse_key_value(stat, "inactive_file")?;
    current.checked_sub(inactive_file)
}

fn parse_mem_limit(text: &str) -> Option<MemLimit> {
    let text = text.trim();
    if text == "max" {
        return Some(MemLimit::Unlimited);
    }
    let bytes = text.parse::<u64>().ok()?;
    Some(MemLimit::Mib(bytes_to_mib(bytes)))
}

fn parse_online_cores(text: &str) -> Option<u32> {
    let mut cores = 0_u32;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("cpu") else {
            continue;
        };
        if rest
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_digit())
        {
            cores = cores.saturating_add(1);
        }
    }
    (cores > 0).then_some(cores)
}

pub(super) fn bytes_to_mib(bytes: u64) -> u32 {
    u32::try_from(bytes / (1 << 20)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("host-usage-{tag}-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("fixture dir");
        dir
    }

    fn write_fixture(dir: &Path, name: &str, text: &str) {
        fs::write(dir.join(name), text).expect("write fixture");
    }

    #[test]
    fn working_set_memory_subtracts_inactive_file() {
        let stat = "anon 100\ninactive_file 300000000\nfile 5\nkernel 7\n";
        assert_eq!(
            parse_working_set_bytes("800000000\n", stat),
            Some(500_000_000)
        );
        assert_eq!(parse_working_set_bytes("800000000\n", "anon 100\n"), None);
    }

    #[test]
    fn hostile_cpu_quota_lines_answer_nothing() {
        assert!(parse_cpu_max_permille("100000 0\n").is_none());
        assert!(parse_cpu_max_permille("abc 100000\n").is_none());
        assert!(parse_cpu_max_permille("-5 100000\n").is_none());
        assert!(parse_cpu_max_permille("100000\n").is_none());
        assert!(parse_cpu_max_permille("").is_none());
    }

    #[test]
    fn cpu_limit_falls_back_to_online_core_count() {
        let four_cores = "cpu 1 2 3\ncpu0 1 2 3\ncpu1 1 2 3\ncpu2 1 2 3\ncpu3 1 2 3\nintr 99\n";
        let dir = fixture_dir("fallback");
        write_fixture(&dir, "cpu.max", "max 100000\n");
        write_fixture(&dir, "memory.max", "max\n");
        let files = HostFiles::with_paths(dir.clone(), dir.join("proc_stat"));
        fs::write(dir.join("proc_stat"), four_cores).expect("write proc stat");
        assert_eq!(files.read().cpu_limit_cores_permille, Some(4000));
        assert_eq!(files.read().mem_limit, Some(MemLimit::Unlimited));
        fs::write(dir.join("cpu.max"), "150000 100000\n").expect("write quota");
        assert_eq!(files.read().cpu_limit_cores_permille, Some(1500));
        fs::remove_dir_all(&dir).expect("remove fixture dir");
    }

    #[test]
    fn each_fixture_file_feeds_its_own_figure() {
        let dir = fixture_dir("full");
        write_fixture(
            &dir,
            "cpu.stat",
            "usage_usec 987654\nuser_usec 1\nsystem_usec 2\n",
        );
        write_fixture(&dir, "cpu.max", "200000 100000\n");
        write_fixture(&dir, "memory.current", "524288000\n");
        write_fixture(&dir, "memory.stat", "anon 1\ninactive_file 20971520\n");
        write_fixture(&dir, "memory.max", "1073741824\n");
        let files = HostFiles::with_paths(dir.clone(), dir.join("absent_proc_stat"));
        let usage = files.read();
        assert_eq!(usage.cpu_usec, Some(987_654));
        assert_eq!(usage.cpu_limit_cores_permille, Some(2000));
        assert_eq!(usage.working_set_bytes, Some(503_316_480));
        assert_eq!(usage.mem_limit, Some(MemLimit::Mib(1024)));
        fs::remove_dir_all(&dir).expect("remove fixture dir");
    }

    #[test]
    fn missing_files_yield_no_figures() {
        let dir = fixture_dir("empty");
        let files = HostFiles::with_paths(dir.clone(), dir.join("absent_proc_stat"));
        assert_eq!(
            files.read(),
            HostUsage {
                cpu_usec: None,
                cpu_limit_cores_permille: None,
                working_set_bytes: None,
                mem_limit: None,
            }
        );
        fs::remove_dir_all(&dir).expect("remove fixture dir");
    }
}
