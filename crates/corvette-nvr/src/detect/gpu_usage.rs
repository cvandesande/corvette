//! The whole graphics card's load and video memory, read from the amdgpu driver's own files under `/sys/class/drm`; a card or file this machine does not provide yields `None`, never a zero. The figures cover every process using the card.

use std::fs;
use std::path::{Path, PathBuf};

use crate::detect::host_usage::bytes_to_mib;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GpuUsage {
    pub busy_percent: Option<u32>,
    pub memory_used_mib: Option<u32>,
    pub memory_total_mib: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct GpuFiles {
    drm_root: PathBuf,
}

impl GpuFiles {
    #[must_use]
    pub fn system() -> Self {
        Self {
            drm_root: PathBuf::from("/sys/class/drm"),
        }
    }

    #[must_use]
    pub const fn with_root(drm_root: PathBuf) -> Self {
        Self { drm_root }
    }

    #[must_use]
    pub fn read(&self) -> GpuUsage {
        let Some(device) = self.largest_card().map(|card| card.join("device")) else {
            return GpuUsage::default();
        };
        GpuUsage {
            busy_percent: read_number(&device.join("gpu_busy_percent"))
                .and_then(|percent| u32::try_from(percent).ok())
                .filter(|percent| *percent <= 100),
            memory_used_mib: read_number(&device.join("mem_info_vram_used")).map(bytes_to_mib),
            memory_total_mib: read_number(&device.join("mem_info_vram_total")).map(bytes_to_mib),
        }
    }

    // A card is a card* directory whose device holds mem_info_vram_total; a connector directory (card1-HDMI-A-1) has no such device.
    fn largest_card(&self) -> Option<PathBuf> {
        let entries = fs::read_dir(&self.drm_root).ok()?;
        let mut largest: Option<(u64, PathBuf)> = None;
        for entry in entries.flatten() {
            let path = entry.path();
            let is_card_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("card"));
            if !is_card_name {
                continue;
            }
            let Some(total) = read_number(&path.join("device/mem_info_vram_total")) else {
                continue;
            };
            if largest.as_ref().is_none_or(|(best, _)| total > *best) {
                largest = Some((total, path));
            }
        }
        largest.map(|(_, card)| card)
    }
}

fn read_number(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn fixture_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gpu-usage-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("fixture dir");
        dir
    }

    fn write_card(root: &Path, card: &str, figures: &[(&str, &str)]) {
        let device = root.join(card).join("device");
        fs::create_dir_all(&device).expect("card device dir");
        for (name, text) in figures {
            fs::write(device.join(name), format!("{text}\n")).expect("write figure");
        }
    }

    #[test]
    fn the_largest_card_answers_when_the_tree_holds_several_cards() {
        let dir = fixture_dir("cards");
        write_card(
            &dir,
            "card0",
            &[
                ("mem_info_vram_total", "1073741824"),
                ("mem_info_vram_used", "209715200"),
                ("gpu_busy_percent", "11"),
            ],
        );
        write_card(
            &dir,
            "card1",
            &[
                ("mem_info_vram_total", "4294967296"),
                ("mem_info_vram_used", "148525056"),
                ("gpu_busy_percent", "4"),
            ],
        );
        fs::create_dir_all(dir.join("card1-HDMI-A-1/device")).expect("connector dir");
        fs::write(dir.join("card1-HDMI-A-1/device/gpu_busy_percent"), "77\n")
            .expect("connector figure");
        let usage = GpuFiles::with_root(dir.clone()).read();
        assert_eq!(usage.busy_percent, Some(4));
        assert_eq!(usage.memory_used_mib, Some(141));
        assert_eq!(usage.memory_total_mib, Some(4096));
        fs::remove_dir_all(&dir).expect("remove fixture dir");
    }

    #[test]
    fn a_directory_without_the_total_file_is_no_card_and_all_figures_are_absent() {
        let dir = fixture_dir("nocard");
        write_card(&dir, "card2", &[("gpu_busy_percent", "55")]);
        fs::create_dir_all(dir.join("renderD128")).expect("render dir");
        let usage = GpuFiles::with_root(dir.clone()).read();
        assert_eq!(
            usage,
            GpuUsage {
                busy_percent: None,
                memory_used_mib: None,
                memory_total_mib: None,
            }
        );
        fs::remove_dir_all(&dir).expect("remove fixture dir");
    }

    #[test]
    fn busy_over_one_hundred_and_garbage_text_read_as_absent() {
        for (tag, text) in [("over", "150"), ("garbage", "not a number")] {
            let dir = fixture_dir(tag);
            write_card(
                &dir,
                "card1",
                &[
                    ("mem_info_vram_total", "4294967296"),
                    ("gpu_busy_percent", text),
                ],
            );
            let usage = GpuFiles::with_root(dir.clone()).read();
            assert_eq!(usage.busy_percent, None, "{tag} text yields no figure");
            assert_eq!(usage.memory_total_mib, Some(4096));
            fs::remove_dir_all(&dir).expect("remove fixture dir");
        }
    }

    #[test]
    fn memory_rounds_down_to_whole_mebibytes() {
        let dir = fixture_dir("mib");
        write_card(
            &dir,
            "card1",
            &[
                ("mem_info_vram_total", "4294967296"),
                ("mem_info_vram_used", "148525056"),
            ],
        );
        let usage = GpuFiles::with_root(dir.clone()).read();
        assert_eq!(usage.memory_used_mib, Some(141));
        assert_eq!(usage.memory_total_mib, Some(4096));
        fs::remove_dir_all(&dir).expect("remove fixture dir");
    }

    #[test]
    fn an_empty_tree_has_no_figures() {
        let dir = fixture_dir("empty");
        assert_eq!(GpuFiles::with_root(dir.clone()).read(), GpuUsage::default());
        fs::remove_dir_all(&dir).expect("remove fixture dir");
    }

    #[test]
    fn a_missing_root_has_no_figures() {
        let dir = fixture_dir("missing").join("absent");
        assert_eq!(GpuFiles::with_root(dir).read(), GpuUsage::default());
    }
}
