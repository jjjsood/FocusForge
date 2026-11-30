// SPDX-License-Identifier: GPL-3.0-or-later

//! Host resource facts: memory totals and availability, the applicable
//! container/cgroup limit, and the logical core count -- gathered once per
//! process through [`snapshot`], and re-readable on demand through
//! [`HostProbe`] for a consumer that needs a fresh read during a run rather
//! than the cached snapshot.
//!
//! This module answers "what does the host have"; it never decides a
//! budget's number -- every CPU or GPU budget reads these facts directly
//! rather than through [`crate::params`]. A resource budget is not an
//! algorithm parameter.
//!
//! Every probe failure -- an unsupported platform, or a total memory of
//! zero -- degrades to [`HostFacts::fallback`] rather than failing a run.
//! Nothing here returns `Result`, and nothing panics.

use std::path::Path;
use std::sync::{Mutex, OnceLock};

use sysinfo::{MemoryRefreshKind, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System};

/// Where a [`HostFacts`] value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactsOrigin {
    /// Read from a live probe.
    Probed,
    /// The probe was unavailable or failed; every memory field is zeroed
    /// and `logical_cores` is 1. A consumer that sees `Fallback` is
    /// expected to fall back to its own stated constant.
    Fallback,
}

/// A snapshot of what the host has: total and currently available RAM, the
/// applicable container/cgroup limit (when one applies), and the logical
/// core count. Bytes throughout (sysinfo 0.39 reports bytes).
///
/// Neither `available_memory()` nor `usable_available()` is a safety
/// guarantee: "available" is a moving number, delivered here as a starting
/// estimate only. A container or cgroup limit can be far
/// below the host total -- `usable_memory()`/`usable_available()` clamp to
/// it, since reading the host total inside a container would size a budget
/// the process cannot honour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostFacts {
    total_memory: u64,
    available_memory: u64,
    cgroup_limit: Option<u64>,
    cgroup_available: Option<u64>,
    logical_cores: usize,
    origin: FactsOrigin,
    process_rss: Option<u64>,
}

impl HostFacts {
    /// Builds a `HostFacts` with `origin: Probed`, applying the "no
    /// effective limit" normalization: sysinfo already clamps a cgroup's
    /// reported total to `min(MemTotal, every ancestor limit)` and maps an
    /// unlimited `memory.max` to `u64::MAX`, so a `cgroup_limit` that is
    /// equal to or above `total_memory` is not a real ceiling and is
    /// dropped to `None` here -- the one place that rule is applied,
    /// whether the caller is the real probe or a test's fabricated values.
    /// `cgroup_available` is only meaningful alongside an effective
    /// `cgroup_limit`, so it is dropped to `None` too when the limit is.
    pub fn new(
        total_memory: u64,
        available_memory: u64,
        cgroup_limit: Option<u64>,
        cgroup_available: Option<u64>,
        logical_cores: usize,
    ) -> Self {
        let cgroup_limit = cgroup_limit.filter(|&limit| limit < total_memory);
        let cgroup_available = cgroup_available.filter(|_| cgroup_limit.is_some());
        HostFacts {
            total_memory,
            available_memory,
            cgroup_limit,
            cgroup_available,
            logical_cores,
            origin: FactsOrigin::Probed,
            process_rss: None,
        }
    }

    /// The degraded snapshot used when a probe is unavailable or fails:
    /// every memory field zeroed, one logical core, `origin: Fallback`.
    pub const fn fallback() -> Self {
        HostFacts {
            total_memory: 0,
            available_memory: 0,
            cgroup_limit: None,
            cgroup_available: None,
            logical_cores: 1,
            origin: FactsOrigin::Fallback,
            process_rss: None,
        }
    }

    /// Consuming builder: attaches this process's resident set size, in
    /// bytes, as read by [`SysinfoProbe`]. `HostFacts::new`'s five-argument
    /// shape has call sites in this module's own tests and in five
    /// `resolve_in` tests in `crate::params`, so the RSS a back-off signal
    /// needs is attached here instead of widening that constructor.
    pub fn with_process_rss(mut self, rss: Option<u64>) -> Self {
        self.process_rss = rss;
        self
    }

    pub fn total_memory(&self) -> u64 {
        self.total_memory
    }

    pub fn available_memory(&self) -> u64 {
        self.available_memory
    }

    pub fn cgroup_limit(&self) -> Option<u64> {
        self.cgroup_limit
    }

    pub fn logical_cores(&self) -> usize {
        self.logical_cores
    }

    pub fn origin(&self) -> FactsOrigin {
        self.origin
    }

    /// This process's anonymous resident memory, in bytes, as of the read
    /// that produced this snapshot: heap and stacks, without file-backed
    /// pages such as mapped frames. Where the platform does not separate the
    /// two, the whole resident set. `None` when the process lookup failed or
    /// on [`HostFacts::fallback`]. A `None` here disarms a consumer's
    /// back-off logic rather than failing anything.
    pub fn process_rss(&self) -> Option<u64> {
        self.process_rss
    }

    /// The memory this process can actually use: the host total, clamped to
    /// the applicable cgroup limit when one applies.
    pub fn usable_memory(&self) -> u64 {
        match self.cgroup_limit {
            Some(limit) => self.total_memory.min(limit),
            None => self.total_memory,
        }
    }

    /// The memory currently available to this process: the host's own
    /// `available_memory`, clamped to the cgroup's available figure when a
    /// cgroup limit applies. Like `MemAvailable`, the cgroup figure counts
    /// the cgroup's reclaimable page cache as available
    /// (`limit - current + inactive_file + active_file` per limited
    /// ancestor); where those counters cannot be read it is the cgroup's
    /// `limit - current`. The minimum is the conservative answer, and
    /// neither is a guarantee.
    pub fn usable_available(&self) -> u64 {
        match self.cgroup_available {
            Some(free) => self.available_memory.min(free),
            None => self.available_memory,
        }
    }
}

/// The substitution seam: anything that can answer "what does the host
/// have right now". [`SysinfoProbe`] is the real, re-readable probe;
/// [`FixedFacts`] is a fabricated-values test double, reached the same way
/// by every consumer's own tests.
pub trait HostProbe: Send + Sync {
    fn facts(&self) -> HostFacts;
}

/// A [`HostProbe`] that always answers the same fabricated [`HostFacts`],
/// for tests.
pub struct FixedFacts(pub HostFacts);

impl HostProbe for FixedFacts {
    fn facts(&self) -> HostFacts {
        self.0
    }
}

/// The real, `sysinfo`-backed probe. Re-readable: every call to `facts()`
/// refreshes memory (and, on Linux, the process's own cgroup limits) live,
/// rather than caching a single reading for the probe's lifetime -- a
/// back-off signal reads this process's RSS through a live probe during a
/// run, at a cadence its own consumer picks.
///
/// `Mutex`, not `&mut self`: the trait is `Send + Sync` because a back-off
/// consumer reads it from scheduler worker threads.
pub struct SysinfoProbe {
    sys: Mutex<System>,
}

impl SysinfoProbe {
    pub fn new() -> Self {
        let sys = System::new_with_specifics(
            RefreshKind::nothing().with_memory(MemoryRefreshKind::nothing().with_ram()),
        );
        SysinfoProbe {
            sys: Mutex::new(sys),
        }
    }
}

impl Default for SysinfoProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl HostProbe for SysinfoProbe {
    fn facts(&self) -> HostFacts {
        if !sysinfo::IS_SUPPORTED_SYSTEM {
            return HostFacts::fallback();
        }

        let mut sys = match self.sys.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        sys.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
        let total_memory = sys.total_memory();
        if total_memory == 0 {
            return HostFacts::fallback();
        }
        let available_memory = sys.available_memory();
        let (cgroup_limit, cgroup_available, process_rss) =
            read_process_facts(&mut sys, total_memory);

        // Not sysinfo's CPU list: `available_parallelism` already honours a
        // cgroup CPU quota, so re-deriving the same number from sysinfo
        // would be pure duplication.
        let logical_cores = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1);

        HostFacts::new(
            total_memory,
            available_memory,
            cgroup_limit,
            cgroup_available,
            logical_cores,
        )
        .with_process_rss(process_rss)
    }
}

/// The `RssAnon` figure of a process status text, in bytes: anonymous
/// resident memory, without file-backed pages such as mapped frames. `None`
/// when the line is absent or malformed.
fn anonymous_rss(status: &str) -> Option<u64> {
    let line = status.lines().find_map(|l| l.strip_prefix("RssAnon:"))?;
    let kilobytes: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kilobytes.checked_mul(1024)
}

/// The page cache a cgroup v2 `memory.stat` text reports, in bytes:
/// `inactive_file + active_file`. `None` when either line is absent or
/// malformed.
fn memory_stat_file_pages(stat: &str) -> Option<u64> {
    let value = |key: &str| {
        stat.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))?
            .trim()
            .parse::<u64>()
            .ok()
    };
    value("inactive_file")?.checked_add(value("active_file")?)
}

/// The minimum of `max - current + inactive_file + active_file`, capped at
/// `max`, over the cgroup v2 ancestors up to `root` whose `memory.max` is at
/// or below `total_memory`; `proc_cgroup` is `/proc/self/cgroup`'s text.
/// `None` without a v2 path or a limited ancestor, or when a limited
/// ancestor's counters cannot be read.
pub(crate) fn cgroup_available(root: &Path, proc_cgroup: &str, total_memory: u64) -> Option<u64> {
    let path = proc_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?
        .strip_prefix('/')?;
    let read = |dir: &Path, name: &str| std::fs::read_to_string(dir.join(name)).ok();
    let mut available: Option<u64> = None;
    for dir in root.join(path).ancestors() {
        let max = read(dir, "memory.max").and_then(|max| max.trim().parse::<u64>().ok());
        if let Some(max) = max.filter(|&max| max <= total_memory) {
            let current: u64 = read(dir, "memory.current")?.trim().parse().ok()?;
            let file_pages = memory_stat_file_pages(&read(dir, "memory.stat")?)?;
            let figure = max.min(max.saturating_sub(current).saturating_add(file_pages));
            available = Some(available.map_or(figure, |least| least.min(figure)));
        }
        if dir == root {
            break;
        }
    }
    available
}

/// Reads the applicable cgroup memory limit, preferring the **process's
/// own** cgroup scope over the root cgroup: `System::cgroup_limits` sees
/// only the root cgroup and therefore misses a `systemd-run`/container
/// scope (GuillaumeGomez/sysinfo#1610); the process form
/// (`Process::cgroup_limits`, new in sysinfo 0.39.0) is used first and the
/// root form only as a fallback when it returns `None`. The same single
/// process refresh also yields this process's RSS for a back-off signal, so
/// cgroup limits and RSS cost one `/proc/<pid>` round trip, not two.
///
/// On a hybrid cgroup v1+v2 host, 0.39.6 can still miss the limit
/// (GuillaumeGomez/sysinfo#1723, open), which yields the *host* total
/// instead of the container's -- an over-estimate, never an under-estimate.
fn read_process_facts(
    sys: &mut System,
    total_memory: u64,
) -> (Option<u64>, Option<u64>, Option<u64>) {
    let mut rss = None;
    let mut process_cgroup_limits = None;
    if let Ok(pid) = sysinfo::get_current_pid() {
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(std::slice::from_ref(&pid)),
            false,
            ProcessRefreshKind::nothing().with_memory(),
        );
        if let Some(process) = sys.process(pid) {
            rss = Some(process.memory());
            process_cgroup_limits = process.cgroup_limits();
        }
    }
    // Mapped frame pages are file-backed and reclaimable; only anonymous
    // memory is pressure this run caused, so it replaces the whole set
    // wherever the platform reports it.
    if let Some(anonymous) = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| anonymous_rss(&status))
    {
        rss = Some(anonymous);
    }
    // The process's own cgroup scope wins when it has one; the root scope
    // (`System::cgroup_limits`) is the fallback used both when the process
    // form returned `None` and when the pid lookup itself failed.
    match process_cgroup_limits.or_else(|| sys.cgroup_limits()) {
        Some(limits) => {
            // sysinfo's free figure counts the cgroup's page cache as used;
            // the reclaim-aware figure replaces it wherever the cgroup v2
            // files are readable.
            let available = std::fs::read_to_string("/proc/self/cgroup")
                .ok()
                .and_then(|proc_cgroup| {
                    cgroup_available(Path::new("/sys/fs/cgroup"), &proc_cgroup, total_memory)
                })
                .unwrap_or(limits.free_memory);
            (Some(limits.total_memory), Some(available), rss)
        }
        None => (None, None, rss),
    }
}

/// Gathers host facts once per process, cheap to read thereafter. A cached
/// convenience layer over [`SysinfoProbe`], not the only access path -- a
/// consumer that needs a fresh read during a run (a back-off signal)
/// constructs its own [`SysinfoProbe`] instead.
pub fn snapshot() -> HostFacts {
    static SNAPSHOT: OnceLock<HostFacts> = OnceLock::new();
    *SNAPSHOT.get_or_init(|| SysinfoProbe::new().facts())
}

/// Whether a process with id `pid` is running.
pub fn process_alive(pid: u32) -> bool {
    let pid = sysinfo::Pid::from_u32(pid);
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(std::slice::from_ref(&pid)),
        false,
        ProcessRefreshKind::nothing(),
    );
    sys.process(pid).is_some()
}

/// What operating system this is, as far as the platform will say. Each
/// field is `None` when the platform does not answer.
///
/// The host name is deliberately absent: it routinely carries the user's
/// own name, and nothing here may leak it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsDescription {
    /// The distribution or operating system name, e.g. `Ubuntu`.
    pub name: Option<String>,
    /// The operating system version, e.g. `24.04`.
    pub os_version: Option<String>,
    /// The kernel version, e.g. `6.8.0-45-generic`.
    pub kernel_version: Option<String>,
}

/// Reads this host's [`OsDescription`]. No `System` instance is built: all
/// three are associated functions.
pub fn os_description() -> OsDescription {
    OsDescription {
        name: System::name(),
        os_version: System::os_version(),
        kernel_version: System::kernel_version(),
    }
}

/// Caps glibc's malloc arenas at one, so every thread allocates from the main
/// heap and memory a pool thread frees is reusable by the others instead of
/// staying free in a per-thread arena. Call once at program start, before any
/// other thread exists: arenas created earlier stay. Returns whether glibc
/// accepted the setting; on a refusal the allocator keeps its defaults.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
pub fn limit_allocator_retention() -> bool {
    // SAFETY: `mallopt` only stores an allocator tunable; `M_ARENA_MAX` is a
    // valid glibc constant and the value fits a `c_int`.
    unsafe { libc::mallopt(libc::M_ARENA_MAX, 1) == 1 }
}

/// Leaves the allocator untouched and returns `false` off Linux with glibc.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn limit_allocator_retention() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_alive_tells_this_process_from_an_absent_pid() {
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(u32::MAX));
    }

    #[test]
    fn anonymous_rss_reads_the_anonymous_line_in_kilobytes() {
        let status =
            "Name:\tfocusforge\nVmRSS:\t  9000 kB\nRssAnon:\t  2048 kB\nRssFile:\t  6952 kB\n";
        assert_eq!(anonymous_rss(status), Some(2048 * 1024));
    }

    #[test]
    fn anonymous_rss_is_none_without_the_line_or_a_number() {
        assert_eq!(anonymous_rss("Name:\tfocusforge\nVmRSS:\t9000 kB\n"), None);
        assert_eq!(anonymous_rss("RssAnon:\tlots kB\n"), None);
        assert_eq!(anonymous_rss(""), None);
    }

    #[test]
    fn memory_stat_adds_the_two_file_lines_in_any_order() {
        let stat = "anon 4000\nactive_file 300\nworkingset_refault_file 7\n\
                    inactive_anon 9\nfile 1000\ninactive_file 200\nactive_anon 5\n";
        assert_eq!(memory_stat_file_pages(stat), Some(500));
        let reordered = "inactive_file 200\nworkingset_activate_file 8\nactive_file 300\n";
        assert_eq!(memory_stat_file_pages(reordered), Some(500));
    }

    #[test]
    fn memory_stat_is_none_without_either_line_or_a_number() {
        assert_eq!(memory_stat_file_pages("anon 1\ninactive_file 200\n"), None);
        assert_eq!(
            memory_stat_file_pages("active_file 300\ninactive_anon 200\n"),
            None
        );
        assert_eq!(
            memory_stat_file_pages("inactive_file lots\nactive_file 300\n"),
            None
        );
        assert_eq!(
            memory_stat_file_pages("workingset_refault_inactive_file 1\nactive_file 3\n"),
            None
        );
        assert_eq!(memory_stat_file_pages(""), None);
    }

    /// A host total of 63,856,516 kB.
    const TOTAL: u64 = 65_389_072_384;
    const DEV_SLICE_STAT: &str = "anon 4780000000\ninactive_anon 1\nactive_anon 2\n\
                                  inactive_file 19370004480\nactive_file 12121280512\n\
                                  workingset_refault_file 3\n";

    /// Writes the given cgroup files into `root/rel`, creating it.
    fn cgroup_dir(root: &Path, rel: &str, files: &[(&str, &str)]) {
        let dir = root.join(rel);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, content) in files {
            std::fs::write(dir.join(name), content).unwrap();
        }
    }

    /// A root without `memory.max` over a limited `dev.slice` holding mostly
    /// file pages, with an unlimited leaf two levels below it.
    fn dev_slice_tree() -> tempfile::TempDir {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path();
        cgroup_dir(
            root,
            "",
            &[("memory.stat", "inactive_file 1\nactive_file 1\n")],
        );
        cgroup_dir(
            root,
            "dev.slice",
            &[
                ("memory.max", "49392123904\n"),
                ("memory.current", "48000000000\n"),
                ("memory.stat", DEV_SLICE_STAT),
            ],
        );
        for rel in ["dev.slice/run.scope", "dev.slice/run.scope/leaf"] {
            cgroup_dir(
                root,
                rel,
                &[
                    ("memory.max", "max\n"),
                    ("memory.current", "800000000\n"),
                    ("memory.stat", "inactive_file 1\nactive_file 1\n"),
                ],
            );
        }
        tree
    }

    const LEAF: &str = "0::/dev.slice/run.scope/leaf\n";

    #[test]
    fn cgroup_available_counts_a_limited_ancestors_file_pages() {
        let tree = dev_slice_tree();
        assert_eq!(
            cgroup_available(tree.path(), LEAF, TOTAL),
            Some(32_883_408_896)
        );
    }

    #[test]
    fn cgroup_available_takes_the_minimum_of_two_limited_ancestors() {
        let tree = dev_slice_tree();
        cgroup_dir(
            tree.path(),
            "dev.slice/run.scope",
            &[
                ("memory.max", "10000000000\n"),
                ("memory.current", "9000000000\n"),
                (
                    "memory.stat",
                    "inactive_file 300000000\nactive_file 200000000\n",
                ),
            ],
        );
        assert_eq!(
            cgroup_available(tree.path(), LEAF, TOTAL),
            Some(1_500_000_000)
        );
    }

    #[test]
    fn cgroup_available_ignores_a_limit_above_the_host_total() {
        let tree = dev_slice_tree();
        cgroup_dir(tree.path(), "", &[("memory.max", "100000000000000\n")]);
        assert_eq!(
            cgroup_available(tree.path(), LEAF, TOTAL),
            Some(32_883_408_896)
        );
    }

    #[test]
    fn cgroup_available_caps_the_figure_at_the_limit() {
        let tree = dev_slice_tree();
        cgroup_dir(
            tree.path(),
            "dev.slice/run.scope",
            &[
                ("memory.max", "10000000000\n"),
                ("memory.current", "4000000000\n"),
                (
                    "memory.stat",
                    "inactive_file 5000000000\nactive_file 3000000000\n",
                ),
            ],
        );
        assert_eq!(
            cgroup_available(tree.path(), LEAF, TOTAL),
            Some(10_000_000_000)
        );
    }

    #[test]
    fn cgroup_available_is_none_when_a_limited_ancestor_cannot_be_read() {
        let tree = dev_slice_tree();
        std::fs::remove_file(tree.path().join("dev.slice/memory.stat")).unwrap();
        assert_eq!(cgroup_available(tree.path(), LEAF, TOTAL), None);

        let tree = dev_slice_tree();
        cgroup_dir(tree.path(), "dev.slice", &[("memory.current", "lots\n")]);
        assert_eq!(cgroup_available(tree.path(), LEAF, TOTAL), None);
    }

    #[test]
    fn cgroup_available_is_none_without_a_v2_path() {
        let tree = dev_slice_tree();
        for proc_cgroup in [
            "12:memory:/dev.slice/run.scope/leaf\n",
            "0::dev.slice/run.scope/leaf\n",
            "garbage",
            "",
        ] {
            assert_eq!(
                cgroup_available(tree.path(), proc_cgroup, TOTAL),
                None,
                "{proc_cgroup:?}"
            );
        }
    }

    #[test]
    fn cgroup_available_is_none_without_a_limited_ancestor() {
        let tree = dev_slice_tree();
        cgroup_dir(tree.path(), "dev.slice", &[("memory.max", "max\n")]);
        assert_eq!(cgroup_available(tree.path(), LEAF, TOTAL), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_reports_anonymous_resident_memory_on_linux() {
        let facts = SysinfoProbe::new().facts();
        let anonymous = facts.process_rss().expect("Linux exposes RssAnon");
        assert!(anonymous > 0);
        assert!(anonymous <= facts.total_memory());
    }

    #[test]
    fn probing_this_machine_returns_a_nonzero_total() {
        let facts = SysinfoProbe::new().facts();
        assert_eq!(facts.origin(), FactsOrigin::Probed);
        assert!(facts.total_memory() > 0, "facts: {facts:?}");
        assert!(facts.logical_cores() >= 1);
    }

    #[test]
    fn the_os_description_carries_at_least_a_name_or_a_kernel_version() {
        let os = os_description();
        assert!(os.name.is_some() || os.kernel_version.is_some(), "{os:?}");
        for field in [&os.name, &os.os_version, &os.kernel_version] {
            assert!(field.as_deref() != Some(""), "{os:?}");
        }
    }

    #[test]
    fn fixed_facts_round_trips_every_accessor() {
        let facts = HostFacts::new(
            16_000_000_000,
            8_000_000_000,
            Some(4_000_000_000),
            Some(1_000_000_000),
            12,
        );
        let probe = FixedFacts(facts);
        let read = probe.facts();
        assert_eq!(read.total_memory(), 16_000_000_000);
        assert_eq!(read.available_memory(), 8_000_000_000);
        assert_eq!(read.cgroup_limit(), Some(4_000_000_000));
        assert_eq!(read.logical_cores(), 12);
        assert_eq!(read.origin(), FactsOrigin::Probed);
        assert_eq!(read.usable_memory(), 4_000_000_000);
        assert_eq!(read.usable_available(), 1_000_000_000);
    }

    #[test]
    fn cgroup_limit_at_or_above_total_reports_as_none() {
        let at_total = HostFacts::new(
            16_000_000_000,
            8_000_000_000,
            Some(16_000_000_000),
            Some(1_000_000_000),
            4,
        );
        assert_eq!(at_total.cgroup_limit(), None);
        assert_eq!(at_total.usable_memory(), 16_000_000_000);
        // cgroup_available is dropped with the limit, so usable_available
        // falls back to plain available_memory.
        assert_eq!(at_total.usable_available(), 8_000_000_000);

        let above_total = HostFacts::new(16_000_000_000, 8_000_000_000, Some(u64::MAX), None, 4);
        assert_eq!(above_total.cgroup_limit(), None);
    }

    #[test]
    fn below_total_cgroup_limit_is_kept() {
        let facts = HostFacts::new(
            16_000_000_000,
            8_000_000_000,
            Some(4_000_000_000),
            Some(500_000_000),
            4,
        );
        assert_eq!(facts.cgroup_limit(), Some(4_000_000_000));
        assert_eq!(facts.usable_memory(), 4_000_000_000);
        assert_eq!(facts.usable_available(), 500_000_000);
    }

    #[test]
    fn fallback_reports_fallback_origin_and_never_panics() {
        let facts = HostFacts::fallback();
        assert_eq!(facts.origin(), FactsOrigin::Fallback);
        assert_eq!(facts.total_memory(), 0);
        assert_eq!(facts.available_memory(), 0);
        assert_eq!(facts.cgroup_limit(), None);
        assert_eq!(facts.logical_cores(), 1);
        assert_eq!(facts.usable_memory(), 0);
        assert_eq!(facts.usable_available(), 0);
    }

    #[test]
    fn snapshot_is_cached_across_calls() {
        let first = snapshot();
        let second = snapshot();
        assert_eq!(first, second);
    }

    #[test]
    fn with_process_rss_round_trips() {
        let facts = HostFacts::new(16_000_000_000, 8_000_000_000, None, None, 4)
            .with_process_rss(Some(1_234));
        assert_eq!(facts.process_rss(), Some(1_234));
    }

    #[test]
    fn fallback_reports_no_process_rss() {
        assert_eq!(HostFacts::fallback().process_rss(), None);
    }

    #[test]
    fn live_sysinfo_probe_reports_a_nonzero_process_rss() {
        let facts = SysinfoProbe::new().facts();
        // Every platform sysinfo supports (Linux/macOS/Windows) reports the
        // current process form; a `None` here would be a platform finding
        // worth recording, not a failure to paper over.
        match facts.process_rss() {
            Some(rss) => assert!(rss > 0, "facts: {facts:?}"),
            None => {
                panic!("SysinfoProbe reported no process RSS on this platform; facts: {facts:?}")
            }
        }
    }
}
