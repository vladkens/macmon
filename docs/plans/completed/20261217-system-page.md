Done: 2026-12-17, PR #161

# Help per screen and the Mac page

The help lists the keys of the screen it opens on, the hints show only what isn't obvious, and the Mac page shows what the Mac is: its chip, macOS, disk space, battery wear and the adapter.

## Behavior

- `?` opens the help titled after the screen (`processes`, `open files`, `macmon`): the keys of that screen, then those of the screen under it, `esc close` on its bottom border. Any key closes it and does what it does; `?`, Esc and `q` only close it. No mouse or notes sections, no scrolling: it fits 80x24.
- The hints leave out what is learned once: no `quit`, `sort` or `q back`; key names are lower case (`esc`, `enter`, `space`); no padding inside them.
- The kill popup has a plain title (`Kill process?`, `Can't kill`), the name in its text, and no letter answers: arrows, Enter, Esc and `q`.
- The column picker wraps around with ↑ ↓; `esc close` is on its bottom border.
- The note `POWER: own processes only` is gone from the process box.
- The metrics box shows the disk and network rates on its bottom border: `disk ↓  6M/s ↑  1M/s` and `net ↓825K/s ↑ 10K/s` 8 border cells apart, centered on the border when it is theirs alone and from the left when the hints share it (the list hidden), `↓` read or in, `↑` write or out; each rate 4 cells wide so the line holds still, colored by how busy it is: dim at rest, then the text color, yellow and red (disk from 10 MiB/s, 100 MiB/s and 1 GiB/s, net from 1, 10 and 100 MiB/s); a part that doesn't fit is left out whole. The hints are `? | -/+ 1s`, the interval in seconds; the help lists the other keys.
- `m` (or Tab) shows the Mac page in place of the metrics and the process list; `m`, Tab, Esc and `q` go back, and its bottom border says `? | esc back`. The titles stay those of the metrics box (`Apple M5 (6E+4S+10GPU 32GB)`, `macmon vX`), no page numbers. The page reads like a fetch tool: a chip drawn in magenta with its name (`M5`), beside it the name of the Mac, its model, macOS with its build, disk space (available, purgeable included, in decimal GB, as About This Mac shows) and uptime; under them Chip (the cores of each kind with their top frequency, the memory) on the left, Battery (its wear: health, capacity of the design one, cycles of the rated ones) and Power (charge, the adapter of its rating while plugged in; `charging` after the name) on the right. In each block the numbers are right-aligned and the units line up after them; the readings that change take fixed widths, so the rows hold still. Disk, charge and health have a bar of `■` in the load colors. A row without a reading is left out, and a section without rows. Centered a cell off the border; when it doesn't fit, the blank lines go, then the chip, then the columns go one under the other. The metrics keys (`p`, `v`, `r`, `-`, `+`) do nothing there.

## Decisions

- No page numbers: the Mac page is a mode with its own key, like the open files.
- The Mac page has no interval hint: its facts change slowly, and `-`/`+` there would change the metrics out of sight.
- No memory split, RAM or display power on the Mac page: live readings, not facts about the Mac; they stay in JSON, Prometheus and debug.
- The rates are centered together with a gap: pinned to the halves of the grid they left a gap with no visible center. Arrows, not words: shorter, so both parts fit 80 columns with the list hidden. Rates are colored by how busy they are, dim at rest, so a copy or a download stands out; next to the hints (the list hidden) they start from the left, as other border texts do.
- No per-core load and no process tab: the Mac page holds facts only.
- New data in the library, JSON, Prometheus and `macmon debug`: `disk_free` (available for important usage, purgeable included, as About This Mac; read every 30 s, it costs about 7 ms of system time), `disk_total`, `battery_design_cycles`, `adapter_watts` (rating of the connected adapter, none on battery) in `Metrics`, `mac_name` in `SocInfo`. They break code that builds these structs by hand, as #160 does in the same release. The macOS version is read by the TUI only.
- On the Mac page: no serial number (fetch screens get shared; About This Mac has it), no displays (an accessory, not the Mac; CoreGraphics in a TUI that may run over ssh), no hostname (the terminal shows it).

## Tasks

- [x] Help per screen, pass-through keys, hints, kill popup, column picker; tests
- [x] New readings in the library, JSON, Prometheus and debug; tests
- [x] Disk and network on page 1; page 2 with its keys and help; tests
- [x] readme
- [x] Runtime check: TUI in tmux at 100x30, 80x24 and 60 columns, both pages, help, Tab, `v` on page 2
- [x] The Mac page as a fetch: chip, bars, right-aligned values, fitting layouts; `m` instead of `1`/`2`; steady rates; tests
- [x] Mac page: numbers and units aligned, Battery and Power apart, model on its own row, `esc back`; tests
- [x] Disk space as About This Mac counts it; tests
- [x] Runtime check: tmux at 100x30, 80x24, 66x20, 60x30, 50x30 and 40x20; colors in a Rex capture

## Result

`?` shows the keys of the screen it opens on, the hints lost quit, sort, view and freq, and `m` opens the Mac page in place of the metrics and the list. On M5 / macOS 27.2.1 in tmux from 40x20 to 120x40 and in a Rex color capture; disk space matches About This Mac (226 GB available of 995 GB). After the maintainer looked at the builds: page numbers gave way to `m`, the full chip title stayed, the Mac page lost the memory split, RAM and display power, its numbers and units line up, Battery and Power are apart, the bars are `■`, and the disk counts purgeable space. Not run on M1, M2 or a Mac without a battery.
