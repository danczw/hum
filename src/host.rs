//! The reads of /proc and of Claude Code's config dir that agent and port
//! tracking need go through [`Host`], so tests run on [`MemHost`] without
//! real pids or temp dirs.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sysinfo::Pid;

/// The kernel state hum reads, injected so tests feed fixtures.
pub trait Host {
    /// `/proc/<pid>/stat`; None when unreadable, e.g. the process exited.
    fn stat(&self, pid: Pid) -> Option<Stat>;
    /// Raw `/proc/<pid>/environ`; None when unreadable, as another user's is.
    fn environ(&self, pid: Pid) -> Option<Vec<u8>>;
    /// The text of each TCP socket table, IPv4 and IPv6; an unreadable one
    /// is left out.
    fn tcp_tables(&self) -> Vec<String>;
    /// The socket inodes among `pid`'s fds; empty when its fd table is
    /// unreadable, as another user's is.
    fn socket_inodes(&self, pid: Pid) -> Vec<u64>;
    /// A file's text; None when missing or unreadable.
    fn read(&self, path: &Path) -> Option<String>;
    /// A file's bytes from `offset` on; None when missing or shorter than
    /// `offset`.
    fn read_from(&self, path: &Path, offset: u64) -> Option<Vec<u8>>;
    fn is_dir(&self, path: &Path) -> bool;
    /// The paths in `dir`, unsorted; None when it is unreadable.
    fn list(&self, dir: &Path) -> Option<Vec<PathBuf>>;
    fn times(&self, path: &Path) -> Option<Times>;
}

#[derive(Clone, Copy)]
pub struct Times {
    pub modified: SystemTime,
    /// Birth time; None where the filesystem does not keep it.
    pub created: Option<SystemTime>,
}

/// The fields hum uses from a `/proc/<pid>/stat` line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stat {
    /// Start time after boot, in clock ticks.
    pub start: u64,
    /// utime + stime + cutime + cstime in clock ticks: the process's own cpu
    /// plus that of the children it reaped.
    pub cpu: u64,
}

impl Stat {
    pub fn parse(line: &str) -> Option<Self> {
        let cpu = (14..=17)
            .map(|n| {
                // cutime and cstime are signed in the kernel
                let ticks: i64 = field(line, n)?.parse().ok()?;
                Some(u64::try_from(ticks).unwrap_or(0))
            })
            .sum::<Option<u64>>()?;
        Some(Self {
            start: field(line, 22)?.parse().ok()?,
            cpu,
        })
    }
}

/// Field `n` of a stat line, numbered from 1 as in proc(5), for `n` of 3 on;
/// None below. The comm in field 2 may hold spaces and `)`, so fields are
/// counted from the last `)`.
fn field(line: &str, n: usize) -> Option<&str> {
    let (_, rest) = line.rsplit_once(')')?;
    rest.split_whitespace().nth(n.checked_sub(3)?)
}

/// Reads the real /proc and filesystem. Linux only.
#[derive(Clone, Copy, Default)]
pub struct ProcHost;

impl Host for ProcHost {
    fn stat(&self, pid: Pid) -> Option<Stat> {
        Stat::parse(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }

    fn environ(&self, pid: Pid) -> Option<Vec<u8>> {
        fs::read(format!("/proc/{pid}/environ")).ok()
    }

    fn tcp_tables(&self) -> Vec<String> {
        ["/proc/net/tcp", "/proc/net/tcp6"]
            .into_iter()
            .filter_map(|table| fs::read_to_string(table).ok())
            .collect()
    }

    /// Fd links read `socket:[4296]`.
    fn socket_inodes(&self, pid: Pid) -> Vec<u64> {
        let Ok(fds) = fs::read_dir(format!("/proc/{pid}/fd")) else {
            return Vec::new();
        };
        fds.flatten()
            .filter_map(|fd| {
                let target = fs::read_link(fd.path()).ok()?;
                target
                    .to_str()?
                    .strip_prefix("socket:[")?
                    .strip_suffix(']')?
                    .parse()
                    .ok()
            })
            .collect()
    }

    fn read(&self, path: &Path) -> Option<String> {
        fs::read_to_string(path).ok()
    }

    fn read_from(&self, path: &Path, offset: u64) -> Option<Vec<u8>> {
        let mut file = fs::File::open(path).ok()?;
        if file.metadata().ok()?.len() < offset {
            return None;
        }
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn list(&self, dir: &Path) -> Option<Vec<PathBuf>> {
        let entries = fs::read_dir(dir).ok()?;
        Some(entries.filter_map(Result::ok).map(|e| e.path()).collect())
    }

    fn times(&self, path: &Path) -> Option<Times> {
        let meta = fs::metadata(path).ok()?;
        Some(Times {
            modified: meta.modified().ok()?,
            created: meta.created().ok(),
        })
    }
}

#[cfg(test)]
pub use mem::MemHost;

#[cfg(test)]
mod mem {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, HashMap};

    use super::*;

    /// Host state held in memory; anything not set reads as absent.
    #[derive(Default)]
    pub struct MemHost {
        pub stats: HashMap<Pid, Stat>,
        pub environs: HashMap<Pid, Vec<u8>>,
        /// (file, pid) of each per-pid read, e.g. `("environ", 12)`, in
        /// read order.
        pub reads: RefCell<Vec<(&'static str, u32)>>,
        /// (port, inode) of each LISTEN row on 127.0.0.1.
        pub listen: Vec<(u16, u64)>,
        pub sockets: HashMap<Pid, Vec<u64>>,
        /// Files by path, with their text and times; a dir exists while it
        /// holds a file.
        pub files: BTreeMap<PathBuf, (String, Times)>,
    }

    impl MemHost {
        /// Sets `pid`'s cpu to `ticks`, keeping its start time, else 0.
        pub fn cpu(&mut self, pid: u32, ticks: u64) {
            let stat = Stat { start: 0, cpu: 0 };
            self.stats.entry(Pid::from_u32(pid)).or_insert(stat).cpu = ticks;
        }

        /// Writes `text` to `path`, created and modified at `at`.
        pub fn file(&mut self, path: impl Into<PathBuf>, text: &str, at: SystemTime) {
            let times = Times {
                modified: at,
                created: Some(at),
            };
            self.files.insert(path.into(), (text.into(), times));
        }

        /// `pids` each hold socket `inode`, beside an unwanted one.
        pub fn hold(&mut self, inode: u64, pids: &[u32]) {
            for &pid in pids {
                self.sockets
                    .entry(Pid::from_u32(pid))
                    .or_default()
                    .extend([99, inode]);
            }
        }
    }

    impl Host for MemHost {
        fn stat(&self, pid: Pid) -> Option<Stat> {
            self.reads.borrow_mut().push(("stat", pid.as_u32()));
            self.stats.get(&pid).copied()
        }

        fn environ(&self, pid: Pid) -> Option<Vec<u8>> {
            self.reads.borrow_mut().push(("environ", pid.as_u32()));
            self.environs.get(&pid).cloned()
        }

        fn tcp_tables(&self) -> Vec<String> {
            let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode";
            let rows = self.listen.iter().map(|(port, inode)| {
                // the kernel prints the address word in host byte order
                let lo = u32::from_ne_bytes([127, 0, 0, 1]);
                format!("   0: {lo:08X}:{port:04X} 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 {inode} 1 0000000000000000 100 0 0 10 0")
            });
            vec![
                std::iter::once(header.to_string())
                    .chain(rows)
                    .collect::<Vec<_>>()
                    .join("\n"),
            ]
        }

        fn socket_inodes(&self, pid: Pid) -> Vec<u64> {
            self.sockets.get(&pid).cloned().unwrap_or_default()
        }

        fn read(&self, path: &Path) -> Option<String> {
            self.files.get(path).map(|(text, _)| text.clone())
        }

        fn read_from(&self, path: &Path, offset: u64) -> Option<Vec<u8>> {
            let (text, _) = self.files.get(path)?;
            text.as_bytes().get(offset as usize..).map(<[u8]>::to_vec)
        }

        fn is_dir(&self, path: &Path) -> bool {
            self.files.keys().any(|f| f != path && f.starts_with(path))
        }

        fn list(&self, dir: &Path) -> Option<Vec<PathBuf>> {
            if !self.is_dir(dir) {
                return None;
            }
            let mut found: Vec<PathBuf> = self
                .files
                .keys()
                .filter_map(|f| Some(dir.join(f.strip_prefix(dir).ok()?.components().next()?)))
                .collect();
            found.dedup();
            Some(found)
        }

        fn times(&self, path: &Path) -> Option<Times> {
            self.files.get(path).map(|&(_, times)| times)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stat line of `comm` with the given utime, stime, cutime and cstime,
    /// started at tick 100.
    fn line(comm: &str, [utime, stime, cutime, cstime]: [i64; 4]) -> String {
        format!(
            "42 ({comm}) S 1 42 42 0 -1 4194304 0 0 0 0 {utime} {stime} {cutime} {cstime} 20 0 1 0 100"
        )
    }

    #[test]
    fn cpu_adds_own_and_reaped_time() {
        let cpu = |l: String| Stat::parse(&l).map(|s| s.cpu);
        assert_eq!(cpu(line("sh", [1, 2, 30, 40])), Some(73));
        assert_eq!(cpu(line("sh", [1, 2, -3, 4])), Some(7));
    }

    #[test]
    fn reaped_child_time_reads_on_parent() {
        // the inner sh runs until its own stat reads 20 ticks; the outer one
        // reaps it between its two reads of its stat
        let burn = "while :; do set -- $(cat /proc/$$/stat); \
            [ $((${14} + ${15} + ${16} + ${17})) -ge 20 ] && break; done";
        let script = ["cat /proc/$$/stat; sh -c '", burn, "'; cat /proc/$$/stat"].concat();
        let out = std::process::Command::new("sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        let out = String::from_utf8(out.stdout).unwrap();
        let ticks: Vec<Option<u64>> = out.lines().map(|l| Some(Stat::parse(l)?.cpu)).collect();
        let [Some(before), Some(after)] = ticks[..] else {
            panic!("{out}");
        };
        assert!(after >= before + 20, "{ticks:?}");
    }

    #[test]
    fn comm_may_hold_spaces_and_parens() {
        assert_eq!(
            Stat::parse(&line("a) b", [1, 2, 3, 4])),
            Some(Stat {
                start: 100,
                cpu: 10
            })
        );
    }

    /// The one test of ProcHost's file reads; every caller runs on MemHost.
    #[test]
    fn proc_host_reads_files_with_full_paths_and_mtimes() {
        let dir = std::env::temp_dir().join(format!("hum-host-{}", std::process::id()));
        fs::create_dir_all(dir.join("sub")).unwrap();
        let file = dir.join("a.json");
        fs::write(&file, "{}").unwrap();
        let at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(at)
            .unwrap();
        let host = ProcHost;
        let mut listed = host.list(&dir).unwrap();
        listed.sort();
        let (read, times) = (host.read(&file), host.times(&file).map(|t| t.modified));
        let tails = [1, 2, 3].map(|offset| host.read_from(&file, offset));
        let is_dir = (host.is_dir(&dir.join("sub")), host.is_dir(&file));
        let file_listed = host.list(&file);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(listed, [file.clone(), dir.join("sub")]);
        assert_eq!(read.as_deref(), Some("{}"));
        assert_eq!(times, Some(at));
        assert_eq!(tails, [Some(b"}".to_vec()), Some(Vec::new()), None]);
        assert_eq!(is_dir, (true, false));
        assert!(file_listed.is_none());
    }

    #[test]
    fn short_or_garbage_line_is_none() {
        assert_eq!(Stat::parse("42 (sh) S 1 42"), None);
        assert_eq!(Stat::parse("garbage"), None);
        assert_eq!(field("42 (sh) S", 2), None);
    }
}
