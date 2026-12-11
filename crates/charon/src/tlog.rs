//! Telemetry log in Mission Planner/QGC format: each frame prefixed by its receive time,
//! big-endian u64 microseconds since the Unix epoch.

use std::{
    collections::HashMap,
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::frame::{frames, parse_one};

/// A recording is cut into files of this size.
const ROTATE: u64 = 256 * 1024 * 1024;
/// After a file couldn't be made or written, its frames are dropped this long before the next try.
const RETRY: Duration = Duration::from_secs(10);
/// Frames waiting to be written; past this they are dropped and counted.
const QUEUE: usize = 8192;

pub struct Tlog {
    file: File,
    path: PathBuf,
}

impl Tlog {
    /// `<name>-<YYYYMMDD-HHMMSS>.tlog` in UTC; a second file in the same second gets `-1`, `-2`, ...
    /// An existing file is never truncated.
    pub fn create(dir: &Path, name: &str) -> io::Result<Tlog> {
        std::fs::create_dir_all(dir)?;
        let stamp = stamp(SystemTime::now());
        for n in 0..1000 {
            let file = if n == 0 { format!("{name}-{stamp}.tlog") } else { format!("{name}-{stamp}-{n}.tlog") };
            let path = dir.join(file);
            match File::create_new(&path) {
                Ok(file) => return Ok(Tlog { file, path }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "too many tlogs in one second"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// One write per datagram, so a crash loses at most the datagram in flight. Returns the bytes written.
    pub fn write(&mut self, datagram: &[u8], at: SystemTime) -> io::Result<u64> {
        let us = (at.duration_since(UNIX_EPOCH).unwrap_or_default().as_micros() as u64).to_be_bytes();
        let mut buf = Vec::with_capacity(datagram.len() + 16);
        for f in frames(datagram) {
            buf.extend_from_slice(&us);
            buf.extend_from_slice(f.bytes);
        }
        self.file.write_all(&buf)?;
        Ok(buf.len() as u64)
    }
}

/// `20261211-072000` for a time, in UTC.
fn stamp(at: SystemTime) -> String {
    let secs = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // days since 1970 to a civil date (Howard Hinnant's algorithm)
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// How much may pile up in the folder: the oldest of Charon's own `.tlog` files go first.
#[derive(Debug, Clone, PartialEq)]
pub struct Limits {
    pub dir: PathBuf,
    pub max_files: usize,
    pub max_total_bytes: u64,
}

/// Deletes the oldest tlogs Charon made until there is room for one more within the limits. Files in `keep` (the
/// ones being written) stay.
pub fn prune(limits: &Limits, keep: &[PathBuf]) {
    let Ok(entries) = std::fs::read_dir(&limits.dir) else { return };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(ours))
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            Some((meta.modified().ok()?, meta.len(), e.path()))
        })
        .collect();
    files.sort();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    let mut count = files.len();
    for (_, len, path) in files {
        if count < limits.max_files && total <= limits.max_total_bytes {
            break;
        }
        if keep.contains(&path) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            tracing::info!("tlog limit reached, deleted {}", path.display());
            total -= len;
            count -= 1;
        }
    }
}

/// Whether a file name is one [`Tlog::create`] makes: `<name>-YYYYMMDD-HHMMSS.tlog` or `...-HHMMSS-<n>.tlog`.
/// Other programs' tlogs in the same folder are not Charon's to delete.
fn ours(file: &str) -> bool {
    let Some(stem) = file.strip_suffix(".tlog") else { return false };
    let digits =
        |s: &str, n: std::ops::RangeInclusive<usize>| n.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    let mut parts = stem.rsplit('-').peekable();
    // the counter of a second file in the same second
    parts.next_if(|p| digits(p, 1..=3));
    let (time, date, name) = (parts.next(), parts.next(), parts.next());
    time.is_some_and(|t| digits(t, 6..=6)) && date.is_some_and(|d| digits(d, 8..=8)) && name.is_some()
}

/// Name -> the file being written and its size.
type Files = Arc<Mutex<HashMap<Arc<str>, (PathBuf, u64)>>>;

/// Writes tlogs for any number of names on a thread of its own, so the routing path never waits for a disk.
/// A name's file is made when its first frame arrives.
pub struct Recorder {
    tx: mpsc::SyncSender<(Arc<str>, Vec<u8>, SystemTime)>,
    dropped: Arc<AtomicU64>,
    files: Files,
    pub limits: Limits,
}

impl Recorder {
    pub fn start(limits: Limits) -> Recorder {
        let (tx, rx) = mpsc::sync_channel::<(Arc<str>, Vec<u8>, SystemTime)>(QUEUE);
        let files = Files::default();
        let (shown, lim) = (files.clone(), limits.clone());
        std::thread::Builder::new()
            .name("charon-tlog".into())
            .spawn(move || {
                let mut open: HashMap<Arc<str>, (Tlog, u64)> = HashMap::new();
                // names whose file couldn't be made or written, and when to try again: a full disk must not
                // turn into a new empty file and a warning for every frame
                let mut failed: HashMap<Arc<str>, Instant> = HashMap::new();
                // ends when the Recorder, the only sender, is dropped
                for (name, data, at) in rx {
                    if failed.get(&name).is_some_and(|until| Instant::now() < *until) {
                        continue;
                    }
                    if open.get(&name).is_some_and(|(_, written)| *written >= ROTATE) {
                        open.remove(&name);
                    }
                    if !open.contains_key(&name) {
                        let keep: Vec<PathBuf> = open.values().map(|(t, _)| t.path().to_path_buf()).collect();
                        prune(&lim, &keep);
                        match Tlog::create(&lim.dir, &name) {
                            Ok(t) => {
                                tracing::info!("{name}: recording to {}", t.path().display());
                                open.insert(name.clone(), (t, 0));
                            }
                            Err(e) => {
                                if failed.insert(name.clone(), Instant::now() + RETRY).is_none() {
                                    tracing::warn!("{name}: can't record to {}: {e}", lim.dir.display());
                                }
                                continue;
                            }
                        }
                    }
                    let Some((tlog, written)) = open.get_mut(&name) else { continue };
                    match tlog.write(&data, at) {
                        Ok(n) => {
                            *written += n;
                            failed.remove(&name);
                            shown.lock().unwrap().insert(name, (tlog.path().to_path_buf(), *written));
                        }
                        Err(e) => {
                            if failed.insert(name.clone(), Instant::now() + RETRY).is_none() {
                                tracing::warn!("{name}: tlog write failed: {e}");
                            }
                            if let Some((tlog, 0)) = open.remove(&name) {
                                // nothing ever got into it: don't leave an empty file to count against the limits
                                let _ = std::fs::remove_file(tlog.path());
                            }
                            shown.lock().unwrap().remove(&name);
                        }
                    }
                }
            })
            .expect("spawn tlog thread");
        Recorder { tx, dropped: Arc::default(), files, limits }
    }

    /// Queues frames for `name`'s file; never waits.
    pub fn write(&self, name: &Arc<str>, data: Vec<u8>) {
        if self.tx.try_send((name.clone(), data, SystemTime::now())).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Frames that couldn't be queued because the disk was too slow.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// The file each name is being written to, and its size so far.
    pub fn files(&self) -> Vec<(String, PathBuf, u64)> {
        let mut out: Vec<_> =
            self.files.lock().unwrap().iter().map(|(n, (p, len))| (n.to_string(), p.clone(), *len)).collect();
        out.sort();
        out
    }
}

pub fn read(bytes: &[u8]) -> Vec<(u64, &[u8])> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 8 < bytes.len() {
        let us = u64::from_be_bytes(bytes[i..i + 8].try_into().unwrap());
        let Some(f) = parse_one(&bytes[i + 8..]) else {
            break;
        };
        out.push((us, f.bytes));
        i += 8 + f.bytes.len();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::testutil::heartbeat;
    use std::time::Duration;

    #[test]
    fn write_then_read_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = Tlog::create(dir.path(), "fc").unwrap();
        let at = UNIX_EPOCH + Duration::from_micros(1_700_000_000_000_123);
        let mut two = heartbeat(1, 1, 1, 2, 3);
        two.extend(heartbeat(2, 1, 1, 2, 3));
        log.write(&two, at).unwrap();
        let bytes = std::fs::read(log.path()).unwrap();
        let entries = read(&bytes);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, 1_700_000_000_000_123);
        assert_eq!(entries[1].1, &heartbeat(2, 1, 1, 2, 3)[..]);
    }

    #[test]
    fn names_files_by_endpoint_and_utc_time() {
        assert_eq!(stamp(UNIX_EPOCH + Duration::from_secs(1_796_973_600)), "20261211-072000");
        assert_eq!(stamp(UNIX_EPOCH + Duration::from_secs(951_782_399)), "20000228-235959");
        assert_eq!(stamp(UNIX_EPOCH + Duration::from_secs(951_782_400)), "20000229-000000");
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (Tlog::create(dir.path(), "fc").unwrap(), Tlog::create(dir.path(), "fc").unwrap());
        assert_ne!(a.path(), b.path());
        assert!(a.path().file_name().unwrap().to_str().unwrap().starts_with("fc-20"));
    }

    #[test]
    fn prune_deletes_the_oldest_first_and_spares_open_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, age: u64| {
            let path = dir.path().join(name);
            std::fs::write(&path, [0u8; 100]).unwrap();
            let f = File::options().write(true).open(&path).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(age)).unwrap();
            path
        };
        let (old, mid, new) = (
            file("a-20261211-070000.tlog", 300),
            file("b-c-20261211-070001-2.tlog", 200),
            file("c-20261211-070002.tlog", 100),
        );
        // not ours: another program's logs in the same folder, older than everything
        let others = [
            file("notes.txt", 999),
            file("2026-12-11 07-20-00.tlog", 999),
            file("flight.TLOG", 999),
            file("x-1.tlog", 999),
        ];
        let limits = |max_files, max_total_bytes| Limits { dir: dir.path().into(), max_files, max_total_bytes };
        prune(&limits(10, 10_000), &[]);
        assert!(old.exists(), "within both limits: nothing goes");
        prune(&limits(3, 10_000), &[]);
        assert!(!old.exists() && mid.exists(), "room for one more file");
        prune(&limits(10, 150), std::slice::from_ref(&mid));
        assert!(mid.exists() && !new.exists(), "over the size limit; the open file stays");
        prune(&limits(0, 0), &[]);
        assert!(!mid.exists() && others.iter().all(|o| o.exists()), "only what Charon recorded is ever deleted");
    }

    #[test]
    fn recorder_writes_each_name_to_its_own_file() {
        let dir = tempfile::tempdir().unwrap();
        let rec = Recorder::start(Limits { dir: dir.path().into(), max_files: 10, max_total_bytes: 1 << 30 });
        let (a, b): (Arc<str>, Arc<str>) = ("A".into(), "B".into());
        rec.write(&a, heartbeat(1, 1, 1, 2, 3));
        rec.write(&b, heartbeat(1, 2, 1, 2, 3));
        rec.write(&a, heartbeat(2, 1, 1, 2, 3));
        let until = std::time::Instant::now() + Duration::from_secs(2);
        while rec.files().iter().map(|f| f.2).sum::<u64>() < 3 * 29 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let files = rec.files();
        assert_eq!(files.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), ["A", "B"]);
        assert_eq!(read(&std::fs::read(&files[0].1).unwrap()).len(), 2);
        assert_eq!(read(&std::fs::read(&files[1].1).unwrap()).len(), 1);
        assert_eq!(rec.dropped(), 0);
    }

    #[test]
    fn read_stops_at_truncated_tail() {
        let mut bytes = 5u64.to_be_bytes().to_vec();
        bytes.extend(heartbeat(1, 1, 1, 2, 3));
        bytes.extend(6u64.to_be_bytes());
        bytes.extend(&heartbeat(2, 1, 1, 2, 3)[..4]);
        assert_eq!(read(&bytes).len(), 1);
    }
}
