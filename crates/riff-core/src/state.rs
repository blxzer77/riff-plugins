//! Generic on-disk state primitives for short-lived `riff` invocations:
//! session-id resolution, sidecar `.lock` exclusive locking, atomic
//! temp-file + rename persistence, merge helpers, and retention pruning.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Serialize, de::DeserializeOwned};

/// The window that stands in for a session when the host gives no id
/// (design 2.4): calls from one working directory in the same 6-hour slot
/// share a budget.
pub const CWD_WINDOW: Duration = Duration::from_secs(6 * 60 * 60);

/// Session ids hosts export to every shell command they run. Codex sets
/// `CODEX_SESSION_ID` and Antigravity sets `ANTIGRAVITY_CONVERSATION_ID`.
/// `CODEX_SESSION_ID` comes first so a Codex process launched inside an
/// Antigravity session still uses its own session id.
pub const HOST_SESSION_VARS: [&str; 2] = ["CODEX_SESSION_ID", "ANTIGRAVITY_CONVERSATION_ID"];

/// Session and gate state files untouched for this long are deleted on prune.
pub const SESSION_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub fn state_dir() -> PathBuf {
    crate::home::riff_home().join("state")
}

pub fn sessions_dir() -> PathBuf {
    state_dir().join("sessions")
}

pub fn gates_dir() -> PathBuf {
    state_dir().join("gates")
}

pub fn heavy_job_lock_path() -> PathBuf {
    heavy_job_slot_lock_path(0)
}

/// Returns the lock path for heavy-job slot `slot` inside `dir`:
/// slot `0` uses the legacy `heavy-job.lock` filename; slots `1..=7` use
/// `heavy-job-slot-<slot>.lock`.
pub fn heavy_job_slot_lock_path_in(dir: &Path, slot: usize) -> PathBuf {
    if slot == 0 {
        dir.join("heavy-job.lock")
    } else {
        dir.join(format!("heavy-job-slot-{slot}.lock"))
    }
}

/// Returns `$RIFF_HOME/state/heavy-job.lock` (slot `0`) or
/// `$RIFF_HOME/state/heavy-job-slot-<slot>.lock` (slot `>= 1`).
pub fn heavy_job_slot_lock_path(slot: usize) -> PathBuf {
    heavy_job_slot_lock_path_in(&state_dir(), slot)
}

/// Host-wide exclusive lock pool (`$RIFF_HOME/state/heavy-job.lock`, plus
/// `heavy-job-slot-1.lock` .. `heavy-job-slot-(N-1).lock` when `max_slots > 1`)
/// that bounds concurrent heavy build/verification workloads across sessions
/// and worktrees. Released automatically on drop (or by the OS kernel on exit).
pub struct HeavyJobLock {
    file: File,
    path: PathBuf,
    slot: usize,
    contended: bool,
}

impl HeavyJobLock {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn slot(&self) -> usize {
        self.slot
    }

    pub fn was_contended(&self) -> bool {
        self.contended
    }

    /// Acquires `$RIFF_HOME/state/heavy-job.lock`, invoking `on_wait` once if
    /// another process currently holds the lock before blocking until free.
    pub fn acquire(on_wait: impl FnOnce(&Path)) -> std::io::Result<Self> {
        Self::acquire_slot(1, on_wait)
    }

    /// Acquires one slot from a host-wide pool of `max_slots` (clamped `1..=8`)
    /// heavy-job locks under `$RIFF_HOME/state/`.
    ///
    /// - When `max_slots <= 1`, locks `$RIFF_HOME/state/heavy-job.lock` directly.
    /// - When `max_slots > 1`, polls non-blocking `try_lock` across slots
    ///   `0..slots` (`heavy-job.lock`, `heavy-job-slot-1.lock`, ...,
    ///   `heavy-job-slot-(N-1).lock`), invoking `on_wait` once if all slots are
    ///   occupied and sleeping 100ms between polls until a slot becomes free.
    pub fn acquire_slot<F>(max_slots: usize, on_wait: F) -> std::io::Result<Self>
    where
        F: FnOnce(&Path),
    {
        Self::acquire_slot_in(&state_dir(), max_slots, on_wait)
    }

    /// Directory-scoped variant of [`Self::acquire_slot`], useful for isolated
    /// pools and deterministic tests.
    pub fn acquire_slot_in<F>(dir: &Path, max_slots: usize, on_wait: F) -> std::io::Result<Self>
    where
        F: FnOnce(&Path),
    {
        let slots = max_slots.clamp(1, 8);
        if slots == 1 {
            return Self::acquire_at(heavy_job_slot_lock_path_in(dir, 0), on_wait);
        }

        crate::home::ensure_private_dir(dir)?;
        let mut on_wait = Some(on_wait);
        let mut contended = false;

        loop {
            for slot in 0..slots {
                let path = heavy_job_slot_lock_path_in(dir, slot);
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&path)?;
                set_private(&path);

                match file.try_lock() {
                    Ok(()) => {
                        return Ok(Self {
                            file,
                            path,
                            slot,
                            contended,
                        });
                    }
                    Err(std::fs::TryLockError::WouldBlock) => continue,
                    Err(std::fs::TryLockError::Error(err)) => return Err(err),
                }
            }

            contended = true;
            if let Some(cb) = on_wait.take() {
                let slot0 = heavy_job_slot_lock_path_in(dir, 0);
                cb(&slot0);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn acquire_at(path: PathBuf, on_wait: impl FnOnce(&Path)) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            crate::home::ensure_private_dir(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        set_private(&path);

        let contended = match file.try_lock() {
            Ok(()) => false,
            Err(std::fs::TryLockError::WouldBlock) => {
                on_wait(&path);
                file.lock()?;
                true
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        };
        Ok(Self {
            file,
            path,
            slot: 0,
            contended,
        })
    }
}

impl Drop for HeavyJobLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Parses `MemAvailable` from Linux `/proc/meminfo` text (in KiB).
pub fn parse_proc_meminfo_available_kb(contents: &str) -> Option<u64> {
    for line in contents.lines() {
        let Some(rest) = line.strip_prefix("MemAvailable:") else {
            continue;
        };
        let num_str = rest.split_whitespace().next()?;
        if let Ok(kb) = num_str.parse::<u64>() {
            return Some(kb);
        }
    }
    None
}

/// Returns host available memory in bytes on Linux (`/proc/meminfo`), or `None`
/// on platforms without `/proc/meminfo`.
pub fn available_memory_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let contents = std::fs::read_to_string("/proc/meminfo").ok()?;
        parse_proc_meminfo_available_kb(&contents).map(|kb| kb.saturating_mul(1024))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Result of checking available host memory against `min_free_mem_gb`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryCheckOutcome {
    Ok,
    RecoveredAfterWait { waited_ms: u64, available_gb: u64 },
    BelowThresholdProceeded { waited_ms: u64, available_gb: u64 },
}

const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;

/// Waits up to `max_wait` for available host memory to reach `min_free_mem_gb`,
/// calling `on_wait(available_gb, min_free_mem_gb)` once if initially below.
pub fn wait_for_free_memory(
    min_free_mem_gb: u64,
    max_wait: Duration,
    on_wait: impl FnOnce(u64, u64),
) -> MemoryCheckOutcome {
    wait_for_free_memory_with(
        min_free_mem_gb,
        max_wait,
        Duration::from_millis(500),
        available_memory_bytes,
        on_wait,
    )
}

pub fn wait_for_free_memory_with(
    min_free_mem_gb: u64,
    max_wait: Duration,
    poll_interval: Duration,
    mut read_avail_bytes: impl FnMut() -> Option<u64>,
    on_wait: impl FnOnce(u64, u64),
) -> MemoryCheckOutcome {
    if min_free_mem_gb == 0 {
        return MemoryCheckOutcome::Ok;
    }
    let min_bytes = min_free_mem_gb.saturating_mul(BYTES_PER_GIB);
    let Some(initial) = read_avail_bytes() else {
        return MemoryCheckOutcome::Ok;
    };
    if initial >= min_bytes {
        return MemoryCheckOutcome::Ok;
    }

    on_wait(initial / BYTES_PER_GIB, min_free_mem_gb);
    let start = std::time::Instant::now();
    let mut last_bytes = initial;

    while start.elapsed() < max_wait {
        let remaining = max_wait.saturating_sub(start.elapsed());
        std::thread::sleep(poll_interval.min(remaining));
        let Some(avail) = read_avail_bytes() else {
            return MemoryCheckOutcome::Ok;
        };
        last_bytes = avail;
        if avail >= min_bytes {
            return MemoryCheckOutcome::RecoveredAfterWait {
                waited_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                available_gb: avail / BYTES_PER_GIB,
            };
        }
    }

    MemoryCheckOutcome::BelowThresholdProceeded {
        waited_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
        available_gb: last_bytes / BYTES_PER_GIB,
    }
}

/// Which session a command belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionId(String);

impl SessionId {
    /// `--session`, then `RIFF_SESSION`, then a session id the host puts in
    /// every shell command's environment ([`HOST_SESSION_VARS`]), then the
    /// cwd window.
    pub fn resolve(explicit: Option<&str>, cwd: &Path, now: SystemTime) -> Self {
        let from_env = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let named = explicit
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .or_else(|| from_env("RIFF_SESSION"))
            .or_else(|| HOST_SESSION_VARS.iter().find_map(|name| from_env(name)));
        match named {
            Some(name) => Self(format!("s-{}", short_hash(name.as_bytes()))),
            None => Self::cwd_window(cwd, now),
        }
    }

    pub fn cwd_window(cwd: &Path, now: SystemTime) -> Self {
        let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let slot =
            now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / CWD_WINDOW.as_secs();
        Self(format!(
            "cwd-{}-{slot}",
            short_hash(cwd.to_string_lossy().as_bytes())
        ))
    }

    /// File-name-safe by construction: a fixed prefix plus hex.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Host session ids and workspace paths may contain anything; only a hex digest
/// is used in state file names so no input can escape its state subdirectory.
pub fn short_hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)[..12]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A JSON file read and written under an exclusive sidecar lock, held until drop.
pub struct Locked<T> {
    lock: File,
    path: PathBuf,
    pub value: T,
}

pub fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

pub fn lock_file(lock_path: &Path) -> std::io::Result<File> {
    if let Some(parent) = lock_path.parent() {
        crate::home::ensure_private_dir(parent)?;
    }
    const ATTEMPTS: usize = 8;
    let mut attempt = 0;
    loop {
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        set_private(lock_path);
        lock.lock()?;
        attempt += 1;
        if is_file_at(&lock, lock_path) || attempt == ATTEMPTS {
            return Ok(lock);
        }
    }
}

#[cfg(unix)]
fn is_file_at(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_file_at(_file: &File, path: &Path) -> bool {
    path.exists()
}

impl<T: Serialize + DeserializeOwned + Default> Locked<T> {
    /// Locks `path` (through `<path>.lock`) and deserializes it, returning
    /// `T::default()` if missing, empty, or corrupt.
    pub fn open(path: PathBuf) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            crate::home::ensure_private_dir(parent)?;
        }
        let lock = lock_file(&lock_path(&path))?;
        let value = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Ok(Self { lock, path, value })
    }

    /// Writes `value` atomically (temp file + rename) while keeping the lock held.
    pub fn store(&self) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(&self.value).map_err(std::io::Error::other)?;
        let temp = self
            .path
            .with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&temp, bytes)?;
        set_private(&temp);
        std::fs::rename(&temp, &self.path)
    }
}

impl<T> Drop for Locked<T> {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

pub fn set_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Read a JSON file without acquiring its lock (`T::default()` on missing/invalid).
pub fn peek_json<T: DeserializeOwned + Default>(path: &Path) -> T {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

pub fn merge_by_key<T, K: PartialEq>(
    stored: Vec<T>,
    base: &[T],
    ours: Vec<T>,
    key: impl Fn(&T) -> K,
    updated: impl Fn(&T) -> u64,
) -> Vec<T> {
    let mut merged = stored;
    for entry in ours {
        let untouched = base
            .iter()
            .any(|loaded| key(loaded) == key(&entry) && updated(loaded) == updated(&entry));
        if untouched {
            continue;
        }
        match merged
            .iter()
            .position(|existing| key(existing) == key(&entry))
        {
            Some(index) if updated(&entry) >= updated(&merged[index]) => merged[index] = entry,
            Some(_) => {}
            None => merged.push(entry),
        }
    }
    merged
}

/// Deletes JSON state files older than `retention` together with their `.lock`
/// files, never touching `current` or any file whose lock is currently held.
pub fn prune_state_dir(dir: &Path, current: &str, retention: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(retention)
        .unwrap_or(UNIX_EPOCH);
    let is_old = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|m| m.modified())
            .is_ok_and(|modified| modified < cutoff)
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_lock = path.extension().is_some_and(|ext| ext == "lock");
        let data = if is_lock {
            path.with_extension("")
        } else {
            path.clone()
        };
        if data.file_stem().and_then(|s| s.to_str()) == Some(current) {
            continue;
        }
        if is_lock && data.exists() {
            continue;
        }
        if !is_old(&path) {
            continue;
        }
        let lpath = lock_path(&data);
        match File::open(&lpath) {
            Ok(lock) => {
                if lock.try_lock().is_ok() {
                    let _ = std::fs::remove_file(&data);
                    let _ = std::fs::remove_file(&lpath);
                }
            }
            Err(_) => {
                let _ = std::fs::remove_file(&data);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    struct DummyState {
        items: Vec<String>,
    }

    #[test]
    fn named_sessions_hash_and_unnamed_ones_fall_into_a_cwd_window() {
        let cwd = Path::new("/");
        let t0 = UNIX_EPOCH + Duration::from_secs(10 * CWD_WINDOW.as_secs() + 5);
        let a = SessionId::resolve(Some("../../etc/passwd"), cwd, t0);
        assert!(a.as_str().starts_with("s-"));
        assert!(a.as_str()[2..].bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(a, SessionId::resolve(Some(" ../../etc/passwd "), cwd, t0));
        assert_ne!(a, SessionId::resolve(Some("other"), cwd, t0));

        let w = SessionId::cwd_window(cwd, t0);
        assert_eq!(w, SessionId::cwd_window(cwd, t0 + Duration::from_secs(60)));
        assert_ne!(w, SessionId::cwd_window(cwd, t0 + CWD_WINDOW));
        assert_ne!(w, SessionId::cwd_window(Path::new("/tmp"), t0));
    }

    #[test]
    fn a_host_session_variable_names_the_same_session_as_the_flag() {
        use crate::test_env::{EnvVarGuard, TEST_ENV_LOCK};
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cwd = Path::new("/");
        let now = SystemTime::now();
        let _riff = EnvVarGuard::unset("RIFF_SESSION");
        let _codex = EnvVarGuard::unset("CODEX_SESSION_ID");
        let _agy = EnvVarGuard::unset("ANTIGRAVITY_CONVERSATION_ID");
        let window = SessionId::resolve(None, cwd, now);
        assert!(window.as_str().starts_with("cwd-"));
        {
            let _agy = EnvVarGuard::set("ANTIGRAVITY_CONVERSATION_ID", "agy-conv-1");
            assert_eq!(
                SessionId::resolve(None, cwd, now),
                SessionId::resolve(Some("agy-conv-1"), cwd, now)
            );
            let _codex = EnvVarGuard::set("CODEX_SESSION_ID", "019a-thread");
            assert_eq!(
                SessionId::resolve(None, cwd, now),
                SessionId::resolve(Some("019a-thread"), cwd, now)
            );
            let _riff = EnvVarGuard::set("RIFF_SESSION", "mine");
            assert_eq!(
                SessionId::resolve(None, cwd, now),
                SessionId::resolve(Some("mine"), cwd, now)
            );
            assert_eq!(
                SessionId::resolve(Some("flag"), cwd, now),
                SessionId::resolve(Some("flag"), Path::new("/tmp"), now)
            );
        }
        assert_eq!(SessionId::resolve(None, cwd, now), window);
    }

    #[test]
    fn a_corrupt_file_reads_as_default_and_is_replaced_on_store() {
        let dir = crate::test_env::scratch_dir("state-corrupt");
        let path = dir.join("x.json");
        std::fs::write(&path, b"{not json").unwrap();
        let mut locked = Locked::<DummyState>::open(path.clone()).unwrap();
        assert_eq!(locked.value, DummyState::default());
        locked.value.items = vec!["https://a.example/".into()];
        locked.store().unwrap();
        drop(locked);
        let reread = Locked::<DummyState>::open(path).unwrap();
        assert_eq!(reread.value.items, ["https://a.example/"]);
    }

    #[test]
    fn the_lock_is_exclusive_until_drop() {
        let dir = crate::test_env::scratch_dir("state-lock");
        let path = dir.join("x.json");
        let held = Locked::<DummyState>::open(path.clone()).unwrap();
        let other = File::open(lock_path(&path)).unwrap();
        assert!(other.try_lock().is_err());
        drop(held);
        assert!(other.try_lock().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_lock_file_that_was_deleted_or_recreated_is_no_longer_the_one_at_its_path() {
        let dir = crate::test_env::scratch_dir("state-lock-identity");
        let path = dir.join("x.json.lock");
        let open = lock_file(&path).unwrap();
        assert!(is_file_at(&open, &path));
        std::fs::remove_file(&path).unwrap();
        assert!(!is_file_at(&open, &path), "deleted");
        std::fs::write(&path, b"").unwrap();
        assert!(
            !is_file_at(&open, &path),
            "another file under the same name"
        );
        let again = lock_file(&path).unwrap();
        assert!(is_file_at(&again, &path));
    }

    #[test]
    fn a_store_does_not_let_a_second_holder_in() {
        use std::sync::mpsc;
        let dir = crate::test_env::scratch_dir("state-lock-store");
        let path = dir.join("x.json");
        let held = Locked::<DummyState>::open(path.clone()).unwrap();
        held.store().unwrap();
        let (entered, waiting) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let second = Locked::<DummyState>::open(path).unwrap();
            entered.send(()).unwrap();
            drop(second);
        });
        assert!(
            waiting.recv_timeout(Duration::from_millis(200)).is_err(),
            "a second holder got the lock while the first still held it"
        );
        drop(held);
        waiting
            .recv_timeout(Duration::from_secs(30))
            .expect("the waiter gets the lock once the holder drops");
        waiter.join().unwrap();
    }

    #[test]
    fn old_sessions_are_pruned_with_their_locks_unless_current_or_running() {
        let dir = crate::test_env::scratch_dir("state-prune");
        let data = |name: &str| dir.join(format!("{name}.json"));
        let old = SystemTime::now() - SESSION_RETENTION - Duration::from_secs(60);
        let age = |path: &Path| {
            let file = File::options().write(true).open(path).unwrap();
            file.set_modified(old).unwrap();
        };
        for name in ["s-idle", "s-running", "s-current", "s-fresh"] {
            let locked = Locked::<DummyState>::open(data(name)).unwrap();
            locked.store().unwrap();
        }
        for name in ["s-idle", "s-running", "s-current"] {
            age(&data(name));
            age(&lock_path(&data(name)));
        }
        let orphan = lock_path(&data("s-orphan"));
        std::fs::write(&orphan, b"").unwrap();
        age(&orphan);

        let running = Locked::<DummyState>::open(data("s-running")).unwrap();
        prune_state_dir(&dir, "s-current", SESSION_RETENTION);
        drop(running);

        let mut left = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        left.sort();
        assert_eq!(
            left,
            [
                "s-current.json",
                "s-current.json.lock",
                "s-fresh.json",
                "s-fresh.json.lock",
                "s-running.json",
                "s-running.json.lock",
            ]
        );
    }

    #[test]
    fn heavy_job_lock_serializes_waiters_and_reports_contention() {
        use std::sync::mpsc;

        let dir = crate::test_env::scratch_dir("state-heavy-lock");
        let lpath = dir.join("heavy-job.lock");
        let mut first_waited = false;
        let held = HeavyJobLock::acquire_at(lpath.clone(), |_| first_waited = true).unwrap();
        assert!(!first_waited);
        assert!(!held.was_contended());

        let (wait_tx, wait_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let guard = HeavyJobLock::acquire_at(lpath, |_| {
                wait_tx.send(true).unwrap();
            })
            .unwrap();
            done_tx.send(guard.was_contended()).unwrap();
            drop(guard);
        });

        assert!(
            wait_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("waiter should observe contention")
        );
        assert!(
            done_rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "waiter must remain blocked while first lock is held"
        );
        drop(held);
        assert!(
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("waiter acquires lock once released")
        );
        waiter.join().unwrap();
    }

    #[test]
    fn proc_meminfo_parser_and_memory_backpressure_behave_deterministically() {
        let sample = "\
MemTotal:       32768000 kB
MemFree:         2048000 kB
MemAvailable:   12582912 kB
Buffers:          512000 kB
";
        assert_eq!(parse_proc_meminfo_available_kb(sample), Some(12_582_912));
        assert_eq!(parse_proc_meminfo_available_kb("MemTotal: 100 kB\n"), None);

        // Above threshold -> returns Ok immediately with zero wait callback.
        let mut warned = false;
        let ok = wait_for_free_memory_with(
            4,
            Duration::from_millis(50),
            Duration::from_millis(5),
            || Some(8 * BYTES_PER_GIB),
            |_, _| warned = true,
        );
        assert_eq!(ok, MemoryCheckOutcome::Ok);
        assert!(!warned);

        // Starts below threshold, recovers on second read.
        let mut calls = 0usize;
        let mut wait_args = None;
        let recovered = wait_for_free_memory_with(
            8,
            Duration::from_millis(200),
            Duration::from_millis(5),
            || {
                calls += 1;
                if calls == 1 {
                    Some(2 * BYTES_PER_GIB)
                } else {
                    Some(10 * BYTES_PER_GIB)
                }
            },
            |avail, req| wait_args = Some((avail, req)),
        );
        assert_eq!(wait_args, Some((2, 8)));
        assert!(matches!(
            recovered,
            MemoryCheckOutcome::RecoveredAfterWait {
                available_gb: 10,
                ..
            }
        ));

        // Stays below threshold -> proceeds with warning outcome after bounded wait.
        let low = wait_for_free_memory_with(
            16,
            Duration::from_millis(25),
            Duration::from_millis(5),
            || Some(3 * BYTES_PER_GIB),
            |_, _| {},
        );
        assert!(matches!(
            low,
            MemoryCheckOutcome::BelowThresholdProceeded {
                available_gb: 3,
                ..
            }
        ));
    }

    #[test]
    fn heavy_job_lock_pool_allows_two_concurrent_slots_and_blocks_third_until_drop() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;

        let dir = crate::test_env::scratch_dir("state-heavy-pool-2");

        // Slot 0 and Slot 1 both acquire immediately without contention.
        let mut wait0 = false;
        let guard0 = HeavyJobLock::acquire_slot_in(&dir, 2, |_| wait0 = true).unwrap();
        assert!(!wait0);
        assert!(!guard0.was_contended());
        assert_eq!(guard0.slot(), 0);
        assert_eq!(guard0.path(), dir.join("heavy-job.lock"));

        let mut wait1 = false;
        let guard1 = HeavyJobLock::acquire_slot_in(&dir, 2, |_| wait1 = true).unwrap();
        assert!(!wait1);
        assert!(!guard1.was_contended());
        assert_eq!(guard1.slot(), 1);
        assert_eq!(guard1.path(), dir.join("heavy-job-slot-1.lock"));

        // 3rd holder must block, firing `on_wait` exactly once, until one drops.
        let wait_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let wait_calls_bg = std::sync::Arc::clone(&wait_calls);
        let (wait_tx, wait_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let dir_bg = dir.clone();

        let third = std::thread::spawn(move || {
            let guard2 = HeavyJobLock::acquire_slot_in(&dir_bg, 2, |_| {
                wait_calls_bg.fetch_add(1, Ordering::SeqCst);
                let _ = wait_tx.send(true);
            })
            .unwrap();
            done_tx
                .send((
                    guard2.slot(),
                    guard2.was_contended(),
                    guard2.path().to_path_buf(),
                ))
                .unwrap();
            drop(guard2);
        });

        assert!(
            wait_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("3rd waiter should report contention")
        );
        assert!(
            done_rx.recv_timeout(Duration::from_millis(250)).is_err(),
            "3rd holder must remain blocked while both slots are held"
        );
        assert_eq!(
            wait_calls.load(Ordering::SeqCst),
            1,
            "on_wait must fire only once across multiple poll cycles"
        );

        // Dropping slot 1 unblocks the 3rd holder into slot 1.
        drop(guard1);
        let (slot2, contended2, path2) = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("3rd holder should acquire slot once slot 1 drops");
        assert_eq!(slot2, 1);
        assert!(contended2);
        assert_eq!(path2, dir.join("heavy-job-slot-1.lock"));

        drop(guard0);
        third.join().unwrap();
    }

    #[test]
    fn heavy_job_lock_clamps_slots_and_preserves_legacy_filename_for_single_slot() {
        let dir = crate::test_env::scratch_dir("state-heavy-pool-clamp");

        // 0 clamps to 1 -> legacy `heavy-job.lock`
        let g = HeavyJobLock::acquire_slot_in(&dir, 0, |_| {}).unwrap();
        assert_eq!(g.slot(), 0);
        assert_eq!(g.path(), dir.join("heavy-job.lock"));
        drop(g);

        // 99 clamps to 8 -> holds 8 simultaneous slots (0..=7)
        let mut guards = Vec::new();
        for expected_slot in 0..8 {
            let guard = HeavyJobLock::acquire_slot_in(&dir, 99, |_| {
                panic!("slot {expected_slot} should be free");
            })
            .unwrap();
            assert_eq!(guard.slot(), expected_slot);
            assert_eq!(
                guard.path(),
                heavy_job_slot_lock_path_in(&dir, expected_slot)
            );
            guards.push(guard);
        }
        // Verify slot 8 file was never created.
        assert!(!dir.join("heavy-job-slot-8.lock").exists());
        drop(guards);
    }
}
