# Changelog

## 0.1.1 — unreleased

- Settings and the notes for resuming a job survive a power cut; a damaged settings file is kept as `….toml.broken`, and one that
  another program holds at the start is no longer replaced by the standard settings.
- The selected line can be seen in the dark theme while the keyboard is somewhere else.

## 0.1.0 — 2026-12-31

- Engine: CopyFileEx (+ unbuffered for files >= 256 MB) into `.lbfpartial`, verification byte by byte, atomic rename into place; verified-then-delete moves; same-volume rename moves; long paths; conflict rules (skip/overwrite/keep both/newer/different).
- Crash-safe per-job journal and exact resume; pause/resume/cancel; speed/ETA; problem list.
- Queue window, drag and drop, CLI (copy/move/paste), "Paste with LBF Copy" Explorer verb (per user), English and Persian UI.
- 8 engine integrity tests (tree copy, conflicts, moves, cancel, self-copy, long paths, resume).
- "Copy to… / Move to…" Explorer verbs for files and folders (multi-selection batched into one job).
- Checked before the first release (2026-12-30). Fixed, the first three could lose files:
  - moving a file or folder to where it already is (another spelling of the path) with "overwrite" deleted it;
  - moving a link emptied the folder it points to;
  - two files with the same name in one job: the second replaced the first;
  - a file that appeared in the destination while copying was replaced, whatever the rule said;
  - Pause, Cancel and Discard acted on the running job when another one was selected;
  - whole drives were ignored without a word; "Paste" at the top of a drive got a wrong path; the destination folder was not created;
  - read-only files, very long names and names ending in a dot failed; sizes and speed were three times too high with Verify.
- New: small files are copied several at once (verified copying about 3 times as fast), "Try again" for what did not work, one
  message when a drive is full or gone, messages in Persian, the PC does not go to sleep while copying, unfinished files are
  removed when the program is closed or a job is discarded.
- Not yet: parallel jobs across devices, access rights, dates of folders.
