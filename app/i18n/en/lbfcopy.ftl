app-title = LBF Copy
add-files = Copy files…
add-folder = Copy folder…
paste = Paste clipboard to…
verify = Verify copies
if-exists = If a file exists: { $rule }
conflict-skip = skip
conflict-overwrite = overwrite
conflict-rename = keep both
conflict-newer = overwrite if newer
conflict-different = overwrite if different
col-op = Operation
col-what = Items
col-dest = Destination
col-status = Status
col-error-file = File
col-error = Problem
col-folder = Folder
op-copy = Copy
op-move = Move
n-items = { $n ->
    [one] 1 item
   *[other] { $count } items
}
state-queued = Queued
state-running = Copying… { $percent }%
state-paused = Paused at { $percent }%
state-done = Done: { $copied } copied, { $skipped } skipped
state-verified = { $count } verified
state-errors = { $n ->
    [one] 1 problem
   *[other] { $count } problems
}
state-cancelled = Cancelled
state-interrupted = Interrupted — select and press Resume
pause = Pause
resume = Resume
cancel-job = Cancel
discard = Discard
clear-finished = Clear finished
speed = { $done } of { $total } · files: { $files } of { $tfiles } · { $rate }/s
eta = { $time } left
empty-hint = Drop files here, use the buttons above, or right-click a folder in Explorer → Paste with LBF Copy.
choose-dest = Choose the destination folder
clipboard-empty = There are no copied or cut files on the clipboard.
integrate = Add “Paste with LBF Copy”, “Copy to…” and “Move to…” to Explorer menus
paste-verb = Paste with LBF Copy
confirm-exit = Jobs are still running or queued. Stop them and exit? Unfinished jobs can be resumed next time.
copyto-verb = Copy to… (LBF Copy)
moveto-verb = Move to… (LBF Copy)
state-counting = Counting… { $n ->
    [one] 1 file
   *[other] { $count } files
}
state-moving = Moving… { $percent }%
state-done-move = Done: { $copied } moved, { $skipped } skipped
try-again = Try again
more-problems = … and { $n ->
    [one] 1 more
   *[other] { $count } more
}
problem-not-found = Not found.
problem-inside = The destination is inside this folder.
problem-link = This is a link to another place. Links are not followed.
problem-not-a-folder = The destination is a file, not a folder.
problem-folder-in-the-way = A folder with this name is already there.
problem-differs = The copy was not the same as the original, so it was removed. Try again.
problem-changed = Copied, but the original changed meanwhile, so it was kept.
problem-source-left = Copied, but the original could not be deleted:
problem-full = There is no space left. Free some and press “Try again”.
problem-dest-gone = The destination is no longer there. Connect it again and press “Try again”.
problem-source-gone = The source is no longer there. Connect it again and press “Try again”.
problem-unknown = This did not work.
