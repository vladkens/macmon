Done: 2026-12-09, PR #154

# Responsible app column

Show the app responsible for helper processes such as WebKit renderers in the process table.

## Behavior

- Keep `NAME` as the process executable name.
- Add an `APP` column with the app bundle responsible for the process, using the outermost `.app` in the executable or responsible process path.
- Show `—` when no app bundle can be resolved.
- Make `APP` a sortable process-table column using the existing sort cycle and saved sort preference.
- Drop `APP` when the terminal is too narrow to keep the process name readable.

## Decisions

- Reuse the responsible-process lookup already used by the `app:` filter.
- Resolve app identity once per process lifetime and keep it with the sampled process data; avoid per-frame responsibility lookups.
- Limit responsible-process lookup to the current user's processes, as macOS only provides that relationship reliably for them. Use the executable bundle path directly when available.
- Keep the change in the CLI/TUI. Do not change JSON, Prometheus, or the public library API.
- Add only the new `ProcSort::App` sort value to the existing saved sort preference; do not add a config field.

## Tasks

- [x] Cache responsible-app identity on sampled process rows and reuse it in the `app:` filter.
- [x] Add the sortable `APP` column and narrow-terminal behavior while preserving `NAME`.
- [x] Add tests for app sorting, row rendering, saved sort preference, and column fitting.
- [x] Run formatting, clippy, binary/library checks, `make test`, and `make loc REF=origin/main`; production changes are under 200 lines. `make check` itself cannot start because this environment's `cargo` is not a rustup shim for its `+nightly` format command.
- [x] Commit and publish the implementation; open [PR #154](https://github.com/vladkens/macmon/pull/154) against `main`.

## Manual check

- [x] On macOS, a live WebKit renderer (PID 7130) displayed `Search`; sorting by `APP` reordered rows; at 60 columns, `APP` dropped and `NAME` remained. The original Muse and Readwise Reader PIDs had exited before this check.

## Result

PR #154 adds the cached responsible-app label to the process table. Validation passed; the PR is ready for review.
