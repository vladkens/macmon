## v0.13.0 – 2026-12-25

### Features

- Added DISK and NET columns to the process list: what each process reads and writes on disk and receives and sends over the network each second; NET covers every process, root's too (#163, #164)
- Added an options page: `o` sets the view, the refresh interval, the process list and its columns in one place, in place of the column picker (#163)
- Added a Mac page on `m`: the model, macOS, disk space, uptime, the chip, battery wear, the charge and the adapter (#161)
- Added the disk and network rates to the bottom border of the metrics box, colored by load (#161, #162)
- Added battery wear, wired and compressed memory, disk space and the adapter's rating to JSON, Prometheus and `macmon debug` (#160, #161)

### Improvements

- `p`, `o` and `m` now go to the list, the options and the Mac page from every screen, and a screen closes with the key that opened it (#163)
- Replaced the long key list with one short help, and the bottom hints with `procs | options | mac | -/+ 1s | ?` (#161, #162, #163)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.12.3...v0.13.0

---

## v0.12.3 – 2026-12-16

### Features

- Added an `APP` column to the process list: the app a process belongs to, its own or the one macOS holds responsible for it, such as Safari for its WebKit helpers; hidden until you turn it on (#154, by @junr03)
- Added a column picker to the process list: press `o` to choose the columns to show; the choice is saved (#158)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.12.2...v0.12.3

---

## v0.12.2 – 2026-11-30

### Features

- Added each process's share of the GPU power to POWER in the process list, split by GPU time; sorting and the `power:` filter use the sum (#150)
- Added `macmon_process_gpu_power_watts`, the GPU power share, to `serve --processes`; `macmon_process_power_watts` stays CPU power (#150)

### Fixes

- Fixed `serve --install` and `serve --install --agent` ignoring `-i`: the service always sampled every 1000 ms (#152)
- Fixed a process's GPU% dropping to 0 or spiking for one sample when its GPU clients changed (#150)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.12.1...v0.12.2

---

## v0.12.1 – 2026-11-23

### Features

- Added `macmon serve --processes "<query>"`: the processes that match a TUI filter query go to `/metrics` with their CPU, CPU time, memory, GPU and power, e.g. `--processes "gpu:>0"` (#149)

### Fixes

- Fixed Mac Studio on macOS 27 reporting a battery at 0 % and `sys_power` equal to `chip_power` instead of the adapter power (#145, by @JondelaVega)
- Fixed power graphs in the TUI filling their whole box at idle: they now scale to at least 2 W, and Total to at least 5 W (#148)
- Stopped fans show as `fans off` instead of `0/0 rpm` (#148)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.12.0...v0.12.1

---

## v0.12.0 – 2026-11-15

### Breaking Changes

- `all_power` now covers the whole chip, memory included, so it reads higher on most Macs; it is deprecated in favor of the new `chip_power`, which has the same value. `gpu_ram_power` is deprecated too (#117, by @homm)
- `pipe` and `/json` round floats to six decimal places (#140, by @corneliusroemer-agent)

### Features

- Added `chip_power` for the whole chip, `dcs_power` for the memory controller and `media_power` for the video encoder and image processor on M6, in JSON and Prometheus (#117, by @homm)
- Added `dc_in_power`, the power from the adapter, and `display_power`, the built-in display's backlight, where the Mac reports them (#118, by @homm)
- Added `disk_read`, `disk_write`, `net_in`, `net_out` (bytes per second), `uptime`, `battery_percent`, `battery_charging` and `battery_plugged` to JSON and Prometheus (#129)
- Added `gpu_mem_alloc` and `gpu_mem_in_use`, GPU memory in bytes, to JSON and Prometheus (#134, by @unlikelyzero)
- New fields are in `Metrics` of the Rust library too, `Option` where a Mac may not report them
- Added the command line to the process list: arguments after the name, `cmd:` in the filter and a `cmd` row in the `i` overlay (#127)
- Added `port:` to the process filter, to find the process with a local TCP or UDP port (#128)
- Added a cursor to the filter field, with word moves and deletes as in a shell (#130)
- Added `Sampler::get_metrics_now` for library users that run their own timer; the TUI interval now goes down to 100 ms (#115, by @homm)
- Added fallback power and temperature sources from mactop, used only when the current ones read nothing, in case Apple breaks them as it did on macOS 27 (#142)

### Fixes

- Fixed `cpu_temp_avg` reading a few degrees low and rare GPU temperatures around 5 °C (#142)
- `sys_power` on desktops falls back to the adapter power when the system total reads 0, as reported on Mac Studio (#142)
- Fixed the TUI under `sudo` saving settings through paths the user controls; as root it now keeps them for the session only (#138, by @chodorenko)
- Fixed `macmon serve` running out of threads or hanging on idle connections: at most 32 at once, with a 5 s timeout (#137, by @chodorenko)
- The process list uses about half the CPU it did (#131), and the TUI draws metrics and processes in one frame (#116, by @homm)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.11.0...v0.12.0

---

## v0.11.0 – 2026-11-06

### Breaking Changes

- `macmon serve --install` now installs a LaunchDaemon that starts at boot with nobody logged in, and needs `sudo`; it replaces your login agent if you have one. `--install --agent` installs the login agent as before, and `--uninstall` removes whichever is there (#121)
- `macmon serve` now exits when it can't listen on its port, instead of running with no server (#121)
- Spaces in the process filter now combine words: `google chrome` means both words, not that exact text (#122)
- Added `pressure_level` and `pressure_percent` to `MemMetrics` in the Rust library, so code that builds this struct or matches it exhaustively needs updating (#120)

### Features

- Added memory pressure: the RAM box graph shows it as Activity Monitor does, in green, yellow or red by level, with `memory.pressure_percent` and `memory.pressure_level` in JSON and Prometheus (#120)
- Added queries to the process filter: `cpu:`, `gpu:`, `power:`, `mem:` and `time:` with a number, `user:` and `path:` with text, and `!` before any word; a word with a bad value shows in red (#122)
- Added `dir:` to the process filter, to find processes by working directory (#123)
- Added `app:` to the process filter, to find an app with all its processes, such as Safari with its tabs (#124)
- Added pausing the process list with `Space` and turning a filter off and on with `f` (#108, by @ratniel)

### Fixes

- Fixed `ram_power` reading 0 on M1 Macs (#119)
- Fixed rare `ram_power` spikes of hundreds of watts on macOS 27 (#125)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.10.0...v0.11.0

---

## v0.10.0 – 2026-10-15

### Breaking Changes

- Added `cpu_tiers` to `SocInfo` and `Metrics` and `vm` to `SocInfo` in the Rust library, so code that builds these structs or matches them exhaustively needs updating; the `ecpu_*` and `pcpu_*` fields are deprecated in favor of `cpu_tiers` (#85, #100)

### Features

- Added support for the three CPU tiers of M6 Macs, with per-tier CPU metrics in JSON (`cpu_tiers`) and Prometheus (`macmon_cpu_tier_*`) (#85)
- Added an info overlay (`i`) with the working directory, open files and sockets of the selected process, grouped by type and filterable (#95, #97)
- Added killing the selected process with `k`, with Terminate and Force kill (#89)
- Added revealing the selected process or file in Finder with `e` and copying its path with `c` (#95, #98)
- Added several terms to the process filter, `!` to exclude matches, and a total row for each term (#86)
- Added a sortable CPU time column (`TIME`) to the process list (#104, #105)
- Added a total power box with fan speed to the power row (#94, by @NicholasClooney)
- Added scrollbars to the process list, the info overlay and the help (#98, #104)
- Added support for running in a macOS virtual machine, where unavailable power and frequency readings are hidden; the `soc` JSON object gains `vm` (#99, #100)

### Fixes

- Fixed processes of the `nobody` user missing from the process list (#104)
- Fixed the base M5 Efficiency cores being labeled `P` instead of `E` (#85)
- Fixed CPU core counts in `macmon debug` on macOS 27 (#85)

### Improvements

- Reduced the TUI's own CPU usage by about half with the process list shown (#103)
- Made key hints easier to read in both light and dark terminal themes (#92)
- Updated the Grafana dashboard to plot per-tier CPU metrics; it needs this version's exporter (#85)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.9.0...v0.10.0

---

## v0.9.0 – 2026-10-07

### Features

- Restored power readings on supported Macs running macOS 27 without requiring sudo
- Redesigned the TUI and added a sortable, filterable process list with CPU, GPU, memory, and power usage
- Added `stress ane` for Neural Engine load testing and included ANE workloads in `stress all`
- Added `stress all --pulse [SECONDS]` to alternate all workloads between busy and idle periods
- Added `find-clpc` to diagnose CPU, GPU, and ANE power counters, with optional comparison against Apple's `powermetrics`

### Fixes

- Fixed CPU and GPU frequency detection on M6 Macs (#79, by @johntdavies)

### Breaking Changes

- Changed `cpu_temp_avg` and `gpu_temp_avg` in `TempMetrics` from `f32` to `Option<f32>`; unavailable temperatures now appear as `null` in JSON instead of `0.0`. Unavailable temperature metrics are omitted from Prometheus output (#81, by @omar16100)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.8.2...v0.9.0

---

## v0.8.2 – 2026-08-04

### Fixes

- Fixed a regression that caused missing per-core CPU metrics on M3 Ultra systems (#55)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.8.1...v0.8.2

---

## v0.8.1 – 2026-07-31

### Features

- Added selectable pulse, CPU, GPU, and combined stress modes with an interactive terminal progress indicator
- Added a TUI toggle between frequency-scaled and active-residency usage views
- Added an optional `app` feature so Rust library users can exclude CLI and TUI dependencies with `--no-default-features`

### Fixes

- Fixed CPU usage ratios when hardware samples omit inactive cores
- Restored v0.7 JSON and Prometheus metric names as compatibility aliases
- Fixed server startup output to report the actual bound address

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.8.0...v0.8.1

---

## v0.8.0 – 2026-07-24

### Breaking Changes

- Narrowed the public Rust library API to hardware sampling types; `App`, `Config`, `ViewType`, and `zero_div` are no longer exported

### Features

- Added a toggleable detailed per-core CPU view and exposed per-core CPU metrics (by @it7760)
- Added named aggregate frequency and effective-usage metrics, plus CPU and GPU active residency ratios (#61)
- Added fan speed and fan name metrics to JSON and Prometheus output (#64, by @chodorenko)
- Added a `--host` option for the metrics server and its launchd service (by @claytono)
- Added a `stress` command with cyclic CPU and full CPU/GPU load modes

### Fixes

- Fixed RAM and swap gauge labels becoming unreadable at higher usage
- Fixed the TUI showing an empty swap section when swap is unavailable
- Fixed Prometheus chip labels containing special characters

### Improvements

- Improved `Sampler::get_metrics` to collect complete caller-scheduled intervals with faster startup (#60, by @homm)
- Sped up hardware detection

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.7.2...v0.8.0

---

## v0.7.2 – 2026-05-02

### Fixes

- Fixed sparkline chart rendering gaps in Apple Terminal
- Fixed frequency scale on MacBook Neo (#57)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.7.1...v0.7.2

---

## v0.7.1 – 2026-04-07

### Fixes

- Fixed CPU usage always showing 0% on Ultra chips (M1/M2/M3 Ultra) (#55)
- Fixed GPU temperature sometimes reporting bogus values (#54, by @gtalusan)
- Fixed potential data race when sharing metrics between threads
- Fixed memory size showing 0GB on systems with 256GB or more RAM

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.7.0...v0.7.1

---

## v0.7.0 – 2026-04-01

### Features

- Added HTTP server mode with JSON and Prometheus metrics endpoints (#34, #53)
- Added launchd service install/uninstall commands for the HTTP server (#34)
- Added combined CPU usage metric (#28)
- Added RAM usage percentage display in the label (#31)
- Exposed macmon as a library crate for programmatic use (#52, by @tasleson)

### Fixes

- Fixed crash on Apple M5 Max due to renumbered voltage-states keys (by @swiftraccoon)
- Fixed processor count parsing and dynamic E/P/S core labels on M5 (by @swiftraccoon)
- Fixed bogus sensor temperature readings being included in averages (#50, by @gtalusan)

### Docs

- Added Nix installation instructions (by @thibmaek)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.6.1...v0.7.0

---

## v0.6.1 – 2025-06-02

### Features

- Added SoC info output in pipe/JSON mode via `--soc-info` flag (by @aliasaria)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.6.0...v0.6.1

---

## v0.6.0 – 2025-02-26

### Features

- Added timestamp field in pipe mode output (#23)

### Fixes

- Fixed temperature smoothing on M3/M4 chips when sensor values are unavailable (#12)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.5.1...v0.6.0

---

## v0.5.1 – 2024-12-22

### Improvements

- Improved CPU average temperature calculation to include efficiency cores via SMC

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.5.0...v0.5.1

---

## v0.5.0 – 2024-12-20

### Features

- Added hotkeys to change the refresh interval interactively (#16)
- Allowed `--interval` flag to be specified in any argument position (#18)

### Fixes

- Fixed CPU power reporting for Ultra chips (#17)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.4.2...v0.5.0

---

## v0.4.2 – 2024-12-17

### Features

- Added RAM power metric and sample count limit option to the pipe command

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.4.1...v0.4.2

---

## v0.4.1 – 2024-12-14

### Fixes

- Fixed crash when running on virtual machines

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.4.0...v0.4.1

---

## v0.4.0 – 2024-12-01

### Features

- Added raw metrics output in JSON format via pipe command

### Fixes

- Fixed GPU frequency reporting (#11)

### Improvements

- Added smooth interpolation of temperature and power values between updates (#10)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.3.3...v0.4.0

---

## v0.3.3 – 2024-10-25

### Fixes

- Fixed excessively high values reported on M3 chips (#9)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.3.2...v0.3.3

---

## v0.3.2 – 2024-10-22

Internal maintenance release — no user-facing changes.

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.3.1...v0.3.2

---

## v0.3.1 – 2024-10-18

### Fixes

- Fixed RAM sparkline max value calculation (by @gianlucatruda)

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.3.0...v0.3.1

---

## v0.3.0 – 2024-10-06

### Features

- Added ability to switch chart type
- Added settings persistence between sessions

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.2.2...v0.3.0

---

## v0.2.2 – 2024-07-03

### Fixes

- Fixed IOHid crash

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.2.1...v0.2.2

---

## v0.2.1 – 2024-06-25

### Features

- Added total system power display
- Added `--no-color` mode

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.2.0...v0.2.1

---

## v0.2.0 – 2024-06-25

### Features

- Added CPU/GPU average temperature display
- Added ability to change colors
- Added version label to the UI
- Improved E-CPU and P-CPU frequency calculation from per-core metrics

**Full Changelog**: https://github.com/vladkens/macmon/compare/v0.1.0...v0.2.0

---

## v0.1.0 – 2024-06-16

Initial release.

**Full Changelog**: https://github.com/vladkens/macmon/commits/v0.1.0
