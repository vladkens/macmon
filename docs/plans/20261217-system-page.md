# Help per screen and page 2 (the system facts)

The help lists the keys of the screen it opens on, the hints show only what isn't obvious, and a second page shows what the Mac is: the readings that have no box of their own (battery wear, wired and compressed memory, disk space, the adapter), without repeating any of page 1.

## Behavior

- `?` opens the help titled after the screen (`processes`, `open files`, `macmon`): the keys of that screen, then those of the screen under it, `esc close` on its bottom border. Any key closes it and does what it does; `?`, Esc and `q` only close it. No mouse or notes sections, no scrolling: it fits 80x24.
- The hints leave out what is learned once: no `quit`, `sort` or `q back`; key names are lower case (`esc`, `enter`, `space`); no padding inside them.
- The kill popup has a plain title (`Kill process?`, `Can't kill`), the name in its text, and no letter answers: arrows, Enter, Esc and `q`.
- The column picker wraps around with ↑ ↓; `esc close` is on its bottom border.
- The note `POWER: own processes only` is gone from the process box.
- Page 1 shows the disk and network rates on the bottom border of the metrics box: `disk   6M/s read   1M/s write ─ net 825K/s in  10K/s out`, each rate 4 cells wide so the line holds still. The top border shows only the chip name (`Apple M5`); its cores and memory are on page 2.
- `2` shows page 2 in place of the metrics and the process list, `1` goes back, Tab switches; the top border shows `1 | 2`, the page on screen bold, the other a key. Page 2 reads like a fetch tool: a chip drawn in magenta with its name (`M5`), beside it the name and model of the Mac, macOS with its build, uptime and disk space; under them Chip (cores and top frequency of each CPU tier and the GPU) and Memory (total, wired, compressed, GPU) on the left, Battery (charge, health, capacity of the design one, cycles of the rated ones) and Power (adapter of its rating, memory, display) on the right, Memory beside Power. Disk, charge and health have a small bar in the load colors. A row without a reading is left out, and a section without rows. Centered a cell off the border; when it doesn't fit, the blank lines between sections go first, then the chip, then the columns go one under the other. The page-1 keys (`p`, `v`, `r`, `-`, `+`) do nothing there; the only hint is `?`.

## Decisions

- Pages are numbered, not named: both pages are live monitoring.
- Page 2 has no interval hint: its facts change slowly, and `-`/`+` there would change page 1 out of sight.
- The rates don't center: the line stays where the other border texts are, and fixed widths stop the jumping that centering wouldn't.
- No per-core load and no process tab: page 2 holds facts only, nothing of page 1 repeats.
- New data in the library, JSON, Prometheus and `macmon debug`: `disk_free`, `disk_total` (`df /`), `battery_design_cycles`, `adapter_watts` (rating of the connected adapter, none on battery) in `Metrics`, `mac_name` in `SocInfo`. They break code that builds these structs by hand, as #160 does in the same release. The macOS version is read by the TUI only.

## Tasks

- [x] Help per screen, pass-through keys, hints, kill popup, column picker; tests
- [x] New readings in the library, JSON, Prometheus and debug; tests
- [x] Disk and network on page 1; page 2 with its keys and help; tests
- [x] readme
- [x] Runtime check: TUI in tmux at 100x30, 80x24 and 60 columns, both pages, help, Tab, `v` on page 2
- [x] Page 2 as a fetch: chip, bars, fitting layouts; short chip title; steady rates; tests
- [x] Runtime check: tmux at 100x30, 80x24, 66x20, 60x30, 50x30 and 40x20; colors in a Rex capture
