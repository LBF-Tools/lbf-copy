// SPDX-License-Identifier: MIT
//! The copy engine. Integrity rules:
//! * a file is written to `<name>.lbfpartial` and only renamed into place after it is complete
//!   (and verified, when verification is on) — an interrupted copy never leaves a truncated file
//!   under the real name, and "overwrite" never destroys the old file before the new one is good;
//! * a move deletes the source only after the destination is complete (and verified) and on the disk;
//! * a file is never replaced by itself, and a job never replaces a file it has written itself;
//! * moves within a volume are plain renames (no data is rewritten).
//!
//! All paths are used in their `\\?\` form, so long names and names ending in a dot work everywhere.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io::Read;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::*;
use windows::core::{BOOL, PCWSTR};

pub const PARTIAL_EXT: &str = "lbfpartial";
const NO_BUFFERING_FROM: u64 = 256 << 20;
const CHUNK: usize = 1 << 20;
const PAGE: usize = 4096;
/// Files up to this size are copied and compared several at once: opening a new file costs far more than reading it.
const SMALL: u64 = 1 << 20;
pub const GROUP: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Conflict {
    /// Keep the existing file.
    #[default]
    Skip,
    Overwrite,
    /// Copy as "name (2).ext".
    Rename,
    /// Overwrite only when the source is newer.
    NewerOnly,
    /// Overwrite when size or modification time differ.
    IfDifferent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    #[default]
    Copy,
    Move,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobSpec {
    pub op: Op,
    pub sources: Vec<PathBuf>,
    pub dest: PathBuf,
    pub conflict: Conflict,
    pub verify: bool,
}

impl JobSpec {
    /// How often each byte is counted in the progress: once for copying, once for comparing.
    pub fn weight(&self) -> u64 {
        if self.verify { 2 } else { 1 }
    }
}

/// Shared live state of a running job (read by the UI).
#[derive(Default)]
pub struct Progress {
    pub total_bytes: AtomicU64,
    pub done_bytes: AtomicU64,
    pub total_files: AtomicU64,
    pub done_files: AtomicU64,
    /// The files are still being counted.
    pub counting: AtomicBool,
    pub current: Mutex<String>,
    pub cancel: AtomicBool,
    /// 0 running, 1 paused.
    pub paused: AtomicU8,
    pub pause_cv: (Mutex<()>, Condvar),
}

impl Progress {
    pub fn set_paused(&self, on: bool) {
        self.paused.store(on as u8, Ordering::Relaxed);
        self.pause_cv.1.notify_all();
    }

    fn wait_if_paused(&self) {
        let mut g = self.pause_cv.0.lock().unwrap_or_else(|e| e.into_inner());
        while self.paused.load(Ordering::Relaxed) == 1 && !self.cancelled() {
            g = self.pause_cv.1.wait_timeout(g, Duration::from_millis(200)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// What went wrong with a file (the window translates it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    NotFound,
    InsideItself,
    LinkNotFollowed,
    /// The destination, or a part of it, is a file.
    NotAFolder,
    /// A folder has the name the file should get.
    FolderInTheWay,
    Differs,
    /// Moved, but the source changed meanwhile and was kept.
    Changed,
    /// Copied, but the source could not be removed.
    SourceLeft(String),
    DiskFull,
    DestGone,
    SourceGone,
    Cancelled,
    Os(String),
}

impl Problem {
    fn io(e: &std::io::Error) -> Problem {
        match e.raw_os_error() {
            Some(39 | 112) => Problem::DiskFull,
            _ if e.kind() == std::io::ErrorKind::NotFound => Problem::NotFound,
            _ => Problem::Os(e.to_string()),
        }
    }

    fn win(e: &windows::core::Error) -> Problem {
        match win32(e) {
            39 | 112 => Problem::DiskFull,
            _ => Problem::Os(e.message()),
        }
    }
}

/// The Win32 code inside an HRESULT.
fn win32(e: &windows::core::Error) -> u32 {
    e.code().0 as u32 & 0xFFFF
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub copied: u64,
    pub skipped: u64,
    pub verified: u64,
    pub errors: Vec<(PathBuf, Problem)>,
    pub cancelled: bool,
}

/// What the journal has to know.
pub enum Event<'a> {
    /// This unfinished file is about to be written.
    Partial(&'a Path),
    /// A source is finished: where it is now, or nothing when it was skipped.
    Done(&'a Path, Option<&'a Path>),
}

/// Sources finished by an earlier run of the same job.
pub type Finished = HashMap<PathBuf, Option<PathBuf>>;

struct Item {
    src: PathBuf,
    dst: PathBuf,
    size: u64,
    modified: u64,
    /// Index of the source it belongs to.
    root: usize,
}

struct Dir {
    src: PathBuf,
    dst: PathBuf,
}

/// The `\\?\` form of an absolute path.
pub fn verbatim(p: &Path) -> PathBuf {
    let raw: Vec<u16> = p.as_os_str().encode_wide().collect();
    let starts = |s: &str| raw.len() >= s.len() && s.encode_utf16().eq(raw[..s.len()].iter().copied());
    if starts(r"\\?\") || starts(r"\\.\") {
        return p.to_path_buf();
    }
    let plain = p.is_absolute() && !raw.contains(&(b'/' as u16)) && !p.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir));
    let full = if plain { p.to_path_buf() } else { std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()) };
    let raw: Vec<u16> = full.as_os_str().encode_wide().collect();
    let (prefix, rest) = if raw.starts_with(&[b'\\' as u16, b'\\' as u16]) { (r"\\?\UNC\", &raw[2..]) } else { (r"\\?\", &raw[..]) };
    let mut out: Vec<u16> = prefix.encode_utf16().collect();
    out.extend_from_slice(rest);
    PathBuf::from(OsString::from_wide(&out))
}

/// The usual form of a path, for people and for the journal.
pub fn plain(p: &Path) -> PathBuf {
    let raw: Vec<u16> = p.as_os_str().encode_wide().collect();
    let strip = |s: &str| raw.strip_prefix(s.encode_utf16().collect::<Vec<u16>>().as_slice());
    if let Some(rest) = strip(r"\\?\UNC\") {
        let mut out = vec![b'\\' as u16; 2];
        out.extend_from_slice(rest);
        return PathBuf::from(OsString::from_wide(&out));
    }
    strip(r"\\?\").map_or_else(|| p.to_path_buf(), |rest| PathBuf::from(OsString::from_wide(rest)))
}

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain([0]).collect()
}

/// Metadata of the file itself (links are not followed); nothing when it does not exist.
fn lookup(p: &Path) -> std::io::Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(p) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// What makes a file itself, whatever path leads to it. Size and time are included because not every network drive
/// has unique file numbers.
fn identity(p: &Path) -> Option<[u64; 4]> {
    let w = wide(p);
    let mut i = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: NUL-terminated path; the handle is closed before returning.
    unsafe {
        let h = CreateFileW(
            PCWSTR(w.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .ok()?;
        let r = GetFileInformationByHandle(h, &mut i);
        let _ = CloseHandle(h);
        r.ok()?;
    }
    let two = |h: u32, l: u32| ((h as u64) << 32) | l as u64;
    let index = two(i.nFileIndexHigh, i.nFileIndexLow);
    (index != 0).then_some([
        i.dwVolumeSerialNumber as u64,
        index,
        two(i.nFileSizeHigh, i.nFileSizeLow),
        two(i.ftLastWriteTime.dwHighDateTime, i.ftLastWriteTime.dwLowDateTime),
    ])
}

/// Whether both paths lead to the same file or folder.
fn same(a: &Path, b: &Path) -> bool {
    matches!((identity(a), identity(b)), (Some(x), Some(y)) if x == y)
        || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

/// Whether `p` is `folder` or somewhere below it.
fn inside(p: &Path, folder: &Path) -> bool {
    p.ancestors().any(|a| a == folder || same(a, folder))
}

fn key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

/// "name (2).ext", or the next number nobody has.
fn free_name(p: &Path, folder: bool) -> PathBuf {
    let whole = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let (stem, ext) = match whole.rfind('.') {
        Some(i) if i > 0 && !folder => whole.split_at(i),
        _ => (whole.as_str(), ""),
    };
    (2u64..).map(|n| p.with_file_name(format!("{stem} ({n}){ext}"))).find(|c| matches!(lookup(c), Ok(None))).unwrap_or_else(|| p.to_path_buf())
}

/// The name a source gets in the destination. Whole drives become a folder "Label (E)".
fn name_of(src: &Path) -> Option<OsString> {
    if let Some(n) = src.file_name() {
        return Some(n.to_os_string());
    }
    let Some(Component::Prefix(p)) = src.components().next() else { return None };
    match p.kind() {
        Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
            let root = lbf_win::wide(&format!(r"{}:\", d as char));
            let mut label = [0u16; 261];
            // SAFETY: NUL-terminated root path and a buffer of the size the call expects at most.
            let _ = unsafe { GetVolumeInformationW(PCWSTR(root.as_ptr()), Some(&mut label), None, None, None, None) };
            let label: String =
                String::from_utf16_lossy(&label).trim_end_matches('\0').chars().map(|c| if r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
            Some(if label.trim().is_empty() { format!("Drive {}", d as char) } else { format!("{} ({})", label.trim(), d as char) }.into())
        }
        Prefix::UNC(_, share) | Prefix::VerbatimUNC(_, share) => Some(share.to_os_string()),
        _ => None,
    }
}

/// Folders Windows keeps on every drive for itself.
fn belongs_to_windows(name: &std::ffi::OsStr) -> bool {
    name.eq_ignore_ascii_case("$RECYCLE.BIN") || name.eq_ignore_ascii_case("System Volume Information")
}

/// Lists all files and folders of one source.
fn walk(src: PathBuf, target: PathBuf, root: usize, progress: &Progress, items: &mut Vec<Item>, dirs: &mut Vec<Dir>, report: &mut Report) {
    let whole_drive = src.file_name().is_none();
    let mut stack = vec![(src, target)];
    while let Some((s, d)) = stack.pop() {
        if progress.cancelled() {
            return;
        }
        let top = whole_drive && dirs.is_empty();
        dirs.push(Dir { src: s.clone(), dst: d.clone() });
        let entries = match std::fs::read_dir(&s) {
            Ok(rd) => rd,
            Err(e) => {
                report.errors.push((s, Problem::io(&e)));
                continue;
            }
        };
        for e in entries {
            let e = match e {
                Ok(e) => e,
                Err(e) => {
                    report.errors.push((s.clone(), Problem::io(&e)));
                    break;
                }
            };
            if top && belongs_to_windows(&e.file_name()) {
                continue;
            }
            let (sp, dp) = (e.path(), d.join(e.file_name()));
            match e.metadata() {
                Ok(m) if m.file_type().is_symlink() => report.errors.push((sp, Problem::LinkNotFollowed)),
                Ok(m) if m.is_dir() => stack.push((sp, dp)),
                Ok(m) => {
                    items.push(Item { size: m.len(), modified: m.last_write_time(), src: sp, dst: dp, root });
                    progress.total_files.store(items.len() as u64, Ordering::Relaxed);
                }
                Err(e) => report.errors.push((sp, Problem::io(&e))),
            }
        }
    }
}

struct CbCtx<'a> {
    progress: &'a Progress,
    base: u64,
}

unsafe extern "system" fn on_progress(
    _total: i64,
    transferred: i64,
    _ss: i64,
    _st: i64,
    _n: u32,
    _r: LPPROGRESS_ROUTINE_CALLBACK_REASON,
    _a: HANDLE,
    _b: HANDLE,
    data: *const core::ffi::c_void,
) -> COPYPROGRESSROUTINE_PROGRESS {
    // SAFETY: `data` is the CbCtx passed to CopyFileExW, alive for the call.
    let ctx = unsafe { &*(data as *const CbCtx) };
    ctx.progress.done_bytes.store(ctx.base + transferred as u64, Ordering::Relaxed);
    ctx.progress.wait_if_paused();
    if ctx.progress.cancelled() { PROGRESS_CANCEL } else { PROGRESS_CONTINUE }
}

fn copy_one(src: &Path, partial: &Path, size: u64, progress: &Progress) -> Result<(), Problem> {
    let ctx = CbCtx { progress, base: progress.done_bytes.load(Ordering::Relaxed) };
    let mut flags = COPY_FILE_FAIL_IF_EXISTS;
    if size >= NO_BUFFERING_FROM {
        flags |= COPY_FILE_NO_BUFFERING;
    }
    let mut cancel = BOOL(0);
    let (ws, wd) = (wide(src), wide(partial));
    // SAFETY: NUL-terminated paths; the callback context outlives the synchronous call.
    unsafe { CopyFileExW(PCWSTR(ws.as_ptr()), PCWSTR(wd.as_ptr()), Some(on_progress), Some(&ctx as *const _ as *const _), Some(&mut cancel), flags) }
        .map_err(|e| Problem::win(&e))
}

fn rename(from: &Path, to: &Path, replace: bool) -> windows::core::Result<()> {
    let (wf, wt) = (wide(from), wide(to));
    let flags = if replace { MOVEFILE_WRITE_THROUGH | MOVEFILE_REPLACE_EXISTING } else { MOVEFILE_WRITE_THROUGH };
    // SAFETY: NUL-terminated paths.
    unsafe { MoveFileExW(PCWSTR(wf.as_ptr()), PCWSTR(wt.as_ptr()), flags) }
}

/// Like `rename`, but also replaces a read-only file.
fn put_in_place(from: &Path, to: &Path, replace: bool) -> windows::core::Result<()> {
    let first = rename(from, to, replace);
    if replace
        && first.as_ref().is_err_and(|e| win32(e) == 5)
        && let Ok(Some(m)) = lookup(to)
        && !m.is_dir()
        && m.file_attributes() & FILE_ATTRIBUTE_READONLY.0 != 0
        && set_attributes(to, m.file_attributes() & !FILE_ATTRIBUTE_READONLY.0)
    {
        let second = rename(from, to, true);
        if second.is_err() {
            set_attributes(to, m.file_attributes());
        }
        return second;
    }
    first
}

fn set_attributes(p: &Path, a: u32) -> bool {
    let w = wide(p);
    // SAFETY: NUL-terminated path.
    unsafe { SetFileAttributesW(PCWSTR(w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(a)) }.is_ok()
}

/// Deletes a file or an empty folder, also a read-only one.
fn remove(p: &Path, folder: bool) -> std::io::Result<()> {
    let go = || if folder { std::fs::remove_dir(p) } else { std::fs::remove_file(p) };
    go().or_else(|e| {
        let Ok(Some(m)) = lookup(p) else { return Err(e) };
        let a = m.file_attributes();
        if a & FILE_ATTRIBUTE_READONLY.0 == 0 || !set_attributes(p, a & !FILE_ATTRIBUTE_READONLY.0) {
            return Err(e);
        }
        go().inspect_err(|_| {
            set_attributes(p, a);
        })
    })
}

/// Fills as much of `buf` as the file still has.
fn fill(f: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Compares two files byte by byte. The copy is read from the disk itself, not from the memory of Windows, wherever
/// the drive allows that.
pub fn identical(src: &Path, copy: &Path, progress: &Progress) -> Result<bool, Problem> {
    let base = progress.done_bytes.load(Ordering::Relaxed);
    match compare(src, copy, true, progress, base) {
        Err(Problem::Os(_) | Problem::NotFound) => compare(src, copy, false, progress, base),
        r => r,
    }
}

fn compare(src: &Path, copy: &Path, from_disk: bool, progress: &Progress, base: u64) -> Result<bool, Problem> {
    let io = |e: std::io::Error| Problem::io(&e);
    let open = |p: &Path, flags: FILE_FLAGS_AND_ATTRIBUTES| std::fs::OpenOptions::new().read(true).custom_flags(flags.0).open(p).map_err(io);
    let mut a = open(src, FILE_FLAG_SEQUENTIAL_SCAN)?;
    let mut b = open(copy, if from_disk { FILE_FLAG_NO_BUFFERING } else { FILE_FLAG_SEQUENTIAL_SCAN })?;
    let size = a.metadata().map_err(io)?.len();
    if b.metadata().map_err(io)?.len() != size {
        return Ok(false);
    }
    let chunk = CHUNK.min((size as usize).next_multiple_of(PAGE).max(PAGE));
    let (mut x, mut y) = (vec![0u8; chunk], vec![0u8; chunk + PAGE]);
    let start = y.as_ptr().align_offset(PAGE);
    let y = &mut y[start..start + chunk];
    let mut done = 0u64;
    while done < size {
        progress.wait_if_paused();
        if progress.cancelled() {
            return Err(Problem::Cancelled);
        }
        let want = (size - done).min(chunk as u64) as usize;
        if fill(&mut a, &mut x[..want]).map_err(io)? != want {
            return Ok(false);
        }
        // Unbuffered reads need whole sectors, so the last one asks for more than there is.
        let got = if from_disk { b.read(y).map_err(io)? } else { fill(&mut b, &mut y[..want]).map_err(io)? };
        if got < want {
            // A short read in the middle: the next one would not start at a sector.
            return if from_disk { Err(Problem::Os(String::new())) } else { Ok(false) };
        }
        if x[..want] != y[..want] {
            return Ok(false);
        }
        done += want as u64;
        progress.done_bytes.store(base + done, Ordering::Relaxed);
    }
    Ok(true)
}

/// Writes and checks the unfinished file.
fn write(it: &Item, partial: &Path, spec: &JobSpec, progress: &Progress) -> Result<(), Problem> {
    copy_one(&it.src, partial, it.size, progress)?;
    if spec.op == Op::Move
        && let Ok(f) = std::fs::OpenOptions::new().write(true).open(partial)
    {
        // The source is about to be deleted: the copy has to survive a power cut.
        f.sync_all().map_err(|e| Problem::io(&e))?;
    }
    if spec.verify && !identical(&it.src, partial, progress)? {
        return Err(Problem::Differs);
    }
    Ok(())
}

/// Name of the unfinished file. Usually `<name>.lbfpartial`; another one when that is too long or needed for a real file.
fn partial_name(dst: &Path, real: &HashSet<String>) -> PathBuf {
    let mut name = dst.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{PARTIAL_EXT}"));
    let p = dst.with_file_name(&name);
    if name.encode_wide().count() <= 255 && !real.contains(&key(&p)) {
        return p;
    }
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    key(dst).hash(&mut h);
    dst.with_file_name(format!("~{:016x}.{PARTIAL_EXT}", h.finish()))
}

/// Files this job has put into the destination itself. They are never replaced by a later file of the same job.
#[derive(Default)]
struct Ours {
    files: HashSet<String>,
    folders: Vec<String>,
}

impl Ours {
    fn has(&self, p: &Path) -> bool {
        let k = key(p);
        self.files.contains(&k) || self.folders.iter().any(|f| k.strip_prefix(f.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('\\')))
    }
}

/// Runs a job to completion (or cancellation). Blocking; call from a worker thread.
pub fn run(spec: &JobSpec, progress: &Arc<Progress>, already: &Finished, on_event: &mut dyn FnMut(Event)) -> Report {
    run_with(spec, progress, already, on_event, true)
}

/// `renames`: whether moves may rename. Off in tests that need the way between two drives.
pub fn run_with(spec: &JobSpec, progress: &Progress, already: &Finished, on_event: &mut dyn FnMut(Event), mut renames: bool) -> Report {
    let mut report = Report::default();
    let moving = spec.op == Op::Move;
    let dest = verbatim(&spec.dest);
    let weight = spec.weight();
    let mut ours = Ours::default();
    ours.files.extend(already.values().flatten().map(|p| key(&verbatim(p))));

    // 1. Look at every source before anything is touched.
    let mut sources = Vec::new();
    for s in &spec.sources {
        let src = verbatim(s);
        let meta = match lookup(&src) {
            Ok(Some(m)) => m,
            // Moved by an earlier run.
            Ok(None) if moving && already.contains_key(s) => {
                report.skipped += 1;
                continue;
            }
            Ok(None) => {
                report.errors.push((s.clone(), Problem::NotFound));
                continue;
            }
            Err(e) => {
                report.errors.push((s.clone(), Problem::io(&e)));
                continue;
            }
        };
        let link = meta.file_type().is_symlink();
        if link && !moving {
            report.errors.push((s.clone(), Problem::LinkNotFollowed));
            continue;
        }
        if meta.is_dir() && !link && inside(&dest, &src) {
            report.errors.push((s.clone(), Problem::InsideItself));
            continue;
        }
        let Some(name) = name_of(&src) else {
            report.errors.push((s.clone(), Problem::NotFound));
            continue;
        };
        let mut target = dest.join(name);
        if meta.is_dir() && same(&src, &target) {
            if moving || spec.conflict != Conflict::Rename {
                report.skipped += 1;
                continue;
            }
            target = free_name(&target, true);
        }
        sources.push((src, target, meta, link));
    }
    if sources.is_empty() {
        return report;
    }
    if let Err(e) = std::fs::create_dir_all(&dest) {
        let is_file = dest.ancestors().any(|a| std::fs::metadata(a).is_ok_and(|m| !m.is_dir()));
        report.errors.push((spec.dest.clone(), if is_file { Problem::NotAFolder } else { Problem::io(&e) }));
        return report;
    }

    // 2. Whole files and folders that can be moved by renaming them; the rest is listed.
    progress.counting.store(true, Ordering::Relaxed);
    let (mut items, mut dirs) = (Vec::new(), Vec::new());
    for (root, (src, target, meta, link)) in sources.iter().enumerate() {
        if progress.cancelled() {
            break;
        }
        if moving && (renames || *link) && matches!(lookup(target), Ok(None)) && src.file_name().is_some() {
            match rename(src, target, false) {
                Ok(()) => {
                    report.copied += 1;
                    let k = key(target);
                    if meta.is_dir() {
                        ours.folders.push(k);
                    } else {
                        ours.files.insert(k);
                    }
                    on_event(Event::Done(&plain(src), Some(&plain(target))));
                    continue;
                }
                Err(e) => renames &= win32(&e) != 17, // another drive
            }
        }
        if *link {
            report.errors.push((plain(src), Problem::LinkNotFollowed));
        } else if meta.is_dir() {
            walk(src.clone(), target.clone(), root, progress, &mut items, &mut dirs, &mut report);
        } else {
            items.push(Item { src: src.clone(), dst: target.clone(), size: meta.len(), modified: meta.last_write_time(), root });
        }
    }
    progress.total_files.store(items.len() as u64, Ordering::Relaxed);
    progress.total_bytes.store(items.iter().map(|i| i.size * weight).sum(), Ordering::Relaxed);
    progress.counting.store(false, Ordering::Relaxed);

    // 3. Folders. What belongs into a folder that cannot be made is not tried.
    let mut missing: HashSet<PathBuf> = HashSet::new();
    for d in &dirs {
        if progress.cancelled() {
            break;
        }
        if d.dst.parent().is_some_and(|p| missing.contains(p)) {
            missing.insert(d.dst.clone());
            continue;
        }
        let new = matches!(lookup(&d.dst), Ok(None));
        if let Err(e) = std::fs::create_dir_all(&d.dst) {
            let in_the_way = std::fs::metadata(&d.dst).is_ok_and(|m| !m.is_dir());
            report.errors.push((plain(&d.src), if in_the_way { Problem::NotAFolder } else { Problem::io(&e) }));
            missing.insert(d.dst.clone());
        } else if new
            && d.src.file_name().is_some()
            && let Ok(Some(m)) = lookup(&d.src)
        {
            let a = m.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_READONLY).0;
            if a != 0 {
                set_attributes(&d.dst, a);
            }
        }
    }

    // 4. Files.
    let real: HashSet<String> = items.iter().filter(|i| i.dst.extension().is_some_and(|e| e.eq_ignore_ascii_case(PARTIAL_EXT))).map(|i| key(&i.dst)).collect();
    let mut job = Job { spec, progress, report, ours, real, renames, moving };
    let mut next = 0;
    let mut again = VecDeque::new();
    while next < items.len() || !again.is_empty() {
        progress.wait_if_paused();
        if progress.cancelled() {
            break;
        }
        let it = if let Some(i) = again.pop_front() {
            &items[i]
        } else {
            let (tried, failed) = job.group(&items[next..], already, &missing, on_event);
            if tried > 0 {
                again.extend(failed.into_iter().map(|i| next + i));
                next += tried;
                continue;
            }
            next += 1;
            &items[next - 1]
        };
        let before = progress.done_bytes.load(Ordering::Relaxed);
        let src = plain(&it.src);
        *progress.current.lock().unwrap_or_else(|e| e.into_inner()) = src.display().to_string();
        let mut stop = None;
        if it.dst.parent().is_some_and(|p| missing.contains(p)) {
            // Reported with its folder.
        } else if let Some(before) = already.get(&src) {
            job.report.skipped += 1;
            if let (true, Some(copy)) = (moving, before) {
                job.finish_move(it, &src, &verbatim(copy));
            }
        } else {
            match job.file(it, on_event) {
                Ok(()) => {}
                Err(_) if progress.cancelled() => break,
                Err(p) => {
                    let lost = |p: &Path| std::fs::metadata(p).is_err();
                    stop = if p == Problem::DiskFull {
                        Some((spec.dest.clone(), Problem::DiskFull))
                    } else if lost(&dest) {
                        Some((spec.dest.clone(), Problem::DestGone))
                    } else if it.src != sources[it.root].0 && lost(&sources[it.root].0) {
                        Some((plain(&sources[it.root].0), Problem::SourceGone))
                    } else {
                        None
                    };
                    if stop.as_ref().is_none_or(|(_, s)| *s != p) {
                        job.report.errors.push((src, p));
                    }
                }
            }
        }
        progress.done_bytes.store(before + it.size * weight, Ordering::Relaxed);
        progress.done_files.fetch_add(1, Ordering::Relaxed);
        if let Some(s) = stop {
            // Every further file would only fail the same way.
            job.report.errors.push(s);
            break;
        }
    }
    let mut report = job.report;
    report.cancelled = progress.cancelled();

    // 5. Moves: remove the folders that are empty now (deepest first). Those with skipped files stay.
    if moving && !report.cancelled {
        for d in dirs.iter().rev().filter(|d| !missing.contains(&d.dst) && d.src.file_name().is_some()) {
            let _ = remove(&d.src, true);
        }
    }
    report
}

struct Job<'a> {
    spec: &'a JobSpec,
    progress: &'a Progress,
    report: Report,
    ours: Ours,
    /// Files that really are called `….lbfpartial`.
    real: HashSet<String>,
    renames: bool,
    moving: bool,
}

impl Job<'_> {
    /// Where a file goes and whether it replaces what is there; nothing when it is skipped.
    fn place(&self, it: &Item) -> Result<Option<(PathBuf, bool)>, Problem> {
        let Some(there) = lookup(&it.dst).map_err(|e| Problem::io(&e))? else { return Ok(Some((it.dst.clone(), false))) };
        let itself = same(&it.src, &it.dst);
        let mut rule = self.spec.conflict;
        if itself && (self.moving || rule != Conflict::Rename) {
            return Ok(None);
        }
        if rule != Conflict::Skip && self.ours.has(&it.dst) {
            rule = Conflict::Rename;
        }
        if there.is_dir() && !matches!(rule, Conflict::Rename | Conflict::Skip) {
            return Err(Problem::FolderInTheWay);
        }
        // Memory sticks store times in steps of two seconds.
        const STEP: u64 = 2 * 10_000_000;
        let time = there.last_write_time();
        Ok(match rule {
            Conflict::Skip => None,
            Conflict::Rename => Some((free_name(&it.dst, false), false)),
            Conflict::Overwrite => Some((it.dst.clone(), true)),
            Conflict::NewerOnly => (it.modified > time.saturating_add(STEP)).then(|| (it.dst.clone(), true)),
            Conflict::IfDifferent => (there.len() != it.size || it.modified.abs_diff(time) > STEP).then(|| (it.dst.clone(), true)),
        })
    }

    fn file(&mut self, it: &Item, on_event: &mut dyn FnMut(Event)) -> Result<(), Problem> {
        let src = plain(&it.src);
        // More than one round only when somebody else creates the same file meanwhile.
        for _ in 0..5 {
            let Some((dst, replace)) = self.place(it)? else {
                self.report.skipped += 1;
                on_event(Event::Done(&src, None));
                return Ok(());
            };
            let taken = |e: &windows::core::Error| !replace && matches!(win32(e), 80 | 183);
            if self.moving && self.renames {
                match put_in_place(&it.src, &dst, replace) {
                    Ok(()) => {
                        self.done(&src, &dst, on_event);
                        return Ok(());
                    }
                    Err(e) if taken(&e) => continue,
                    Err(e) => self.renames = win32(&e) != 17,
                }
            }
            let partial = partial_name(&dst, &self.real);
            let _ = remove(&partial, false); // left over from an interrupted run
            on_event(Event::Partial(&plain(&partial)));
            let before = self.progress.done_bytes.load(Ordering::Relaxed);
            let r = write(it, &partial, self.spec, self.progress).map(|()| put_in_place(&partial, &dst, replace));
            match r {
                Ok(Ok(())) => {
                    self.report.verified += u64::from(self.spec.verify);
                    self.done(&src, &dst, on_event);
                    if self.moving {
                        self.remove_source(it, &src);
                    }
                    return Ok(());
                }
                Ok(Err(e)) => {
                    let _ = remove(&partial, false);
                    if !taken(&e) {
                        return Err(Problem::win(&e));
                    }
                    self.progress.done_bytes.store(before, Ordering::Relaxed);
                }
                Err(p) => {
                    let _ = remove(&partial, false);
                    return Err(p);
                }
            }
        }
        Err(Problem::Os(String::new()))
    }

    /// Copies the next few small files at the same time. Returns how many it tried and which of them did not work: those
    /// and whatever needs a decision are left to `file`, which handles one file at a time.
    fn group(&mut self, items: &[Item], already: &Finished, missing: &HashSet<PathBuf>, on_event: &mut dyn FnMut(Event)) -> (usize, Vec<usize>) {
        if self.moving && self.renames {
            return (0, vec![]);
        }
        let mut names = HashSet::new();
        let mut group = Vec::new();
        for it in items.iter().take(GROUP) {
            let src = plain(&it.src);
            if it.size > SMALL || already.contains_key(&src) || it.dst.parent().is_some_and(|p| missing.contains(p)) {
                break;
            }
            let Ok(Some((dst, replace))) = self.place(it) else { break };
            let partial = partial_name(&dst, &self.real);
            // Two files for one place: the second one has to see the first.
            if !names.insert(key(&dst)) || !names.insert(key(&partial)) {
                break;
            }
            let _ = remove(&partial, false);
            on_event(Event::Partial(&plain(&partial)));
            group.push((it, src, dst, replace, partial));
        }
        if group.len() < 2 {
            return (0, vec![]);
        }
        let before = self.progress.done_bytes.load(Ordering::Relaxed);
        let next = AtomicU64::new(0);
        let good: Vec<AtomicBool> = group.iter().map(|_| AtomicBool::new(false)).collect();
        std::thread::scope(|s| {
            for _ in 0..std::thread::available_parallelism().map_or(4, |n| n.get()).min(8) {
                s.spawn(|| {
                    while let Some(((it, src, _, _, partial), ok)) = {
                        let i = next.fetch_add(1, Ordering::Relaxed) as usize;
                        group.get(i).zip(good.get(i))
                    } {
                        if self.progress.cancelled() {
                            break;
                        }
                        if let Ok(mut c) = self.progress.current.try_lock() {
                            *c = src.display().to_string();
                        }
                        ok.store(write(it, partial, self.spec, &Progress::default()).is_ok(), Ordering::Relaxed);
                        self.progress.done_bytes.fetch_add(it.size * self.spec.weight(), Ordering::Relaxed);
                    }
                });
            }
        });
        let mut bytes = 0;
        let mut failed = Vec::new();
        for (i, ((it, src, dst, replace, partial), ok)) in group.iter().zip(&good).enumerate() {
            if !ok.load(Ordering::Relaxed) || self.progress.cancelled() || put_in_place(partial, dst, *replace).is_err() {
                let _ = remove(partial, false);
                failed.push(i);
                continue;
            }
            self.report.verified += u64::from(self.spec.verify);
            self.done(src, dst, on_event);
            if self.moving {
                self.remove_source(it, src);
            }
            self.progress.done_files.fetch_add(1, Ordering::Relaxed);
            bytes += it.size * self.spec.weight();
        }
        self.progress.done_bytes.store(before + bytes, Ordering::Relaxed);
        (group.len(), failed)
    }

    fn done(&mut self, src: &Path, dst: &Path, on_event: &mut dyn FnMut(Event)) {
        self.report.copied += 1;
        self.ours.files.insert(key(dst));
        on_event(Event::Done(src, Some(&plain(dst))));
    }

    fn remove_source(&mut self, it: &Item, src: &Path) {
        let unchanged = matches!(lookup(&it.src), Ok(Some(m)) if m.len() == it.size && m.last_write_time() == it.modified);
        if !unchanged {
            self.report.errors.push((src.to_path_buf(), Problem::Changed));
        } else if let Err(e) = remove(&it.src, false) {
            self.report.errors.push((src.to_path_buf(), Problem::SourceLeft(e.to_string())));
        }
    }

    /// An earlier run was stopped after copying this file and before deleting the source.
    fn finish_move(&mut self, it: &Item, src: &Path, copy: &Path) {
        if !same(&it.src, copy) && identical(&it.src, copy, self.progress) == Ok(true) {
            self.remove_source(it, src);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("lbfcopy-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn fill(p: &Path, n: usize, seed: u8) {
        let data: Vec<u8> = (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect();
        std::fs::write(p, data).unwrap();
    }

    fn tree(root: &Path) {
        std::fs::create_dir_all(root.join("src/a/b")).unwrap();
        fill(&root.join("src/one.bin"), 1_000_000, 1);
        fill(&root.join("src/a/two.txt"), 10, 2);
        fill(&root.join("src/a/b/three.bin"), 70_000, 3);
        std::fs::write(root.join("src/a/b/empty"), b"").unwrap();
        std::fs::create_dir_all(root.join("src/emptydir")).unwrap();
    }

    fn job(op: Op, src: PathBuf, dest: PathBuf, conflict: Conflict) -> Report {
        run(&JobSpec { op, sources: vec![src], dest, conflict, verify: true }, &Arc::new(Progress::default()), &Default::default(), &mut |_| {})
    }

    fn same(a: &Path, b: &Path) -> bool {
        std::fs::read(a).unwrap() == std::fs::read(b).unwrap()
    }

    #[test]
    fn copies_tree_verified_and_leaves_no_partials() {
        let r = tmp("copy");
        tree(&r);
        std::fs::create_dir_all(r.join("dst")).unwrap();
        let rep = job(Op::Copy, r.join("src"), r.join("dst"), Conflict::Skip);
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert_eq!((rep.copied, rep.verified), (4, 4));
        for f in ["one.bin", "a/two.txt", "a/b/three.bin", "a/b/empty"] {
            assert!(same(&r.join("src").join(f), &r.join("dst/src").join(f)), "{f}");
        }
        assert!(r.join("dst/src/emptydir").is_dir());
        let partials = walk(&r.join("dst")).into_iter().filter(|p| p.extension().is_some_and(|e| e == PARTIAL_EXT)).count();
        assert_eq!(partials, 0);
        let _ = std::fs::remove_dir_all(&r);
    }

    fn walk(p: &Path) -> Vec<PathBuf> {
        let mut out = vec![];
        for e in std::fs::read_dir(p).unwrap().flatten() {
            if e.path().is_dir() {
                out.extend(walk(&e.path()));
            } else {
                out.push(e.path());
            }
        }
        out
    }

    #[test]
    fn conflict_rules() {
        let r = tmp("conflict");
        std::fs::create_dir_all(r.join("dst")).unwrap();
        fill(&r.join("f.bin"), 100, 7);
        fill(&r.join("dst/f.bin"), 50, 9);
        let rep = job(Op::Copy, r.join("f.bin"), r.join("dst"), Conflict::Skip);
        assert_eq!((rep.copied, rep.skipped), (0, 1));
        assert_eq!(std::fs::metadata(r.join("dst/f.bin")).unwrap().len(), 50);
        let rep = job(Op::Copy, r.join("f.bin"), r.join("dst"), Conflict::Rename);
        assert_eq!(rep.copied, 1);
        assert!(same(&r.join("f.bin"), &r.join("dst/f (2).bin")));
        let rep = job(Op::Copy, r.join("f.bin"), r.join("dst"), Conflict::IfDifferent);
        assert_eq!(rep.copied, 1);
        assert!(same(&r.join("f.bin"), &r.join("dst/f.bin")));
        // Now identical (size + mtime preserved by CopyFileEx): resume semantics skip it.
        let rep = job(Op::Copy, r.join("f.bin"), r.join("dst"), Conflict::IfDifferent);
        assert_eq!((rep.copied, rep.skipped), (0, 1));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn move_same_volume_is_rename_and_cross_check() {
        let r = tmp("move");
        tree(&r);
        std::fs::create_dir_all(r.join("dst")).unwrap();
        let rep = job(Op::Move, r.join("src"), r.join("dst"), Conflict::Skip);
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert!(!r.join("src").exists());
        assert_eq!(std::fs::metadata(r.join("dst/src/one.bin")).unwrap().len(), 1_000_000);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn move_into_existing_folder_merges_and_removes_sources() {
        let r = tmp("merge");
        tree(&r);
        std::fs::create_dir_all(r.join("dst/src")).unwrap(); // forces the copy+delete path
        let spec = JobSpec { op: Op::Move, sources: vec![r.join("src")], dest: r.join("dst"), conflict: Conflict::Skip, verify: true };
        let rep = run_with(&spec, &Progress::default(), &Default::default(), &mut |_| {}, false);
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert_eq!(rep.verified, 4);
        assert!(!r.join("src/one.bin").exists());
        assert!(!r.join("src").exists());
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn cancel_leaves_no_partial_files() {
        let r = tmp("cancel");
        tree(&r);
        std::fs::create_dir_all(r.join("dst")).unwrap();
        let p = Arc::new(Progress::default());
        p.cancel.store(true, Ordering::Relaxed);
        let rep = run(
            &JobSpec { op: Op::Copy, sources: vec![r.join("src")], dest: r.join("dst"), conflict: Conflict::Skip, verify: true },
            &p,
            &Default::default(),
            &mut |_| {},
        );
        assert!(rep.cancelled);
        assert_eq!(walk(&r.join("dst")).len(), 0);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn refuses_copy_into_itself() {
        let r = tmp("self");
        tree(&r);
        let rep = job(Op::Copy, r.join("src"), r.join("src/a"), Conflict::Skip);
        assert_eq!(rep.errors.len(), 1);
        assert_eq!(rep.copied, 0);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn long_paths() {
        let r = tmp("long");
        let mut deep = r.join("src");
        while deep.as_os_str().len() < 300 {
            deep = deep.join("a-fairly-long-directory-name");
        }
        let wdeep = wide(&verbatim(&deep));
        // SAFETY: NUL-terminated wide path.
        unsafe {
            let mut cur = PathBuf::new();
            for c in deep.components() {
                cur.push(c);
                let w = wide(&verbatim(&cur));
                let _ = windows::Win32::Storage::FileSystem::CreateDirectoryW(windows::core::PCWSTR(w.as_ptr()), None);
            }
        }
        let _ = wdeep;
        let f = deep.join("x.bin");
        std::fs::write(PathBuf::from(format!(r"\\?\{}", f.display())), b"deep").unwrap();
        std::fs::create_dir_all(r.join("dst")).unwrap();
        let rep = job(Op::Copy, r.join("src"), r.join("dst"), Conflict::Skip);
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        assert_eq!(rep.copied, 1);
        let _ = std::fs::remove_dir_all(PathBuf::from(format!(r"\\?\{}", r.display())));
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    #[test]
    fn resume_skips_journaled_sources_even_with_rename_rule() {
        let r = std::env::temp_dir().join(format!("lbfcopy-test-{}-resume", std::process::id()));
        let _ = std::fs::remove_dir_all(&r);
        std::fs::create_dir_all(r.join("src")).unwrap();
        std::fs::create_dir_all(r.join("dst")).unwrap();
        for i in 0..5 {
            std::fs::write(r.join(format!("src/{i}.txt")), format!("file {i}")).unwrap();
        }
        let spec = JobSpec { op: Op::Copy, sources: vec![r.join("src")], dest: r.join("dst"), conflict: Conflict::Rename, verify: true };
        let mut journal = Vec::new();
        let rep = run(&spec, &Arc::new(Progress::default()), &Finished::new(), &mut |e| {
            if let Event::Done(s, d) = e {
                journal.push((s.to_path_buf(), d.map(Path::to_path_buf)));
            }
        });
        assert_eq!(rep.copied, 5);
        // Simulate a crash after 3 files: only the first 3 are in the journal.
        let done: Finished = journal.into_iter().take(3).collect();
        let rep = run(&spec, &Arc::new(Progress::default()), &done, &mut |_| {});
        // The 2 unjournaled files are copied again (as "(2)" because of the Rename rule); journaled ones are not.
        assert_eq!((rep.copied, rep.skipped), (2, 3));
        let _ = std::fs::remove_dir_all(&r);
    }
}
