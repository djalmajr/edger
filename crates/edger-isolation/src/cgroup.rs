//! Memory of the container this process runs in, from its cgroup: version 2,
//! then version 1 (EDG-108, EDG-111).

use std::path::PathBuf;

/// cgroup v1 writes a number close to `i64::MAX` for "no limit".
const NO_LIMIT: u64 = 1 << 60;

/// Memory in use and the limit of the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerUsage {
    /// Without the disk cache that the kernel frees by itself.
    pub used_bytes: u64,
    pub limit_bytes: u64,
}

impl ContainerUsage {
    /// More than 90% of the limit is in use. Exactly 90% is not above.
    pub fn above_threshold(self) -> bool {
        above(self.used_bytes, self.limit_bytes, THRESHOLD)
    }

    /// (EDG-164) The threshold of a spare `edger`, which gives way before the
    /// active one has to act.
    pub fn above_spare_threshold(self) -> bool {
        above(self.used_bytes, self.limit_bytes, SPARE_THRESHOLD)
    }
}

/// Percent of the limit.
const THRESHOLD: u64 = 90;
const SPARE_THRESHOLD: u64 = 85;

fn above(used: u64, limit: u64, percent: u64) -> bool {
    u128::from(used) * 100 > u128::from(limit) * u128::from(percent)
}

/// Where the memory files of the cgroup are.
#[derive(Debug, Clone)]
pub struct ContainerMemory {
    root: PathBuf,
}

impl Default for ContainerMemory {
    /// The cgroup this process sees as its root.
    fn default() -> Self {
        Self::at("/sys/fs/cgroup")
    }
}

impl ContainerMemory {
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `None` outside a container or without a limit.
    pub fn limit_bytes(&self) -> Option<u64> {
        ["memory.max", "memory/memory.limit_in_bytes"]
            .iter()
            .find_map(|file| self.read(file))?
            .trim()
            .parse()
            .ok()
            .filter(|limit| *limit < NO_LIMIT)
    }

    /// `None` without a limit or when a file cannot be read.
    pub fn usage(&self) -> Option<ContainerUsage> {
        let limit_bytes = self.limit_bytes()?;
        let mut used_bytes = ["memory.current", "memory/memory.usage_in_bytes"]
            .iter()
            .find_map(|file| self.read(file))?
            .trim()
            .parse()
            .ok()?;
        // The cache only lowers the number, and `memory.stat` is the most
        // expensive file to read: below both thresholds it changes nothing.
        if above(used_bytes, limit_bytes, SPARE_THRESHOLD) {
            let stat = ["memory.stat", "memory/memory.stat"]
                .iter()
                .find_map(|file| self.read(file))?;
            used_bytes = used_bytes.saturating_sub(reclaimable_bytes(&stat));
        }
        Some(ContainerUsage {
            used_bytes,
            limit_bytes,
        })
    }

    fn read(&self, file: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join(file)).ok()
    }
}

/// File pages (`shmem`, which cannot be freed, is not in these lists) and the
/// cache of names and inodes. Version 1 has the totals of the whole subtree in
/// `total_*`, and no number for the second one.
fn reclaimable_bytes(stat: &str) -> u64 {
    let field = |name: &str| {
        stat.lines().find_map(|line| {
            let (key, value) = line.split_once(' ')?;
            (key == name).then(|| value.trim().parse::<u64>().ok())?
        })
    };
    let list = |name: &str| {
        field(&format!("total_{name}"))
            .or_else(|| field(name))
            .unwrap_or(0)
    };
    list("active_file")
        .saturating_add(list("inactive_file"))
        .saturating_add(field("slab_reclaimable").unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cgroup(files: &[(&str, &str)]) -> (tempfile::TempDir, ContainerMemory) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("memory")).unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        let memory = ContainerMemory::at(dir.path());
        (dir, memory)
    }

    #[test]
    fn version_2_leaves_the_disk_cache_out_and_keeps_shared_memory() {
        let (_dir, memory) = cgroup(&[
            ("memory.max", "1000\n"),
            ("memory.current", "990\n"),
            (
                "memory.stat",
                "anon 500\nfile 300\nshmem 100\ninactive_file 150\nactive_file 50\nslab_reclaimable 20\n",
            ),
        ]);
        let usage = memory.usage().unwrap();
        assert_eq!((usage.used_bytes, usage.limit_bytes), (770, 1000));
        assert!(!usage.above_threshold());
    }

    #[test]
    fn version_1_uses_the_totals_of_the_subtree() {
        let (_dir, memory) = cgroup(&[
            ("memory/memory.limit_in_bytes", "1000\n"),
            ("memory/memory.usage_in_bytes", "980\n"),
            (
                "memory/memory.stat",
                "inactive_file 1\nactive_file 1\ntotal_inactive_file 30\ntotal_active_file 10\n",
            ),
        ]);
        let usage = memory.usage().unwrap();
        assert_eq!((usage.used_bytes, usage.limit_bytes), (940, 1000));
        assert!(usage.above_threshold());
    }

    #[test]
    fn without_a_limit_there_is_nothing_to_watch() {
        for files in [
            &[][..],
            &[("memory.max", "max\n"), ("memory.current", "990\n")][..],
            &[
                ("memory/memory.limit_in_bytes", "9223372036854771712\n"),
                ("memory/memory.usage_in_bytes", "990\n"),
            ][..],
        ] {
            let (_dir, memory) = cgroup(files);
            assert_eq!(memory.limit_bytes(), None, "{files:?}");
            assert_eq!(memory.usage(), None, "{files:?}");
        }
    }

    #[test]
    fn exactly_ninety_percent_is_not_above() {
        let above = |used_bytes| {
            ContainerUsage {
                used_bytes,
                limit_bytes: 1000,
            }
            .above_threshold()
        };
        assert!(!above(900));
        assert!(above(901));
    }
}
