# LBF Copy

**Copy and move files with a queue, verification and resume** — part of [LBF Tools](https://github.com/LBF-Tools).

[فارسی](README.fa.md)

- **Queue:** add jobs from the window, by dropping files on it, from the command line, or with **Paste with LBF Copy**, **Copy to…** and **Move to…**
  in Explorer's folder menu (uses what you copied or cut with Ctrl+C / Ctrl+X). Jobs run one after another.
- **Pause / resume / cancel**, live speed and time left, per-job problem list.
- **Verify** (on by default): every copy is compared with its source using XXH3 before it is put in place.
- **If a file exists:** skip, overwrite, keep both, overwrite if newer, or overwrite if different.
- **Safe by design**
  - Files are written as `name.lbfpartial` and renamed into place only when complete and verified — an interrupted
    copy never leaves a truncated file under the real name, and *overwrite* never destroys the old file first.
  - A move deletes the source only after the copy is complete and verified; moves within one drive are instant renames.
  - Every finished file is journaled, so a job interrupted by a crash or shutdown can be **resumed** exactly.
  - Long paths (> 260 characters) work; links/junctions are reported, not followed.

```
lbfcopy copy <source>… <folder>
lbfcopy move <source>… <folder>
lbfcopy paste <folder>
```

MIT License.
