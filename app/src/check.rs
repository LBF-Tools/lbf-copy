// SPDX-License-Identifier: MIT
//! Cases found while checking the engine before the first release.
use crate::engine::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("lbfcopy-check-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn go(op: Op, sources: Vec<PathBuf>, dest: PathBuf, conflict: Conflict) -> Report {
    run_with(&JobSpec { op, sources, dest, conflict, verify: true }, &Progress::default(), &Default::default(), &mut |_| {}, false)
}

fn text(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_else(|e| format!("<{e}>"))
}

fn upper(p: &Path) -> PathBuf {
    PathBuf::from(p.display().to_string().to_uppercase())
}

#[test]
fn moving_a_file_onto_itself_keeps_it() {
    let r = tmp("Self");
    std::fs::write(r.join("only.txt"), "the only copy").unwrap();
    go(Op::Move, vec![r.join("only.txt")], upper(&r), Conflict::Overwrite);
    assert_eq!(text(&r.join("only.txt")), "the only copy");
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn moving_a_folder_onto_itself_keeps_it() {
    let r = tmp("SelfDir");
    std::fs::create_dir_all(r.join("Sub")).unwrap();
    std::fs::write(r.join("Sub/only.txt"), "the only copy").unwrap();
    go(Op::Move, vec![r.join("Sub")], upper(&r), Conflict::Overwrite);
    assert_eq!(text(&r.join("Sub/only.txt")), "the only copy");
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn moving_through_a_junction_onto_itself_keeps_it() {
    let r = tmp("junction");
    std::fs::create_dir_all(r.join("real")).unwrap();
    std::fs::write(r.join("real/only.txt"), "the only copy").unwrap();
    let ok = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(r.join("link")).arg(r.join("real")).output().unwrap().status.success();
    assert!(ok);
    go(Op::Move, vec![r.join("real/only.txt")], r.join("link"), Conflict::Overwrite);
    assert_eq!(text(&r.join("real/only.txt")), "the only copy");
    let _ = std::fs::remove_dir(r.join("link"));
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn moving_a_link_does_not_empty_its_target() {
    let r = tmp("link");
    std::fs::create_dir_all(r.join("real")).unwrap();
    std::fs::create_dir_all(r.join("dst/link")).unwrap(); // forces copy + delete, like another drive
    std::fs::write(r.join("real/a.txt"), "a").unwrap();
    let ok = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(r.join("link")).arg(r.join("real")).output().unwrap().status.success();
    assert!(ok);
    go(Op::Move, vec![r.join("link")], r.join("dst"), Conflict::Skip);
    assert_eq!(text(&r.join("real/a.txt")), "a");
    let _ = std::fs::remove_dir(r.join("link"));
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn two_sources_with_the_same_name_both_survive() {
    let r = tmp("twins");
    for d in ["a", "b", "dst"] {
        std::fs::create_dir_all(r.join(d)).unwrap();
    }
    std::fs::write(r.join("a/x.txt"), "from a").unwrap();
    std::fs::write(r.join("b/x.txt"), "from b").unwrap();
    std::fs::write(r.join("dst/x.txt"), "old").unwrap();
    go(Op::Move, vec![r.join("a/x.txt"), r.join("b/x.txt")], r.join("dst"), Conflict::Overwrite);
    let mut all: Vec<String> = ["a", "b", "dst"].iter().flat_map(|d| std::fs::read_dir(r.join(d)).unwrap().flatten()).map(|e| text(&e.path())).collect();
    all.sort();
    assert_eq!(all, ["from a", "from b"]);
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn very_long_names_and_names_like_ours() {
    let r = tmp("names");
    std::fs::create_dir_all(r.join("src")).unwrap();
    std::fs::create_dir_all(r.join("dst")).unwrap();
    let long_name = "n".repeat(250);
    std::fs::write(r.join("src").join(&long_name), "long").unwrap();
    std::fs::write(r.join("src/doc.txt"), "doc").unwrap();
    std::fs::write(r.join("src/doc.txt.lbfpartial"), "mine").unwrap();
    std::fs::write(format!(r"\\?\{}\src\dot.", r.display()), "dot").unwrap();
    let rep = go(Op::Copy, vec![r.join("src")], r.join("dst"), Conflict::Skip);
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(text(&r.join("dst/src").join(&long_name)), "long");
    assert_eq!(text(&r.join("dst/src/doc.txt.lbfpartial")), "mine");
    assert_eq!(std::fs::read_to_string(format!(r"\\?\{}\dst\src\dot.", r.display())).unwrap(), "dot");
    let _ = std::fs::remove_dir_all(format!(r"\\?\{}", r.display()));
}

#[test]
fn read_only_files() {
    let r = tmp("readonly");
    std::fs::create_dir_all(r.join("dst")).unwrap();
    let ro = |p: &Path| {
        let mut m = std::fs::metadata(p).unwrap().permissions();
        m.set_readonly(true);
        std::fs::set_permissions(p, m).unwrap();
    };
    std::fs::write(r.join("f.txt"), "new").unwrap();
    std::fs::write(r.join("dst/f.txt"), "old").unwrap();
    ro(&r.join("f.txt"));
    ro(&r.join("dst/f.txt"));
    let rep = go(Op::Move, vec![r.join("f.txt")], r.join("dst"), Conflict::Overwrite);
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(text(&r.join("dst/f.txt")), "new");
    assert!(!r.join("f.txt").exists());
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn the_destination_folder_is_created() {
    let r = tmp("newdest");
    std::fs::write(r.join("f.txt"), "f").unwrap();
    let rep = go(Op::Copy, vec![r.join("f.txt")], r.join("new/deeper"), Conflict::Skip);
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!(text(&r.join("new/deeper/f.txt")), "f");
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn a_whole_drive_is_not_silently_ignored() {
    let r = tmp("drive");
    // A drive letter that does not exist: must be reported, not "done".
    let free = ('D'..='Z').rev().find(|c| !Path::new(&format!(r"{c}:\")).exists()).unwrap();
    let rep = go(Op::Copy, vec![PathBuf::from(format!(r"{free}:\"))], r.clone(), Conflict::Skip);
    assert_eq!(rep.errors.len(), 1);
    let _ = std::fs::remove_dir_all(&r);
}

fn spec(op: Op, sources: Vec<PathBuf>, dest: PathBuf, conflict: Conflict) -> JobSpec {
    JobSpec { op, sources, dest, conflict, verify: true }
}

#[test]
fn a_destination_that_disappears_ends_the_job_with_one_message() {
    let r = tmp("gone");
    std::fs::create_dir_all(r.join("src")).unwrap();
    for i in 0..50 {
        std::fs::write(r.join(format!("src/{i}.txt")), "x").unwrap();
    }
    let dst = r.join("dst");
    let s = spec(Op::Move, vec![r.join("src")], dst.clone(), Conflict::Skip);
    let mut n = 0;
    let rep = run_with(
        &s,
        &Progress::default(),
        &Default::default(),
        &mut |e| {
            if let Event::Done(..) = e {
                n += 1;
                if n == 10 {
                    std::fs::remove_dir_all(&dst).unwrap();
                }
            }
        },
        false,
    );
    assert_eq!(rep.copied, 10);
    assert!(rep.errors.len() <= 2 && rep.errors.last().unwrap().1 == Problem::DestGone, "{:?}", rep.errors);
    assert_eq!(std::fs::read_dir(r.join("src")).unwrap().count(), 40);
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn a_file_that_appears_meanwhile_is_not_replaced() {
    for (rule, expect) in [(Conflict::Skip, vec!["theirs"]), (Conflict::Rename, vec!["ours", "theirs"])] {
        let r = tmp(if rule == Conflict::Skip { "race1" } else { "race2" });
        std::fs::create_dir_all(r.join("dst")).unwrap();
        std::fs::write(r.join("f.txt"), "ours").unwrap();
        let theirs = r.join("dst/f.txt");
        let rep = run_with(
            &spec(Op::Move, vec![r.join("f.txt")], r.join("dst"), rule),
            &Progress::default(),
            &Default::default(),
            &mut |e| {
                if let Event::Partial(_) = e {
                    std::fs::write(&theirs, "theirs").unwrap();
                }
            },
            false,
        );
        assert!(rep.errors.is_empty(), "{:?}", rep.errors);
        let mut all: Vec<String> = std::fs::read_dir(r.join("dst")).unwrap().flatten().map(|e| text(&e.path())).collect();
        all.sort();
        assert_eq!(all, expect);
        assert_eq!(r.join("f.txt").exists(), rule == Conflict::Skip, "a skipped file stays where it was");
        let _ = std::fs::remove_dir_all(&r);
    }
}

#[test]
fn a_source_that_changes_while_it_is_moved_is_kept() {
    let r = tmp("changed");
    std::fs::create_dir_all(r.join("dst")).unwrap();
    let f = r.join("f.txt");
    std::fs::write(&f, "first").unwrap();
    let rep = run_with(
        &spec(Op::Move, vec![f.clone()], r.join("dst"), Conflict::Skip),
        &Progress::default(),
        &Default::default(),
        &mut |e| {
            if let Event::Partial(_) = e {
                std::fs::write(&f, "second version").unwrap();
            }
        },
        false,
    );
    assert_eq!(text(&f), "second version");
    assert_eq!(rep.errors.first().map(|e| e.1.clone()), Some(Problem::Changed));
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn an_interrupted_move_is_finished_and_skipped_files_stay() {
    let r = tmp("finish");
    std::fs::create_dir_all(r.join("src")).unwrap();
    std::fs::create_dir_all(r.join("dst/src")).unwrap();
    // `copied` was copied but not yet deleted, `skipped` was left alone, `other` was changed after copying.
    for (n, s, d) in [("copied", "c", "c"), ("skipped", "s", "theirs"), ("other", "new", "old")] {
        std::fs::write(r.join("src").join(n), s).unwrap();
        std::fs::write(r.join("dst/src").join(n), d).unwrap();
    }
    let done: Finished =
        [("copied", true), ("skipped", false), ("other", true)].map(|(n, moved)| (r.join("src").join(n), moved.then(|| r.join("dst/src").join(n)))).into();
    let rep = run(&spec(Op::Move, vec![r.join("src")], r.join("dst"), Conflict::Overwrite), &Arc::new(Progress::default()), &done, &mut |_| {});
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    let left: Vec<bool> = ["copied", "skipped", "other"].iter().map(|n| r.join("src").join(n).exists()).collect();
    assert_eq!(left, [false, true, true]);
    assert_eq!(text(&r.join("dst/src/skipped")), "theirs");
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn copying_into_the_same_folder() {
    let r = tmp("dup");
    std::fs::create_dir_all(r.join("Folder v1.2")).unwrap();
    std::fs::write(r.join("Folder v1.2/a.txt"), "a").unwrap();
    std::fs::write(r.join("f.txt"), "f").unwrap();
    let both = vec![r.join("f.txt"), r.join("Folder v1.2")];
    let rep = go(Op::Copy, both.clone(), r.clone(), Conflict::Overwrite);
    assert_eq!((rep.copied, rep.skipped, rep.errors.len()), (0, 2, 0));
    let rep = go(Op::Copy, both, r.clone(), Conflict::Rename);
    assert_eq!((rep.copied, rep.errors.len()), (2, 0));
    assert_eq!(text(&r.join("f (2).txt")), "f");
    assert_eq!(text(&r.join("Folder v1.2 (2)/a.txt")), "a");
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn merging_on_one_drive_renames_and_keeps_hidden_folders_hidden() {
    use std::os::windows::fs::MetadataExt;
    let r = tmp("merge");
    std::fs::create_dir_all(r.join("src/hidden")).unwrap();
    std::fs::create_dir_all(r.join("dst/src")).unwrap();
    std::fs::write(r.join("src/a.txt"), "new").unwrap();
    std::fs::write(r.join("dst/src/a.txt"), "old").unwrap();
    std::fs::write(r.join("src/hidden/b.txt"), "b").unwrap();
    assert!(std::process::Command::new("attrib").args(["+h", "+r"]).arg(r.join("src/hidden")).status().unwrap().success());
    let rep = run(&spec(Op::Move, vec![r.join("src")], r.join("dst"), Conflict::Overwrite), &Arc::new(Progress::default()), &Default::default(), &mut |_| {});
    assert!(rep.errors.is_empty(), "{:?}", rep.errors);
    assert_eq!((rep.copied, rep.verified), (2, 0), "renamed, not copied");
    assert_eq!(text(&r.join("dst/src/a.txt")), "new");
    assert_eq!(text(&r.join("dst/src/hidden/b.txt")), "b");
    assert_ne!(std::fs::metadata(r.join("dst/src/hidden")).unwrap().file_attributes() & 2, 0);
    assert!(!r.join("src").exists());
    assert!(std::process::Command::new("attrib").args(["-h", "-r"]).arg(r.join("dst/src/hidden")).status().unwrap().success());
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn a_damaged_copy_is_noticed() {
    let r = tmp("damage");
    std::fs::create_dir_all(r.join("dst")).unwrap();
    // Larger than one step of the comparison and not a multiple of a sector.
    std::fs::write(r.join("f.bin"), vec![7u8; 3_000_001]).unwrap();
    let rep = go(Op::Copy, vec![r.join("f.bin")], r.join("dst"), Conflict::Skip);
    assert_eq!((rep.verified, rep.errors.len()), (1, 0));
    for at in [0, 1_500_000, 3_000_000] {
        let mut b = vec![7u8; 3_000_001];
        b[at] = 8;
        std::fs::write(r.join("bad.bin"), b).unwrap();
        assert!(!matches!(identical(&r.join("f.bin"), &r.join("bad.bin"), &Progress::default()), Ok(true)), "byte {at}");
    }
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn paths_in_both_forms() {
    for (a, b) in [(r"C:\a\b.", r"\\?\C:\a\b."), (r"\\srv\share\x", r"\\?\UNC\srv\share\x"), (r"C:\", r"\\?\C:\")] {
        assert_eq!(verbatim(Path::new(a)).as_os_str(), b);
        assert_eq!(plain(Path::new(b)).as_os_str(), a);
    }
    assert_eq!(verbatim(Path::new("C:/a/../b")).as_os_str(), r"\\?\C:\b");
}

/// `cargo test --release speed -- --ignored --nocapture`
#[test]
#[ignore]
fn speed() {
    let r = tmp("speed");
    std::fs::create_dir_all(r.join("small")).unwrap();
    std::fs::create_dir_all(r.join("big")).unwrap();
    for i in 0..3000u32 {
        std::fs::write(r.join(format!("small/{i}.txt")), i.to_le_bytes().repeat(2000)).unwrap();
    }
    std::fs::write(r.join("big/a.bin"), (0..1_000_000_000u32).step_by(4).flat_map(u32::to_le_bytes).collect::<Vec<u8>>()).unwrap();
    for (what, op) in [("small", Op::Copy), ("big", Op::Copy), ("small", Op::Move), ("big", Op::Move)] {
        for verify in [false, true] {
            let t = std::time::Instant::now();
            let dst = r.join(format!("{what}-{op:?}-{verify}"));
            let from = if op == Op::Move { r.join(format!("{what}-Copy-{verify}")).join(what) } else { r.join(what) };
            let s = JobSpec { op, sources: vec![from], dest: dst, conflict: Conflict::Skip, verify };
            let rep = run_with(&s, &Progress::default(), &Default::default(), &mut |_| {}, false);
            assert!(rep.errors.is_empty(), "{:?}", rep.errors);
            println!("{what} {op:?} verify={verify}: {} files in {:.0?}", rep.copied, t.elapsed());
        }
    }
    let _ = std::fs::remove_dir_all(&r);
}

#[test]
fn many_small_files_with_every_kind_of_trouble() {
    use std::os::windows::fs::OpenOptionsExt;
    for op in [Op::Copy, Op::Move] {
        let r = tmp(if op == Op::Copy { "many1" } else { "many2" });
        std::fs::create_dir_all(r.join("src/sub")).unwrap();
        std::fs::create_dir_all(r.join("dst/src")).unwrap();
        std::fs::create_dir_all(r.join("other")).unwrap();
        for i in 0..300 {
            std::fs::write(r.join(format!("src/{i}.txt")), format!("content {i}")).unwrap();
        }
        std::fs::write(r.join("src/sub/large.bin"), vec![1u8; 2_000_000]).unwrap();
        std::fs::write(r.join("dst/src/50.txt"), "there before").unwrap();
        std::fs::write(r.join("other/x.txt"), "x1").unwrap();
        std::fs::write(r.join("x.txt"), "x2").unwrap();
        // Two files nobody may open, and one that appears in the destination while its group is copied.
        let locked: Vec<_> =
            [100, 101].iter().map(|i| std::fs::OpenOptions::new().read(true).share_mode(0).open(r.join(format!("src/{i}.txt"))).unwrap()).collect();
        let theirs = r.join("dst/src/200.txt");
        let mut journal = Finished::new();
        let p = Progress::default();
        let rep = run_with(
            &spec(op, vec![r.join("src"), r.join("other/x.txt"), r.join("x.txt")], r.join("dst"), Conflict::Rename),
            &p,
            &Default::default(),
            &mut |e| match e {
                Event::Partial(f) if f.ends_with("200.txt.lbfpartial") => std::fs::write(&theirs, "theirs").unwrap(),
                Event::Partial(_) => {}
                Event::Done(s, d) => {
                    assert!(journal.insert(s.to_path_buf(), d.map(Path::to_path_buf)).is_none(), "twice: {s:?}");
                }
            },
            false,
        );
        drop(locked);
        assert_eq!((rep.copied, rep.verified, rep.skipped, rep.errors.len()), (301, 301, 0, 2), "{:?}", rep.errors);
        assert_eq!(journal.len(), 301);
        use std::sync::atomic::Ordering::Relaxed;
        assert_eq!((p.done_files.load(Relaxed), p.done_bytes.load(Relaxed)), (p.total_files.load(Relaxed), p.total_bytes.load(Relaxed)));
        for i in (0..300).filter(|i| ![100, 101].contains(i)) {
            let n = if [50, 200].contains(&i) { format!("{i} (2).txt") } else { format!("{i}.txt") };
            assert_eq!(text(&r.join("dst/src").join(n)), format!("content {i}"));
            assert_eq!(r.join(format!("src/{i}.txt")).exists(), op == Op::Copy);
        }
        assert_eq!((text(&r.join("dst/src/50.txt")), text(&theirs)), ("there before".into(), "theirs".into()));
        assert_eq!((text(&r.join("dst/x.txt")), text(&r.join("dst/x (2).txt"))), ("x1".into(), "x2".into()));
        assert_eq!(text(&r.join("src/100.txt")), "content 100", "a file that could not be read stays");
        assert_eq!(std::fs::read_dir(r.join("dst/src")).unwrap().count(), 298 + 2 + 1, "no unfinished files are left");
        let _ = std::fs::remove_dir_all(&r);
    }
}
