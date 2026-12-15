//! VIper: what earlier sessions streamed, read into spare memory ahead.
//!
//! Windows keeps file data it has read in memory nobody else wants, and a
//! read it finds there never reaches the disk. After a restart of the PC
//! that memory is empty, so the first drive through every district waits for
//! the disk again. The parts of each streamed file a session reads are
//! marked here, kept across runs (`warm.bin` in the store's folder), and at
//! the next start those parts are read once, in the background, so that the
//! title's own reads find them in memory.
//!
//! - A file is marked by [`EXTENT`]s: the session that read it last, and how
//!   often it was read then. A mark costs one relaxed load, and a store only
//!   for the first [`MOST_HITS`] reads of an extent in a session.
//! - The title's files are known by path, size and time, so an updated game
//!   starts afresh. The decoded-result store only grows, and is known by its
//!   path alone.
//! - Nothing is allocated for the data: it stays Windows' own file cache,
//!   which gives the memory back the moment a program asks for it. The plan
//!   is at most half of the memory free at that time ([`budget`]), and
//!   nothing on PCs under [`LEAST_RAM_GIB`].
//! - The reads are low priority for the disk, made by one thread below the
//!   title's, which steps aside while a read of the title's runs.
//!
//! `LARP_WARM_GB` sets the most it reads, 0 turns it off.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// The bytes one mark stands for.
const EXTENT: u64 = 4 << 20;
/// The bytes of one read.
const CHUNK: usize = 1 << 20;
/// Reads of an extent counted in one session.
const MOST_HITS: u32 = 255;
/// Sessions after which an extent nobody read is forgotten.
const FORGET: u32 = 8;
const LEAST_RAM_GIB: u64 = 24;
const MOST_GIB: u64 = 24;
/// Files are opened one after another: the plan is made once no file came
/// for this long, so that it ranks them all together.
const SETTLE: Duration = Duration::from_millis(1500);
const SAVE_EVERY: Duration = Duration::from_secs(60);
/// How long one chunk waits for the title's reads at most.
const YIELDS: u32 = 20;
/// The most of one file that is marked.
const MOST_MARKED: u64 = 1 << 40;
const MAGIC: &[u8; 8] = b"VIPWARM1";

/// The bytes to read at most: what `LARP_WARM_GB` asks, else half of the
/// free memory, at most [`MOST_GIB`].
fn budget(asked: Option<u64>, total: u64, free: u64) -> u64 {
    match asked {
        Some(gib) => gib.saturating_mul(1 << 30).min(free / 4 * 3),
        None if total >> 30 < LEAST_RAM_GIB => 0,
        None => (free / 2).min(MOST_GIB << 30),
    }
}

fn mark(session: u16, hits: u32) -> u32 {
    u32::from(session) << 16 | hits
}

/// How many sessions ago `mark` was made, seen from `session`.
fn age(mark: u32, session: u16) -> u32 {
    u32::from(session.wrapping_sub((mark >> 16) as u16))
}

/// The marks of one file.
pub(super) struct Heat {
    session: u16,
    size: u64,
    time: u64,
    extents: Box<[AtomicU32]>,
    /// The marks changed since they were last saved.
    dirty: AtomicBool,
}

impl Heat {
    fn new(session: u16, size: u64, time: u64, room: u64) -> Self {
        let extents = (0..room.min(MOST_MARKED).div_ceil(EXTENT)).map(|_| AtomicU32::new(0)).collect();
        Self { session, size, time, extents, dirty: AtomicBool::new(false) }
    }

    /// Bytes `at..at + len` of the file were read or written.
    #[inline]
    pub(super) fn touch(&self, at: u64, len: u64) {
        if len == 0 {
            return;
        }
        let last = at.saturating_add(len - 1) / EXTENT;
        for i in at / EXTENT..=last {
            let Some(extent) = self.extents.get(i as usize) else { return };
            let old = extent.load(Relaxed);
            let hits = if (old >> 16) as u16 == self.session { old & 0xffff } else { 0 };
            if hits < MOST_HITS {
                // Two reads at once may count as one.
                extent.store(mark(self.session, hits + 1), Relaxed);
                if !self.dirty.load(Relaxed) {
                    self.dirty.store(true, Relaxed);
                }
            }
        }
    }

    fn marks(&self) -> Vec<(u32, u32)> {
        self.extents
            .iter()
            .enumerate()
            .map(|(i, e)| (i as u32, e.load(Relaxed)))
            .filter(|&(_, m)| m != 0 && age(m, self.session) <= FORGET)
            .collect()
    }
}

/// What the last session's file says of one file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Past {
    size: u64,
    time: u64,
    marks: Vec<(u32, u32)>,
}

fn encode(session: u16, files: &[(String, Past)]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend(session.to_le_bytes());
    out.extend((files.len() as u32).to_le_bytes());
    for (path, past) in files {
        out.extend((path.len() as u32).to_le_bytes());
        out.extend(path.as_bytes());
        out.extend(past.size.to_le_bytes());
        out.extend(past.time.to_le_bytes());
        out.extend((past.marks.len() as u32).to_le_bytes());
        for (i, m) in &past.marks {
            out.extend(i.to_le_bytes());
            out.extend(m.to_le_bytes());
        }
    }
    let crc = checksum(&out);
    out.extend(crc.to_le_bytes());
    out
}

fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// `None` for a file that is not whole and ours: the marks start afresh.
fn decode(bytes: &[u8]) -> Option<(u16, HashMap<String, Past>)> {
    let (body, crc) = bytes.split_last_chunk::<8>()?;
    if checksum(body) != u64::from_le_bytes(*crc) {
        return None;
    }
    let mut rest = body.strip_prefix(MAGIC)?;
    fn take<const N: usize>(rest: &mut &[u8]) -> Option<[u8; N]> {
        let (head, tail) = rest.split_first_chunk::<N>()?;
        *rest = tail;
        Some(*head)
    }
    let session = u16::from_le_bytes(take(&mut rest)?);
    let files = u32::from_le_bytes(take(&mut rest)?);
    let mut out = HashMap::new();
    for _ in 0..files {
        let len = u32::from_le_bytes(take(&mut rest)?) as usize;
        let path = std::str::from_utf8(rest.get(..len)?).ok()?.to_owned();
        rest = &rest[len..];
        let size = u64::from_le_bytes(take(&mut rest)?);
        let time = u64::from_le_bytes(take(&mut rest)?);
        let count = u32::from_le_bytes(take(&mut rest)?);
        let mut marks = Vec::new();
        for _ in 0..count {
            marks.push((u32::from_le_bytes(take(&mut rest)?), u32::from_le_bytes(take(&mut rest)?)));
        }
        out.insert(path, Past { size, time, marks });
    }
    Some((session, out))
}

/// A file to read ahead, with the marks earlier sessions left.
struct Job {
    file: std::fs::File,
    length: u64,
    marks: Vec<(u32, u32)>,
}

/// The extents to read, `(job, extent)`: the latest session's first, the
/// most read first within one, until `budget` bytes; then in file order, for
/// long reads.
fn plan(jobs: &[Job], session: u16, budget: u64) -> Vec<(usize, u32)> {
    let mut ranked: Vec<(u32, u32, usize, u32)> = jobs
        .iter()
        .enumerate()
        .flat_map(|(j, job)| {
            job.marks
                .iter()
                .filter(|&&(i, _)| u64::from(i) * EXTENT < job.length)
                .map(move |&(i, m)| (age(m, session), u32::MAX - (m & 0xffff), j, i))
        })
        .collect();
    ranked.sort_unstable();
    ranked.truncate((budget / EXTENT) as usize);
    let mut out: Vec<(usize, u32)> = ranked.into_iter().map(|(_, _, j, i)| (j, i)).collect();
    out.sort_unstable();
    out
}

struct State {
    path: PathBuf,
    session: u16,
    /// Files of earlier sessions not opened yet in this one.
    past: HashMap<String, Past>,
    files: HashMap<String, Arc<Heat>>,
    jobs: Vec<Job>,
    last_job: Instant,
}

struct Warm {
    state: Mutex<State>,
    wake: Condvar,
}

impl Warm {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

static WARM: OnceLock<Warm> = OnceLock::new();
/// Reads of the title's under way.
static READING: AtomicU32 = AtomicU32::new(0);
static READ_AHEAD: AtomicU64 = AtomicU64::new(0);

/// One read of the title's: the thread here waits meanwhile.
pub(super) struct Reading;

impl Reading {
    #[inline]
    pub(super) fn begin() -> Self {
        READING.fetch_add(1, Relaxed);
        Self
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        READING.fetch_sub(1, Relaxed);
    }
}

fn asked() -> Option<u64> {
    std::env::var("LARP_WARM_GB").ok()?.trim().parse().ok()
}

/// Keeps the marks in `dir` from now on. `memory` gives the PC's memory and
/// what of it is free, in bytes.
pub(super) fn open(dir: &Path, memory: fn() -> Option<(u64, u64)>) {
    let asked = asked();
    let Some((total, free)) = memory() else { return };
    if budget(asked, total, free) == 0 {
        tracing::info!(total_gb = total >> 30, "dstorage warm-up: off (little memory, or LARP_WARM_GB=0)");
        return;
    }
    let path = dir.join("warm.bin");
    let (session, past) = std::fs::read(&path).ok().and_then(|b| decode(&b)).unwrap_or_default();
    let state = State {
        path,
        // Never 0: an extent without a mark is 0.
        session: session.wrapping_add(1).max(1),
        past,
        files: HashMap::new(),
        jobs: Vec::new(),
        last_job: Instant::now(),
    };
    if WARM.set(Warm { state: Mutex::new(state), wake: Condvar::new() }).is_err() {
        return;
    }
    let Some(warm) = WARM.get() else { return };
    let started = std::thread::Builder::new()
        .name("dstorage warm".into())
        .spawn(move || run(warm, asked, memory));
    if let Err(error) = started {
        tracing::debug!(%error, "dstorage warm-up: no thread; nothing is read ahead");
    }
}

/// The marks of a file opened to be streamed from, and its earlier marks
/// queued to be read ahead through `reader`'s handle. `grows`: the store,
/// with room for that many bytes.
pub(super) fn opened(
    path: &str,
    size: u64,
    time: u64,
    grows: Option<u64>,
    reader: impl FnOnce() -> Option<std::fs::File>,
) -> Option<Arc<Heat>> {
    let warm = WARM.get()?;
    let mut state = warm.lock();
    if let Some(heat) = state.files.get(path)
        && (grows.is_some() || (heat.size == size && heat.time == time))
    {
        return Some(heat.clone());
    }
    let heat = Arc::new(Heat::new(state.session, size, time, grows.unwrap_or(size)));
    let past = state
        .past
        .remove(path)
        .filter(|p| grows.is_some() || (p.size == size && p.time == time));
    if let Some(past) = past {
        for &(i, m) in &past.marks {
            if let Some(extent) = heat.extents.get(i as usize) {
                extent.store(m, Relaxed);
            }
        }
        if !past.marks.is_empty()
            && let Some(file) = reader()
        {
            state.jobs.push(Job { file, length: size, marks: past.marks });
            state.last_job = Instant::now();
        }
    }
    state.files.insert(path.to_owned(), heat.clone());
    drop(state);
    warm.wake.notify_one();
    Some(heat)
}

fn run(warm: &'static Warm, asked: Option<u64>, memory: fn() -> Option<(u64, u64)>) {
    step_aside();
    let mut saved = Instant::now();
    let mut state = warm.lock();
    loop {
        let wait = if state.jobs.is_empty() {
            SAVE_EVERY.saturating_sub(saved.elapsed())
        } else {
            SETTLE.saturating_sub(state.last_job.elapsed())
        };
        if !wait.is_zero() {
            state = warm.wake.wait_timeout(state, wait).unwrap_or_else(|e| e.into_inner()).0;
            continue;
        }
        if !state.jobs.is_empty() {
            let jobs = std::mem::take(&mut state.jobs);
            let session = state.session;
            drop(state);
            let left = memory().map_or(0, |(total, free)| {
                let most = asked.unwrap_or(MOST_GIB).saturating_mul(1 << 30);
                budget(asked, total, free).min(most.saturating_sub(READ_AHEAD.load(Relaxed)))
            });
            let began = Instant::now();
            let extents = plan(&jobs, session, left);
            let bytes = read(&jobs, &extents);
            READ_AHEAD.fetch_add(bytes, Relaxed);
            tracing::info!(
                files = jobs.len(),
                mb = bytes >> 20,
                most_mb = left >> 20,
                seconds = began.elapsed().as_secs_f32(),
                "dstorage warm-up: what earlier sessions streamed is in memory"
            );
            state = warm.lock();
            continue;
        }
        saved = Instant::now();
        let path = state.path.clone();
        let bytes = snapshot(&state);
        drop(state);
        if let Some(bytes) = bytes
            && let Err(error) = save(&path, &bytes)
        {
            tracing::debug!(%error, "dstorage warm-up: the marks could not be saved");
        }
        state = warm.lock();
    }
}

/// The marks to save; `None` where none changed. Files this session did not
/// open keep theirs until they are old.
fn snapshot(state: &State) -> Option<Vec<u8>> {
    let mut changed = false;
    for heat in state.files.values() {
        changed |= heat.dirty.swap(false, Relaxed);
    }
    if !changed {
        return None;
    }
    let mut files: Vec<(String, Past)> = state
        .files
        .iter()
        .map(|(p, h)| (p.clone(), Past { size: h.size, time: h.time, marks: h.marks() }))
        .chain(state.past.iter().map(|(p, past)| {
            let mut past = past.clone();
            past.marks.retain(|&(_, m)| age(m, state.session) <= FORGET);
            (p.clone(), past)
        }))
        .filter(|(_, past)| !past.marks.is_empty())
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Some(encode(state.session, &files))
}

fn save(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Reads the planned extents and drops the bytes; how many were read. A file
/// that fails is left out from there on.
fn read(jobs: &[Job], extents: &[(usize, u32)]) -> u64 {
    let mut buffer = vec![0u8; CHUNK];
    let mut total = 0;
    let mut failed = None;
    for job in jobs {
        low_priority(&job.file);
    }
    for &(j, i) in extents {
        if failed == Some(j) {
            continue;
        }
        let job = &jobs[j];
        let start = u64::from(i) * EXTENT;
        let end = (start + EXTENT).min(job.length);
        let mut at = start;
        while at < end {
            for _ in 0..YIELDS {
                if READING.load(Relaxed) == 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let want = (end - at).min(CHUNK as u64) as usize;
            match read_at(&job.file, &mut buffer[..want], at) {
                Ok(0) => break,
                Ok(n) => {
                    at += n as u64;
                    total += n as u64;
                }
                Err(_) => {
                    failed = Some(j);
                    break;
                }
            }
        }
    }
    total
}

#[cfg(windows)]
fn read_at(file: &std::fs::File, out: &mut [u8], at: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, out, at)
}

#[cfg(not(windows))]
fn read_at(file: &std::fs::File, out: &mut [u8], at: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, out, at)
}

/// The disk serves the title's reads before this handle's.
#[cfg(windows)]
fn low_priority(file: &std::fs::File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_IO_PRIORITY_HINT_INFO, FileIoPriorityHintInfo, IoPriorityHintLow, SetFileInformationByHandle,
    };
    // Windows wants this structure on 8 bytes.
    #[repr(C, align(8))]
    struct Hint(FILE_IO_PRIORITY_HINT_INFO);
    let hint = Hint(FILE_IO_PRIORITY_HINT_INFO { PriorityHint: IoPriorityHintLow });
    // SAFETY: an open handle of ours, and the structure this class takes.
    unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileIoPriorityHintInfo,
            (&raw const hint).cast(),
            size_of::<FILE_IO_PRIORITY_HINT_INFO>() as u32,
        )
    };
}

#[cfg(not(windows))]
fn low_priority(_: &std::fs::File) {}

#[cfg(windows)]
fn step_aside() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
    // SAFETY: the pseudo-handle refers to this thread.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST) };
}

#[cfg(not(windows))]
fn step_aside() {}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn the_budget_is_half_of_the_free_memory_on_large_pcs_only() {
        assert_eq!(budget(None, 16 * GIB, 12 * GIB), 0);
        assert_eq!(budget(None, 48 * GIB, 40 * GIB), 20 * GIB);
        assert_eq!(budget(None, 128 * GIB, 110 * GIB), MOST_GIB * GIB);
        // Asked for: up to three quarters of what is free, 0 is off.
        assert_eq!(budget(Some(0), 48 * GIB, 40 * GIB), 0);
        assert_eq!(budget(Some(8), 16 * GIB, 12 * GIB), 8 * GIB);
        assert_eq!(budget(Some(64), 48 * GIB, 40 * GIB), 30 * GIB);
    }

    #[test]
    fn a_read_marks_every_extent_it_spans_and_none_past_the_file() {
        let heat = Heat::new(7, 10 * EXTENT, 0, 10 * EXTENT);
        heat.touch(0, 0);
        assert!(heat.marks().is_empty() && !heat.dirty.load(Relaxed));
        heat.touch(2 * EXTENT - 1, 2);
        heat.touch(9 * EXTENT, 5 * EXTENT);
        heat.touch(2 * EXTENT, 1);
        assert_eq!(heat.marks(), [(1, mark(7, 1)), (2, mark(7, 2)), (9, mark(7, 1))]);
        assert!(heat.dirty.load(Relaxed));
        for _ in 0..1000 {
            heat.touch(0, 1);
        }
        assert_eq!(heat.marks()[0], (0, mark(7, MOST_HITS)));
    }

    #[test]
    fn marks_survive_a_save_and_damage_starts_afresh() {
        let files = vec![
            ("a".to_owned(), Past { size: 5, time: 6, marks: vec![(0, mark(3, 9)), (4, mark(2, 1))] }),
            ("b".to_owned(), Past { size: 1, time: 2, marks: vec![] }),
        ];
        let bytes = encode(3, &files);
        let (session, back) = decode(&bytes).unwrap();
        assert_eq!((session, back), (3, files.into_iter().collect()));
        for i in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[i] ^= 1;
            assert!(decode(&damaged).is_none(), "byte {i}");
            assert!(decode(&bytes[..i]).is_none(), "cut at {i}");
        }
    }

    fn file(bytes: usize) -> std::fs::File {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "viper-warm-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Relaxed)
        ));
        std::fs::write(&path, vec![1u8; bytes]).unwrap();
        std::fs::File::open(path).unwrap()
    }

    fn job(length: u64, marks: &[(u32, u32)]) -> Job {
        Job { file: file(0), length, marks: marks.to_vec() }
    }

    #[test]
    fn the_latest_and_most_read_extents_win_the_budget() {
        let jobs = [
            job(10 * EXTENT, &[(0, mark(4, 200)), (1, mark(5, 1)), (2, mark(5, 9))]),
            // Extent 3 lies past the end: the file shrank.
            job(2 * EXTENT, &[(0, mark(5, 5)), (3, mark(5, 255))]),
        ];
        assert_eq!(plan(&jobs, 6, 0), []);
        assert_eq!(plan(&jobs, 6, 2 * EXTENT), [(0, 2), (1, 0)]);
        assert_eq!(plan(&jobs, 6, 3 * EXTENT), [(0, 1), (0, 2), (1, 0)]);
        assert_eq!(plan(&jobs, 6, 100 * EXTENT), [(0, 0), (0, 1), (0, 2), (1, 0)]);
    }

    #[test]
    fn sessions_are_compared_across_the_wrap() {
        assert_eq!(age(mark(u16::MAX, 1), 1), 2);
        assert_eq!(age(mark(5, 1), 5), 0);
    }

    #[test]
    fn the_planned_bytes_are_read_and_a_short_file_ends_quietly() {
        let bytes = EXTENT as usize + 5000;
        let whole = Job { file: file(bytes), length: bytes as u64, marks: vec![] };
        // Says it is longer than it is.
        let short = Job { file: file(10), length: EXTENT, marks: vec![] };
        assert_eq!(read(&[whole, short], &[(0, 0), (0, 1), (1, 0)]), bytes as u64 + 10);
    }

    #[test]
    fn old_marks_are_forgotten_and_unopened_files_keep_theirs() {
        let heat = Arc::new(Heat::new(20, EXTENT, 1, EXTENT));
        heat.touch(0, 1);
        let state = State {
            path: PathBuf::new(),
            session: 20,
            past: HashMap::from([
                ("old".to_owned(), Past { size: 1, time: 1, marks: vec![(0, mark(20 - FORGET as u16 - 1, 3))] }),
                ("kept".to_owned(), Past { size: 1, time: 1, marks: vec![(0, mark(19, 3))] }),
            ]),
            files: HashMap::from([("now".to_owned(), heat)]),
            jobs: Vec::new(),
            last_job: Instant::now(),
        };
        let (_, files) = decode(&snapshot(&state).unwrap()).unwrap();
        let mut names: Vec<_> = files.keys().map(String::as_str).collect();
        names.sort();
        assert_eq!(names, ["kept", "now"]);
        assert!(snapshot(&state).is_none(), "nothing changed since");
    }
}
