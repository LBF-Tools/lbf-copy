// SPDX-License-Identifier: MIT
//! The copy engine. Integrity rules:
//! * a file is written to `<name>.lbfpartial` and only renamed into place after it is complete
//!   (and verified, when verification is on) — an interrupted copy never leaves a truncated file
//!   under the real name, and "overwrite" never destroys the old file before the new one is good;
//! * a move deletes the source only after the destination is complete (and verified);
//! * same-volume moves are plain renames (no data is rewritten).

use lbf_digest::{Algorithm, hash_file};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::*;
use windows::core::BOOL;

pub const PARTIAL_EXT: &str = "lbfpartial";
const NO_BUFFERING_FROM: u64 = 256 << 20;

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
    /// Overwrite when size or modification time differ (also how a job resumes).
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

/// Shared live state of a running job (read by the UI).
#[derive(Default)]
pub struct Progress {
    pub total_bytes: AtomicU64,
    pub done_bytes: AtomicU64,
    pub total_files: AtomicU64,
    pub done_files: AtomicU64,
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
        while self.paused.load(Ordering::Relaxed) == 1 && !self.cancel.load(Ordering::Relaxed) {
            g = self.pause_cv.1.wait_timeout(g, std::time::Duration::from_millis(200)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub copied: u64,
    pub skipped: u64,
    pub verified: u64,
    pub errors: Vec<(PathBuf, String)>,
    pub cancelled: bool,
}

struct Item {
    src: PathBuf,
    dst: PathBuf,
    size: u64,
}

/// `\\?\` prefix so paths longer than MAX_PATH work everywhere.
pub fn long(p: &Path) -> Vec<u16> {
    let s = p.display().to_string();
    let s = if s.starts_with(r"\\?\") {
        s
    } else if let Some(unc) = s.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{unc}")
    } else {
        format!(r"\\?\{s}")
    };
    lbf_win::wide(&s)
}

fn same_volume(a: &Path, b: &Path) -> bool {
    let root = |p: &Path| p.components().next().map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase());
    root(a).is_some() && root(a) == root(b)
}

fn mtime(p: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

fn renamed(dst: &Path) -> PathBuf {
    let stem = dst.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = dst.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..).map(|n| dst.with_file_name(format!("{stem} ({n}){ext}"))).find(|p| !p.exists()).expect("unbounded")
}

/// Expands sources into files (directories recursively) and creates destination folders.
fn plan(spec: &JobSpec, report: &mut Report) -> (Vec<Item>, Vec<PathBuf>) {
    let mut items = Vec::new();
    let mut dirs = Vec::new();
    for src in &spec.sources {
        let Some(name) = src.file_name() else { continue };
        let target = spec.dest.join(name);
        if target.starts_with(src) {
            report.errors.push((src.clone(), "destination is inside the source".into()));
            continue;
        }
        if src.is_dir() {
            let mut stack = vec![(src.clone(), target)];
            while let Some((s, d)) = stack.pop() {
                dirs.push(d.clone());
                match std::fs::read_dir(&s) {
                    Ok(rd) => {
                        for e in rd.flatten() {
                            let (sp, dp) = (e.path(), d.join(e.file_name()));
                            match e.file_type() {
                                Ok(ft) if ft.is_symlink() => report.errors.push((sp, "symbolic link/junction not followed".into())),
                                Ok(ft) if ft.is_dir() => stack.push((sp, dp)),
                                Ok(_) => items.push(Item { size: e.metadata().map(|m| m.len()).unwrap_or(0), src: sp, dst: dp }),
                                Err(err) => report.errors.push((sp, err.to_string())),
                            }
                        }
                    }
                    Err(err) => report.errors.push((s, err.to_string())),
                }
            }
        } else if src.is_file() {
            items.push(Item { size: std::fs::metadata(src).map(|m| m.len()).unwrap_or(0), src: src.clone(), dst: target });
        } else {
            report.errors.push((src.clone(), "not found".into()));
        }
    }
    (items, dirs)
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
    if ctx.progress.cancel.load(Ordering::Relaxed) { PROGRESS_CANCEL } else { PROGRESS_CONTINUE }
}

fn copy_one(src: &Path, partial: &Path, size: u64, progress: &Progress) -> Result<(), String> {
    let ctx = CbCtx { progress, base: progress.done_bytes.load(Ordering::Relaxed) };
    let mut flags = COPY_FILE_FAIL_IF_EXISTS;
    if size >= NO_BUFFERING_FROM {
        flags |= COPY_FILE_NO_BUFFERING;
    }
    let mut cancel = BOOL(0);
    let (ws, wd) = (long(src), long(partial));
    // SAFETY: NUL-terminated paths; the callback context outlives the synchronous call.
    unsafe {
        CopyFileExW(
            windows::core::PCWSTR(ws.as_ptr()),
            windows::core::PCWSTR(wd.as_ptr()),
            Some(on_progress),
            Some(&ctx as *const _ as *const _),
            Some(&mut cancel),
            flags,
        )
    }
    .map_err(|e| e.message())
}

fn rename_over(from: &Path, to: &Path) -> Result<(), String> {
    let (wf, wt) = (long(from), long(to));
    // SAFETY: NUL-terminated paths.
    unsafe { MoveFileExW(windows::core::PCWSTR(wf.as_ptr()), windows::core::PCWSTR(wt.as_ptr()), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) }
        .map_err(|e| e.message())
}

fn digest(p: &Path, cancel: &AtomicBool) -> Result<String, String> {
    hash_file(p, &[Algorithm::Xxh3], None, Some(cancel)).map(|d| d[0].hex.clone()).map_err(|e| format!("{e:?}"))
}

/// Runs a job to completion (or cancellation). Blocking; call from a worker thread.
pub fn run(spec: &JobSpec, progress: &Arc<Progress>, already: &std::collections::HashSet<PathBuf>, on_done: &mut dyn FnMut(&Path)) -> Report {
    let mut report = Report::default();
    // Fast path: same-volume moves are renames.
    let mut sources = Vec::new();
    if spec.op == Op::Move {
        for s in &spec.sources {
            let Some(name) = s.file_name() else { continue };
            let target = spec.dest.join(name);
            if same_volume(s, &spec.dest) && !target.exists() && !target.starts_with(s) {
                match rename_over(s, &target) {
                    Ok(()) => {
                        report.copied += 1;
                        continue;
                    }
                    Err(_) => sources.push(s.clone()),
                }
            } else {
                sources.push(s.clone());
            }
        }
    } else {
        sources = spec.sources.clone();
    }
    let spec = JobSpec { sources, ..spec.clone() };
    let (items, dirs) = plan(&spec, &mut report);
    progress.total_files.store(items.len() as u64, Ordering::Relaxed);
    // Work units: copying reads+writes each byte once; verifying reads source and copy again.
    let weight = if spec.verify { 3 } else { 1 };
    progress.total_bytes.store(items.iter().map(|i| i.size * weight).sum(), Ordering::Relaxed);
    for d in &dirs {
        if let Err(e) = std::fs::create_dir_all(d) {
            report.errors.push((d.clone(), e.to_string()));
        }
    }
    for it in &items {
        if progress.cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        progress.wait_if_paused();
        if already.contains(&it.src) {
            report.skipped += 1;
            progress.done_bytes.fetch_add(it.size * weight, Ordering::Relaxed);
            progress.done_files.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        *progress.current.lock().unwrap_or_else(|e| e.into_inner()) = it.src.display().to_string();
        let mut dst = it.dst.clone();
        if dst.exists() {
            let proceed = match spec.conflict {
                Conflict::Skip => false,
                Conflict::Overwrite => true,
                Conflict::Rename => {
                    dst = renamed(&dst);
                    true
                }
                Conflict::NewerOnly => matches!((mtime(&it.src), mtime(&dst)), (Some(a), Some(b)) if a > b),
                Conflict::IfDifferent => std::fs::metadata(&dst).map(|m| m.len()).ok() != Some(it.size) || mtime(&it.src) != mtime(&dst),
            };
            if !proceed {
                report.skipped += 1;
                progress.done_bytes.fetch_add(it.size * weight, Ordering::Relaxed);
                progress.done_files.fetch_add(1, Ordering::Relaxed);
                on_done(&it.src);
                continue;
            }
        }
        let partial = PathBuf::from(format!("{}.{PARTIAL_EXT}", dst.display()));
        let _ = std::fs::remove_file(&partial); // stale leftover from an interrupted run
        let before = progress.done_bytes.load(Ordering::Relaxed);
        let result = copy_one(&it.src, &partial, it.size, progress).and_then(|()| {
            if spec.verify {
                let a = digest(&it.src, &progress.cancel)?;
                progress.done_bytes.store(before + it.size * 2, Ordering::Relaxed);
                let b = digest(&partial, &progress.cancel)?;
                if a != b {
                    return Err("verification failed: the copy differs from the source".into());
                }
                report.verified += 1;
            }
            rename_over(&partial, &dst)
        });
        progress.done_bytes.store(before + it.size * weight, Ordering::Relaxed);
        match result {
            Ok(()) => {
                report.copied += 1;
                on_done(&it.src);
                if spec.op == Op::Move
                    && let Err(e) = std::fs::remove_file(&it.src)
                {
                    report.errors.push((it.src.clone(), format!("copied, but the source could not be removed: {e}")));
                }
            }
            Err(e) => {
                let _ = std::fs::remove_file(&partial);
                if progress.cancel.load(Ordering::Relaxed) {
                    report.cancelled = true;
                    break;
                }
                report.errors.push((it.src.clone(), e));
            }
        }
        progress.done_files.fetch_add(1, Ordering::Relaxed);
    }
    // Moves: remove now-empty source folders (deepest first).
    if spec.op == Op::Move && !report.cancelled {
        for s in spec.sources.iter().filter(|s| s.is_dir()) {
            let mut all: Vec<PathBuf> = vec![s.clone()];
            let mut i = 0;
            while i < all.len() {
                if let Ok(rd) = std::fs::read_dir(&all[i]) {
                    all.extend(rd.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()));
                }
                i += 1;
            }
            for d in all.iter().rev() {
                let _ = std::fs::remove_dir(d); // fails (harmlessly) when not empty
            }
        }
    }
    report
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
        let rep = job(Op::Move, r.join("src"), r.join("dst"), Conflict::Skip);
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
        let wdeep = long(&deep);
        // SAFETY: NUL-terminated wide path.
        unsafe {
            let mut cur = PathBuf::new();
            for c in deep.components() {
                cur.push(c);
                let w = long(&cur);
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
    use std::collections::HashSet;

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
        let rep = run(&spec, &Arc::new(Progress::default()), &HashSet::new(), &mut |p| journal.push(p.to_path_buf()));
        assert_eq!(rep.copied, 5);
        // Simulate a crash after 3 files: only the first 3 are in the journal.
        let done: HashSet<PathBuf> = journal.into_iter().take(3).collect();
        for p in &done {
            let _ = p;
        }
        let rep = run(&spec, &Arc::new(Progress::default()), &done, &mut |_| {});
        // The 2 unjournaled files are copied again (as "(2)" because of the Rename rule); journaled ones are not.
        assert_eq!((rep.copied, rep.skipped), (2, 3));
        let _ = std::fs::remove_dir_all(&r);
    }
}
