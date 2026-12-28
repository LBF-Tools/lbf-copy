// SPDX-License-Identifier: MIT
//! Queue window. One worker thread runs jobs in order; the UI polls shared progress.

use crate::WINDOW_CLASS;
use crate::engine::{self, Conflict, JobSpec, Op, Progress, Report};
use lbf_core::{AppPaths, settings as cfg};
use lbf_i18n::{Arg, format_size, num, tr, tr_args};
use lbf_ui::dialogs::{self, Icon};
use lbf_ui::layout::Rect;
use lbf_ui::listview::Align;
use lbf_ui::theme::TextColor;
use lbf_ui::tray;
use lbf_ui::window::{self, WindowSpec};
use lbf_ui::{Ctl, Flow, Handler, ListView, NMHDR, UiHandle, Win};
use lbf_win::registry::{HKEY_CURRENT_USER, RegKey};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Sender, channel};
use std::time::Instant;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Controls::{LVN_ITEMCHANGED, NM_CUSTOMDRAW};

const ID_ADD_FILES: u16 = 100;
const ID_ADD_FOLDER: u16 = 101;
const ID_PASTE: u16 = 102;
const ID_VERIFY: u16 = 103;
const ID_CONFLICT: u16 = 104;
const ID_JOBS: u16 = 105;
const ID_CURRENT: u16 = 106;
const ID_PROGRESS: u16 = 107;
const ID_SPEED: u16 = 108;
const ID_PAUSE: u16 = 109;
const ID_CANCEL: u16 = 110;
const ID_CLEAR: u16 = 111;
const ID_ERRORS: u16 = 112;
const ID_INTEGRATE: u16 = 113;

const MSG_DONE: u32 = lbf_ui::WM_TOOL + 1;
const TIMER_POLL: usize = 1;
const TIMER_BATCH: usize = 2;
const COPYTO_FILES: &str = r"Software\Classes\*\shell\LBFCopy.CopyTo";
const MOVETO_FILES: &str = r"Software\Classes\*\shell\LBFCopy.MoveTo";
const COPYTO_DIRS: &str = r"Software\Classes\Directory\shell\LBFCopy.CopyTo";
const MOVETO_DIRS: &str = r"Software\Classes\Directory\shell\LBFCopy.MoveTo";
const PASTE_VERB: &str = r"Software\Classes\Directory\Background\shell\LBFCopy.Paste";
const PASTE_VERB_DIR: &str = r"Software\Classes\Directory\shell\LBFCopy.Paste";

const CONFLICTS: [(Conflict, &str); 5] = [
    (Conflict::Skip, "conflict-skip"),
    (Conflict::Overwrite, "conflict-overwrite"),
    (Conflict::Rename, "conflict-rename"),
    (Conflict::NewerOnly, "conflict-newer"),
    (Conflict::IfDifferent, "conflict-different"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    verify: bool,
    conflict: Conflict,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { verify: true, conflict: Conflict::Skip }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Queued,
    Running,
    Done,
    Interrupted,
}

struct Job {
    id: u64,
    spec: JobSpec,
    state: State,
    progress: Arc<Progress>,
    report: Option<Report>,
}

struct Ui {
    add_files: Ctl,
    add_folder: Ctl,
    paste: Ctl,
    verify: Ctl,
    conflict: Ctl,
    jobs: ListView,
    current: Ctl,
    bar: Ctl,
    speed: Ctl,
    pause: Ctl,
    cancel: Ctl,
    clear: Ctl,
    errors: ListView,
    integrate: Ctl,
}

/// (job id, spec, shared progress, already-finished sources, journal file)
type WorkItem = (u64, JobSpec, Arc<Progress>, HashSet<PathBuf>, PathBuf);

struct App {
    paths: AppPaths,
    settings: Settings,
    jobs: Vec<Job>,
    next_id: u64,
    worker: Option<Sender<WorkItem>>,
    ui: Option<Ui>,
    speed: (Instant, u64, f64),
    start_args: Vec<String>,
    /// Items collected from "Copy to… / Move to…" (Explorer starts one process per item).
    batch: Vec<PathBuf>,
    batch_op: Op,
}

pub fn run(paths: AppPaths, args: Vec<String>) {
    let settings: Settings = cfg::load(&paths.settings_file());
    let app = App {
        paths,
        settings,
        jobs: vec![],
        next_id: 1,
        worker: None,
        ui: None,
        speed: (Instant::now(), 0, 0.0),
        start_args: args,
        batch: vec![],
        batch_op: Op::Copy,
    };
    let spec = WindowSpec {
        class: WINDOW_CLASS.into(),
        title: tr("app-title"),
        width: 820,
        height: 560,
        min_width: 560,
        min_height: 380,
        accept_files: true,
        main: true,
        popup: false,
    };
    if let Ok(w) = window::create(spec, Box::new(app)) {
        window::show(w);
        lbf_ui::run();
    }
}

fn journal_dir(paths: &AppPaths) -> PathBuf {
    paths.data_dir.join("jobs")
}

fn conflict_label(c: Conflict) -> String {
    let key = CONFLICTS.iter().find(|(k, _)| *k == c).map_or("conflict-skip", |(_, s)| s);
    format!("{} ▾", tr_args("if-exists", &[("rule", Arg::from(tr(key)))]))
}

/// Files on the clipboard and whether they were cut (move) rather than copied.
fn clipboard_files() -> Option<(Vec<PathBuf>, bool)> {
    let fmt = lbf_win::clipboard::register_format("Preferred DropEffect");
    let c = lbf_win::clipboard::Opened::open(None)?;
    let files = c.get_files()?;
    let cut = c.get_bytes(fmt).and_then(|b| b.get(..4).map(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]))).is_some_and(|e| e & 2 != 0);
    Some((files.into_iter().map(PathBuf::from).collect(), cut))
}

fn integrated() -> bool {
    lbf_win::registry::read_string(HKEY_CURRENT_USER, PASTE_VERB, "MUIVerb").is_some()
}

fn set_integration(on: bool) {
    let exe = lbf_win::process::current_exe().display().to_string();
    let verbs = [
        (PASTE_VERB, "paste", "%V", "paste-verb"),
        (PASTE_VERB_DIR, "paste", "%1", "paste-verb"),
        (COPYTO_FILES, "copyto", "%1", "copyto-verb"),
        (MOVETO_FILES, "moveto", "%1", "moveto-verb"),
        (COPYTO_DIRS, "copyto", "%1", "copyto-verb"),
        (MOVETO_DIRS, "moveto", "%1", "moveto-verb"),
    ];
    for (key, cmd, arg, label) in verbs {
        if on {
            if let Ok(k) = RegKey::create(HKEY_CURRENT_USER, key) {
                let _ = k.set_string("MUIVerb", &tr(label));
                let _ = k.set_string("Icon", &format!("\"{exe}\",0"));
            }
            if let Ok(k) = RegKey::create(HKEY_CURRENT_USER, &format!(r"{key}\command")) {
                let _ = k.set_string("", &format!("\"{exe}\" {cmd} \"{arg}\""));
            }
        } else {
            let _ = lbf_win::registry::delete_tree(HKEY_CURRENT_USER, key);
        }
    }
}

impl App {
    fn ui(&self) -> &Ui {
        self.ui.as_ref().expect("created")
    }

    fn start_worker(&mut self, w: Win) {
        let (tx, rx) = channel::<WorkItem>();
        let ui: UiHandle = w.handle();
        std::thread::spawn(move || {
            for (id, spec, progress, already, journal) in rx {
                let mut log = std::fs::OpenOptions::new().create(true).append(true).open(&journal).ok();
                let report = engine::run(&spec, &progress, &already, &mut |p| {
                    if let Some(f) = log.as_mut() {
                        let _ = writeln!(f, "{}", p.display());
                    }
                });
                ui.post(MSG_DONE, (id, report));
            }
        });
        self.worker = Some(tx);
    }

    fn save_journal(&self, job: &Job) {
        let dir = journal_dir(&self.paths);
        let _ = std::fs::create_dir_all(&dir);
        let _ = cfg::save(&dir.join(format!("{}.toml", job.id)), &job.spec);
    }

    fn remove_journal(&self, id: u64) {
        let dir = journal_dir(&self.paths);
        let _ = std::fs::remove_file(dir.join(format!("{id}.toml")));
        let _ = std::fs::remove_file(dir.join(format!("{id}.done")));
    }

    fn add_job(&mut self, w: Win, op: Op, sources: Vec<PathBuf>, dest: PathBuf) {
        if sources.is_empty() {
            return;
        }
        let spec = JobSpec { op, sources, dest, conflict: self.settings.conflict, verify: self.settings.verify };
        let job = Job { id: self.next_id, spec, state: State::Queued, progress: Arc::new(Progress::default()), report: None };
        self.next_id += 1;
        self.save_journal(&job);
        self.jobs.push(job);
        self.pump(w);
        self.refresh(w);
    }

    /// Starts the next queued job when nothing is running.
    fn pump(&mut self, w: Win) {
        if self.jobs.iter().any(|j| j.state == State::Running) {
            return;
        }
        let Some(i) = self.jobs.iter().position(|j| j.state == State::Queued) else { return };
        let journal = journal_dir(&self.paths).join(format!("{}.done", self.jobs[i].id));
        let already: HashSet<PathBuf> = std::fs::read_to_string(&journal).map(|s| s.lines().map(PathBuf::from).collect()).unwrap_or_default();
        let j = &mut self.jobs[i];
        j.state = State::Running;
        j.progress = Arc::new(Progress::default());
        self.speed = (Instant::now(), 0, 0.0);
        if let Some(tx) = &self.worker {
            let _ = tx.send((j.id, j.spec.clone(), Arc::clone(&j.progress), already, journal));
        }
        w.set_timer(TIMER_POLL, 250);
    }

    fn status_text(j: &Job) -> (String, Option<TextColor>) {
        match j.state {
            State::Queued => (tr("state-queued"), Some(TextColor::Muted)),
            State::Interrupted => (tr("state-interrupted"), Some(TextColor::Bad)),
            State::Running => {
                let (d, t) = (j.progress.done_bytes.load(Ordering::Relaxed), j.progress.total_bytes.load(Ordering::Relaxed).max(1));
                let pct = (d as f64 * 100.0 / t as f64).min(100.0);
                let key = if j.progress.paused.load(Ordering::Relaxed) == 1 { "state-paused" } else { "state-running" };
                (tr_args(key, &[("percent", Arg::Str(num(format!("{pct:.0}"))))]), None)
            }
            State::Done => {
                let r = j.report.clone().unwrap_or_default();
                if r.cancelled {
                    (tr("state-cancelled"), Some(TextColor::Bad))
                } else if !r.errors.is_empty() {
                    (tr_args("state-errors", &[("count", Arg::Str(num(r.errors.len())))]), Some(TextColor::Bad))
                } else {
                    let mut s = tr_args("state-done", &[("copied", Arg::Str(num(r.copied))), ("skipped", Arg::Str(num(r.skipped)))]);
                    if r.verified > 0 {
                        s = format!("{s} · {}", tr_args("state-verified", &[("count", Arg::Str(num(r.verified)))]));
                    }
                    (s, Some(TextColor::Ok))
                }
            }
        }
    }

    fn refresh(&self, w: Win) {
        let ui = self.ui();
        let sel = ui.jobs.selected().first().copied();
        ui.jobs.clear();
        for j in &self.jobs {
            let what = match j.spec.sources.as_slice() {
                [one] => one.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                many => tr_args("n-items", &[("count", Arg::Str(num(many.len())))]),
            };
            let op = tr(if j.spec.op == Op::Copy { "op-copy" } else { "op-move" });
            let (status, color) = Self::status_text(j);
            let r = ui.jobs.push_row(&[&op, &lbf_i18n::ltr(&what), &lbf_i18n::ltr(&j.spec.dest.display().to_string()), &status]);
            if let Some(c) = color {
                ui.jobs.set_row_color(r, c);
            }
        }
        if let Some(s) = sel {
            ui.jobs.select_only(s);
        }
        self.refresh_errors();
        let running = self.jobs.iter().find(|j| j.state == State::Running);
        ui.pause.enable(running.is_some());
        ui.cancel.enable(running.is_some() || self.selected_job().is_some_and(|j| matches!(j.state, State::Queued | State::Interrupted)));
        let resumable = self.selected_job().is_some_and(|j| j.state == State::Interrupted);
        ui.cancel.set_text(&tr(if resumable { "discard" } else { "cancel-job" }));
        let paused = running.is_some_and(|j| j.progress.paused.load(Ordering::Relaxed) == 1);
        ui.pause.set_text(&tr(if resumable || paused { "resume" } else { "pause" }));
        ui.pause.enable(running.is_some() || resumable);
        if running.is_none() {
            ui.bar.set_progress(if self.jobs.iter().any(|j| j.state == State::Done) { 1000 } else { 0 });
            ui.current.set_text(&if self.jobs.is_empty() { tr("empty-hint") } else { String::new() });
            ui.speed.set_text("");
        }
        let _ = w;
    }

    fn selected_job(&self) -> Option<&Job> {
        self.ui.as_ref()?.jobs.selected().first().and_then(|i| self.jobs.get(*i as usize))
    }

    fn refresh_errors(&self) {
        let ui = self.ui();
        ui.errors.clear();
        let job = self.selected_job().or_else(|| self.jobs.iter().rev().find(|j| j.report.as_ref().is_some_and(|r| !r.errors.is_empty())));
        if let Some(r) = job.and_then(|j| j.report.as_ref()) {
            for (p, e) in &r.errors {
                let row = ui.errors.push_row(&[&lbf_i18n::ltr(&p.display().to_string()), e]);
                ui.errors.set_row_color(row, TextColor::Bad);
            }
        }
    }

    fn poll(&mut self, w: Win) {
        let Some(j) = self.jobs.iter().find(|j| j.state == State::Running) else {
            w.kill_timer(TIMER_POLL);
            return;
        };
        let p = &j.progress;
        let (done, total) = (p.done_bytes.load(Ordering::Relaxed), p.total_bytes.load(Ordering::Relaxed));
        let (files, tfiles) = (p.done_files.load(Ordering::Relaxed), p.total_files.load(Ordering::Relaxed));
        // Smoothed speed.
        let dt = self.speed.0.elapsed().as_secs_f64();
        if dt >= 0.5 {
            let inst = done.saturating_sub(self.speed.1) as f64 / dt;
            self.speed = (Instant::now(), done, if self.speed.2 == 0.0 { inst } else { self.speed.2 * 0.7 + inst * 0.3 });
        }
        let ui = self.ui();
        let cur = p.current.lock().map(|s| s.clone()).unwrap_or_default();
        ui.current.set_text(&lbf_i18n::ltr(&cur));
        ui.bar.set_progress(((done as f64 / total.max(1) as f64) * 1000.0) as u32);
        let mut s = tr_args(
            "speed",
            &[
                ("done", Arg::from(format_size(done))),
                ("total", Arg::from(format_size(total))),
                ("files", Arg::Str(num(files))),
                ("tfiles", Arg::Str(num(tfiles))),
                ("rate", Arg::from(format_size(self.speed.2 as u64))),
            ],
        );
        if self.speed.2 > 1.0 && total > done {
            let secs = ((total - done) as f64 / self.speed.2) as u64;
            s = format!("{s} · {}", tr_args("eta", &[("time", Arg::Str(num(format!("{}:{:02}", secs / 60, secs % 60))))]));
        }
        ui.speed.set_text(&s);
        let r = self.jobs.iter().position(|j| j.state == State::Running).unwrap_or(0) as i32;
        let (status, _) = Self::status_text(&self.jobs[r as usize]);
        self.ui().jobs.set_cell(r, 3, &status);
    }

    fn choose_dest(&self, w: Win) -> Option<PathBuf> {
        dialogs::pick_folder(Some(w.hwnd), &tr("choose-dest"))
    }

    fn handle_args(&mut self, w: Win, args: &[String]) {
        match args.first().map(String::as_str) {
            Some("paste") if args.len() >= 2 => self.paste_into(w, PathBuf::from(&args[1])),
            Some(op @ ("copyto" | "moveto")) if args.len() >= 2 => {
                let o = if op == "copyto" { Op::Copy } else { Op::Move };
                if !self.batch.is_empty() && self.batch_op != o {
                    self.flush_batch(w);
                }
                self.batch_op = o;
                self.batch.extend(args[1..].iter().map(PathBuf::from));
                w.set_timer(TIMER_BATCH, 500);
            }
            Some(op @ ("copy" | "move")) if args.len() >= 3 => {
                let dest = PathBuf::from(&args[args.len() - 1]);
                let sources = args[1..args.len() - 1].iter().map(PathBuf::from).collect();
                self.add_job(w, if op == "copy" { Op::Copy } else { Op::Move }, sources, dest);
            }
            _ => {}
        }
    }

    fn flush_batch(&mut self, w: Win) {
        let items = std::mem::take(&mut self.batch);
        if items.is_empty() {
            return;
        }
        w.activate();
        if let Some(d) = self.choose_dest(w) {
            let op = self.batch_op;
            self.add_job(w, op, items, d);
        }
    }

    fn paste_into(&mut self, w: Win, dest: PathBuf) {
        match clipboard_files() {
            Some((files, cut)) if !files.is_empty() => {
                self.add_job(w, if cut { Op::Move } else { Op::Copy }, files, dest);
                if cut {
                    // Like Explorer: a cut can be pasted once.
                    if let Some(c) = lbf_win::clipboard::Opened::open(Some(w.hwnd)) {
                        c.empty();
                    }
                }
            }
            _ => dialogs::message(Some(w.hwnd), &tr("clipboard-empty"), &tr("app-title"), Icon::Info),
        }
    }

    fn load_interrupted(&mut self) {
        let dir = journal_dir(&self.paths);
        let Ok(rd) = std::fs::read_dir(&dir) else { return };
        let mut found: Vec<(u64, JobSpec)> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let id: u64 = p.file_stem()?.to_str()?.parse().ok()?;
                let spec: JobSpec = cfg::load(&p);
                (p.extension()? == "toml" && !spec.sources.is_empty()).then_some((id, spec))
            })
            .collect();
        found.sort_by_key(|(id, _)| *id);
        for (id, spec) in found {
            self.next_id = self.next_id.max(id + 1);
            self.jobs.push(Job { id, spec, state: State::Interrupted, progress: Arc::new(Progress::default()), report: None });
        }
    }
}

impl Handler for App {
    fn on_create(&mut self, w: Win) {
        let jobs = ListView::create(w, ID_JOBS);
        jobs.set_columns(&[
            (tr("col-op"), w.s(80), Align::Start),
            (tr("col-what"), w.s(200), Align::Start),
            (tr("col-dest"), w.s(260), Align::Start),
            (tr("col-status"), w.s(220), Align::Start),
        ]);
        let errors = ListView::create(w, ID_ERRORS);
        errors.set_columns(&[(tr("col-error-file"), w.s(420), Align::Start), (tr("col-error"), w.s(340), Align::Start)]);
        let current = Ctl::label(w, ID_CURRENT, "");
        let speed = Ctl::label(w, ID_SPEED, "");
        speed.set_color(Some(TextColor::Muted));
        self.ui = Some(Ui {
            add_files: Ctl::button(w, ID_ADD_FILES, &tr("add-files")),
            add_folder: Ctl::button(w, ID_ADD_FOLDER, &tr("add-folder")),
            paste: Ctl::button(w, ID_PASTE, &tr("paste")),
            verify: Ctl::checkbox(w, ID_VERIFY, &tr("verify"), self.settings.verify),
            conflict: Ctl::button(w, ID_CONFLICT, &conflict_label(self.settings.conflict)),
            jobs,
            current,
            bar: Ctl::progress(w, ID_PROGRESS),
            speed,
            pause: Ctl::button(w, ID_PAUSE, &tr("pause")),
            cancel: Ctl::button(w, ID_CANCEL, &tr("cancel-job")),
            clear: Ctl::button(w, ID_CLEAR, &tr("clear-finished")),
            errors,
            integrate: Ctl::checkbox(w, ID_INTEGRATE, &tr("integrate"), integrated()),
        });
        self.start_worker(w);
        self.load_interrupted();
        let args = std::mem::take(&mut self.start_args);
        self.handle_args(w, &args);
        self.refresh(w);
    }

    fn layout(&mut self, w: Win, client: Rect) {
        let Some(ui) = &self.ui else { return };
        let mut f = Flow::new(client, w.dpi(), 12, 8);
        let lh = f.line_h();
        for b in [&ui.add_files, &ui.add_folder, &ui.paste] {
            f.place_auto(b);
        }
        f.x += f.s(8);
        let vw = ui.verify.preferred_width() + f.s(8);
        f.place(&ui.verify, vw, lh);
        f.place_auto(&ui.conflict);
        f.newline();
        let rest = client.h - f.y - (lh + f.gap) * 4 - f.s(110) - f.s(12);
        f.place_fill(&ui.jobs.ctl(), rest.max(f.s(80)));
        f.newline();
        f.place_fill(&ui.current, lh);
        f.newline();
        let bw = ui.pause.preferred_width().max(ui.cancel.preferred_width()) + f.s(24);
        let cw = ui.clear.preferred_width() + f.s(24);
        let barw = f.remaining() - bw * 2 - cw - f.gap * 3;
        f.place(&ui.bar, barw, f.s(18).min(lh));
        f.place(&ui.pause, bw, lh);
        f.place(&ui.cancel, bw, lh);
        f.place(&ui.clear, cw, lh);
        f.newline();
        f.place_fill(&ui.speed, lh);
        f.newline();
        f.place_fill(&ui.errors.ctl(), f.s(110));
        f.newline();
        f.place_fill(&ui.integrate, lh);
    }

    fn on_command(&mut self, w: Win, id: u16, _code: u16) {
        match id {
            ID_ADD_FILES => {
                let files = dialogs::open_files(Some(w.hwnd), &tr("add-files"), &[], true);
                if !files.is_empty()
                    && let Some(d) = self.choose_dest(w)
                {
                    self.add_job(w, Op::Copy, files, d);
                }
            }
            ID_ADD_FOLDER => {
                if let Some(src) = dialogs::pick_folder(Some(w.hwnd), &tr("add-folder"))
                    && let Some(d) = self.choose_dest(w)
                {
                    self.add_job(w, Op::Copy, vec![src], d);
                }
            }
            ID_PASTE => {
                if let Some(d) = self.choose_dest(w) {
                    self.paste_into(w, d);
                }
            }
            ID_VERIFY => {
                self.settings.verify = self.ui().verify.checked();
                let _ = cfg::save(&self.paths.settings_file(), &self.settings);
            }
            ID_CONFLICT => {
                let items: Vec<Option<(u16, String)>> = CONFLICTS
                    .iter()
                    .enumerate()
                    .map(|(i, (c, k))| Some((900 + i as u16, if *c == self.settings.conflict { format!("✓ {}", tr(k)) } else { tr(k) })))
                    .collect();
                let refs: Vec<tray::MenuItem> = items.iter().map(|i| i.as_ref().map(|(id, s)| (*id, s.as_str()))).collect();
                if let Some(c) = tray::popup_menu(w.hwnd, &refs) {
                    self.settings.conflict = CONFLICTS[(c - 900) as usize].0;
                    self.ui().conflict.set_text(&conflict_label(self.settings.conflict));
                    let _ = cfg::save(&self.paths.settings_file(), &self.settings);
                    let r = w.client_rect();
                    self.layout(w, r);
                }
            }
            ID_PAUSE => {
                if let Some(j) = self.jobs.iter().find(|j| j.state == State::Running) {
                    let paused = j.progress.paused.load(Ordering::Relaxed) == 1;
                    j.progress.set_paused(!paused);
                } else if let Some(i) = self.ui().jobs.selected().first().map(|i| *i as usize)
                    && self.jobs.get(i).is_some_and(|j| j.state == State::Interrupted)
                {
                    self.jobs[i].state = State::Queued;
                    self.pump(w);
                }
                self.refresh(w);
            }
            ID_CANCEL => {
                if let Some(j) = self.jobs.iter().find(|j| j.state == State::Running) {
                    j.progress.cancel.store(true, Ordering::Relaxed);
                    j.progress.set_paused(false);
                } else if let Some(i) = self.ui().jobs.selected().first().map(|i| *i as usize)
                    && self.jobs.get(i).is_some_and(|j| matches!(j.state, State::Queued | State::Interrupted))
                {
                    let id = self.jobs.remove(i).id;
                    self.remove_journal(id);
                }
                self.refresh(w);
            }
            ID_CLEAR => {
                self.jobs.retain(|j| j.state != State::Done);
                self.refresh(w);
            }
            ID_INTEGRATE => set_integration(self.ui().integrate.checked()),
            _ => {}
        }
    }

    fn on_notify(&mut self, w: Win, nm: &NMHDR, lparam: LPARAM) -> Option<LRESULT> {
        let ui = self.ui.as_ref()?;
        match (nm.idFrom as u16, nm.code) {
            (ID_JOBS, NM_CUSTOMDRAW) => Some(ui.jobs.custom_draw(lparam, None)),
            (ID_ERRORS, NM_CUSTOMDRAW) => Some(ui.errors.custom_draw(lparam, None)),
            (ID_JOBS, LVN_ITEMCHANGED) => {
                self.refresh_errors();
                let resumable = self.selected_job().is_some_and(|j| j.state == State::Interrupted);
                let running = self.jobs.iter().any(|j| j.state == State::Running);
                if !running {
                    let ui = self.ui();
                    ui.pause.set_text(&tr("resume"));
                    ui.pause.enable(resumable);
                    ui.cancel.set_text(&tr(if resumable { "discard" } else { "cancel-job" }));
                    ui.cancel.enable(self.selected_job().is_some_and(|j| matches!(j.state, State::Queued | State::Interrupted)));
                }
                let _ = w;
                None
            }
            _ => None,
        }
    }

    fn on_timer(&mut self, w: Win, id: usize) {
        if id == TIMER_BATCH {
            w.kill_timer(TIMER_BATCH);
            self.flush_batch(w);
        } else {
            self.poll(w);
        }
    }

    fn on_app(&mut self, w: Win, msg: u32, _wparam: WPARAM, lparam: LPARAM) {
        if msg == MSG_DONE {
            // SAFETY: MSG_DONE is only posted with (u64, Report).
            let (id, report) = unsafe { lbf_ui::post::take::<(u64, Report)>(lparam) };
            let cancelled = report.cancelled;
            if let Some(j) = self.jobs.iter_mut().find(|j| j.id == id) {
                j.state = State::Done;
                j.report = Some(report);
            }
            // Finished or cancelled by the user: nothing left to resume.
            let _ = cancelled;
            self.remove_journal(id);
            self.pump(w);
            self.refresh(w);
            if !self.jobs.iter().any(|j| j.state == State::Running) {
                w.kill_timer(TIMER_POLL);
            }
        }
    }

    fn on_forwarded_args(&mut self, w: Win, args: Vec<String>) {
        self.handle_args(w, &args);
        w.activate();
    }

    fn on_drop_files(&mut self, w: Win, files: Vec<PathBuf>) {
        if let Some(d) = self.choose_dest(w) {
            self.add_job(w, Op::Copy, files, d);
        }
    }

    fn on_close(&mut self, w: Win) -> bool {
        if self.jobs.iter().any(|j| matches!(j.state, State::Running | State::Queued))
            && !dialogs::ask_yes_no(Some(w.hwnd), &tr("confirm-exit"), &tr("app-title"))
        {
            return false;
        }
        for j in &self.jobs {
            j.progress.cancel.store(true, Ordering::Relaxed);
            j.progress.set_paused(false);
        }
        true
    }
}
