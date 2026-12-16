Done: 2026-12-15, PR #158

# Column picker (roadmap: Column picker)

A popup in the process list where the user chooses the columns to show, so a new column such as `APP` doesn't crowd the table for everyone.

## Behavior

- `o` in the process list opens the `columns` popup: one row per column besides `PID` and `NAME`, in table order, with what it shows (`✓ USER   owner of the process`): a check mark on the shown ones, the hidden ones faint. `↑` / `↓` move, `Space` or `Enter` shows or hides the column under the cursor, `Esc`, `o` or `q` close. A click on a row shows or hides its column.
- The table follows each change at once, behind the popup.
- `APP` is off by default and the other columns are on, so the default table is the one of 0.12.
- A hidden column leaves the `s` cycle. Hiding the column the table is sorted by sorts by `CPU%`, or by `PID` when `CPU%` is hidden too.
- A narrow window drops the shown columns in the same order as before.
- The help gets a row for `o`. The title of the process box stays as it is: one more hint there is too much.

## Decisions

- Config: a new field `proc_columns` in `~/.config/macmon.json`, the list of the shown columns besides `PID` and `NAME` (`["User", "Time", …]`). It is written on the first change; without it the defaults apply, so a later default reaches everyone who never chose. Released versions ignore the field and drop it when they save.
- The key is `o`: `c` copies the path of the selected process.
- No JSON / Prometheus / library API change.

## Tasks

- [x] `proc_columns` in the config, loaded into the process panel and saved on a change; tests (round-trip, bad value, no field until a change)
- [x] The table shows the chosen columns; hiding the sorted one moves the sort; tests
- [x] Popup: keys, click, render; a help row; tests
- [x] readme: `o` and the `APP` column
- [x] Runtime check: TUI in tmux at 80 and 120 columns, `APP` and `USER` toggled, the choice kept over a restart, the file read by 0.12.2

## Result

`o` opens the `columns` popup and the choice is kept in `proc_columns`; `APP` is off until it is ticked, so the default table is the one of 0.12. On M5 / macOS 27.2 in tmux: windows of 80, 92 and 120 columns and a low one (100x14, the popup goes over the whole window), keys and mouse, the choice kept over a restart, a bad value in the file falling back to the defaults, 0.12.2 reading the same file and dropping the field when it saves. After the maintainer looked at the build, the popup got check marks, a description per column and padding in place of `[x]` boxes, and the `columns` hint left the title.
