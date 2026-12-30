# LBF Copy

**Copy and move files with a queue, verification and resume** — part of [LBF Tools](https://github.com/LBF-Tools).

[فارسی](README.fa.md)

- **Queue:** add jobs from the window, by dropping files on it, from the command line, or with **Paste with LBF Copy**, **Copy to…** and **Move to…**
  in Explorer's folder menu (uses what you copied or cut with Ctrl+C / Ctrl+X). Jobs run one after another.
- **Pause / resume / cancel**, live speed and time left, per-job problem list.
- **Verify** (on by default): every copy is compared with its source, byte by byte, before it is put in place. The copy is read
  from the drive itself, not from the memory of Windows, wherever the drive allows that.
- **If a file exists:** skip, overwrite, keep both, overwrite if newer, or overwrite if different.
- **Safe by design**
  - Files are written as `name.lbfpartial` and renamed into place only when complete and verified — an interrupted
    copy never leaves a truncated file under the real name, and *overwrite* never destroys the old file first.
  - A move deletes the source only after the copy is complete, verified and written to the drive, and only if the source did not
    change meanwhile. Moves within one drive are instant renames.
  - A file is never replaced by itself, and two files with the same name in one job both survive.
  - Every finished file is journaled, so a job interrupted by a crash or shutdown can be **resumed** exactly.
  - When the drive is full or unplugged, the job stops with one message; **Try again** continues with what is left.
  - Long paths (> 260 characters) work; links/junctions are reported, not followed. A whole drive is copied into a folder with its name.
  - Not copied: access rights, and the dates of folders.

```
lbfcopy copy <source>… <folder>
lbfcopy move <source>… <folder>
lbfcopy paste <folder>
```

## Install

Portable: download the zip from [Releases](https://github.com/LBF-Tools/lbf-copy/releases), extract it anywhere and run
`lbfcopy.exe`. The program is not signed yet, so Windows SmartScreen may warn on first start; `SHA256SUMS` on the release
page lets you check the download.

MIT License.
