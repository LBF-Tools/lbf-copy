# Changelog

## 0.1.0 — unreleased

- Engine: CopyFileEx (+ unbuffered for files >= 256 MB) into `.lbfpartial`, XXH3 verification, atomic rename into place; verified-then-delete moves; same-volume rename moves; long paths; conflict rules (skip/overwrite/keep both/newer/different).
- Crash-safe per-job journal and exact resume; pause/resume/cancel; speed/ETA; problem list.
- Queue window, drag and drop, CLI (copy/move/paste), "Paste with LBF Copy" Explorer verb (per user), English and Persian UI.
- 8 engine integrity tests (tree copy, conflicts, moves, cancel, self-copy, long paths, resume).
- "Copy to… / Move to…" Explorer verbs for files and folders (multi-selection batched into one job).
- Not yet: parallel jobs across devices, ACL/ADS preservation options, fault-injection suite.
