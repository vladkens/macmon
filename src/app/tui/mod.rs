//! Terminal user interface.

mod boxes;
mod help;
mod info;
mod kill;
mod layout;
mod options;
mod proc_view;
mod store;
mod system;
mod theme;
mod widgets;

use std::io::{self, Stdout, Write, stdout};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use info::Info;
use kill::Kill;
use layout::{LayoutPlan, compute_layout};
use macmon::{Metrics, Sampler, SocInfo};
use options::Options;
use proc_view::ProcView;
use ratatui::crossterm::event::{
  self, DisableFocusChange, DisableMouseCapture, EnableFocusChange, EnableMouseCapture, KeyCode,
  KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::{ExecutableCommand, cursor, terminal};
use ratatui::prelude::*;
use store::{CpuClusters, FanStore, FreqSample, FreqStore, MemoryStore, PowerStore, TempStore};

use crate::config::{Config, TUI_MIN_MS};
use crate::nettop::NetTop;
use crate::procs::{ProcInfo, ProcSampler};

type WithError<T> = Result<T, Box<dyn std::error::Error>>;

// MARK: Term utils

/// Set while the terminal is in raw mode on the alternate screen, possibly with mouse capture.
static TERM_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Restores the terminal when dropped, so an error return can't leave it in raw mode with mouse
/// capture on. Panics restore it in the panic hook (release builds abort without unwinding).
struct TermGuard;

impl Drop for TermGuard {
  fn drop(&mut self) {
    leave_term();
  }
}

/// Raw mode, the alternate screen and focus reports (focus loss ends filter input); `run_loop`
/// turns mouse capture on while the process list is shown. Whatever happens next, the terminal is
/// restored by the guard, the panic hook or `leave_term`.
fn enter_term() -> WithError<(Terminal<CrosstermBackend<Stdout>>, TermGuard)> {
  std::panic::set_hook(Box::new(|info| {
    leave_term();
    eprintln!("{}", info);
  }));

  // set before the first change, so a failure half-way still undoes what was done
  TERM_ACTIVE.store(true, Ordering::SeqCst);
  let guard = TermGuard;
  terminal::enable_raw_mode()?;
  stdout().execute(terminal::EnterAlternateScreen)?;
  stdout().execute(EnableFocusChange)?;
  Ok((Terminal::new(CrosstermBackend::new(stdout()))?, guard))
}

/// Restores the terminal once, whichever comes first: the normal exit, an error return or a panic.
fn leave_term() {
  restore_term_once(&TERM_ACTIVE, &mut stdout(), terminal::disable_raw_mode);
}

/// Turns mouse capture and focus reports off, leaves the alternate screen, shows the cursor
/// (ratatui hides it while drawing, and a panic aborts before the terminal is dropped) and turns
/// raw mode off when `active` is set, and clears it. Every step runs even if an earlier one fails.
/// Returns whether it ran.
fn restore_term_once(
  active: &AtomicBool,
  out: &mut impl Write,
  disable_raw_mode: impl FnOnce() -> io::Result<()>,
) -> bool {
  if !active.swap(false, Ordering::SeqCst) {
    return false;
  }

  let _ = out.execute(DisableMouseCapture);
  let _ = out.execute(DisableFocusChange);
  let _ = out.execute(terminal::LeaveAlternateScreen);
  let _ = out.execute(cursor::Show);
  let _ = disable_raw_mode();
  true
}

/// Turns mouse capture on or off to `want`, if it isn't already (`on`); returns the new state.
/// Only the process list and the options page use the mouse, so capture is off without them and
/// the terminal selects text as usual.
fn set_mouse_capture(out: &mut impl Write, on: bool, want: bool) -> io::Result<bool> {
  match (on, want) {
    (false, true) => out.execute(EnableMouseCapture).map(|_| true),
    (true, false) => out.execute(DisableMouseCapture).map(|_| false),
    _ => Ok(on),
  }
}

// MARK: Threads

enum Event {
  /// Metrics with the processes sampled on the same tick, if any, and the showing they are of.
  Update {
    metrics: Box<Metrics>,
    procs: Option<(u64, Vec<ProcInfo>)>,
  },
  /// The sampler failed: the app ends with this error.
  Failed(String),
  Key(KeyEvent),
  Mouse(MouseEvent),
  /// The terminal window lost focus.
  FocusLost,
  /// A resize: a redraw, so the mouse targets follow the new layout at once.
  Resize,
}

/// App event of a terminal event: keys, left clicks and the wheel, focus loss, and a resize.
/// Mouse capture reports every move too; moves, drags and releases are dropped here, so they
/// don't cost a frame each.
fn input_event(event: event::Event) -> Option<Event> {
  match event {
    event::Event::Key(key) => Some(Event::Key(key)),
    event::Event::Mouse(mouse) => {
      let action = matches!(
        mouse.kind,
        MouseEventKind::Down(MouseButton::Left)
          | MouseEventKind::ScrollUp
          | MouseEventKind::ScrollDown
      );
      action.then_some(Event::Mouse(mouse))
    }
    event::Event::FocusLost => Some(Event::FocusLost),
    event::Event::Resize(..) => Some(Event::Resize),
    _ => None,
  }
}

/// Least time between process samples, the baseline included: the first list comes this long
/// after the panel shows up, and at shorter intervals the list skips ticks.
const PROCS_MIN_GAP: Duration = Duration::from_millis(250);

/// Whether processes sampled at `at` are at least `PROCS_MIN_GAP` after the previous sample at
/// `last`.
fn procs_due(last: Instant, at: Instant) -> bool {
  at.saturating_duration_since(last) >= PROCS_MIN_GAP
}

/// The Latin key in the place of `c` on a Russian or Ukrainian layout, in its case; others as they
/// are.
fn latin(c: char) -> char {
  const NATIVE: &str = "йцукенгшщзхъфывапролджэячсмитьбюіїє";
  const LATIN: &str = "qwertyuiop[]asdfghjkl;'zxcvbnm,.s]'";
  let lower = c.to_lowercase().next().unwrap_or(c);
  match NATIVE.chars().zip(LATIN.chars()).find(|&(x, _)| x == lower) {
    Some((_, x)) if c.is_uppercase() => x.to_ascii_uppercase(),
    Some((_, x)) => x,
    None => c,
  }
}

/// Sends input events; stops once the app is gone. Nothing redraws on a timer: every frame
/// follows an event (a sample, an input, a resize), as nothing on screen changes without one.
fn run_inputs_thread(tx: mpsc::Sender<Event>) {
  thread::spawn(move || {
    loop {
      if let Some(event) = input_event(event::read().unwrap())
        && tx.send(event).is_err()
      {
        return;
      }
    }
  });
}

/// Whether the process panel is on screen, shared with the sampling thread, which samples
/// processes only while it is. Every change, and a new interval, wakes the thread, and every show
/// starts a new showing, so the thread also notices a hide when the panel is back before it gets
/// to look.
#[derive(Debug, Default)]
struct ProcsShown {
  state: Mutex<Showing>,
  changed: Condvar,
}

#[derive(Debug, Default)]
struct Showing {
  /// The panel is on screen.
  on: bool,
  /// Times the panel was shown: the number of the current showing while `on`.
  count: u64,
  /// The list on screen has the NET column, so its rates are worth a nettop.
  net: bool,
}

impl ProcsShown {
  /// The number of the current showing while the panel is on screen.
  fn showing(&self) -> Option<u64> {
    let state = self.state.lock().unwrap();
    state.on.then_some(state.count)
  }

  fn set(&self, on: bool) {
    let mut state = self.state.lock().unwrap();
    if state.on != on {
      *state = Showing { on, count: state.count + u64::from(on), net: false };
      self.changed.notify_all();
    }
  }

  /// Whether the list on screen has the NET column; the sampler follows it on its next sample.
  fn set_net(&self, net: bool) {
    let mut state = self.state.lock().unwrap();
    state.net = state.on && net;
  }

  fn net(&self) -> bool {
    self.state.lock().unwrap().net
  }

  /// Sets the interval in `msec`; a change wakes the sampling thread. Under the lock of the
  /// state, so the thread can't miss it between its check and its wait.
  fn set_interval(&self, msec: &RwLock<u32>, interval: u32) {
    let _state = self.state.lock().unwrap();
    let mut msec = msec.write().unwrap();
    if *msec != interval {
      *msec = interval;
      self.changed.notify_all();
    }
  }

  /// Waits until `deadline`, or less once the showing isn't `showing` any more (also a hide with
  /// a show right after it) or `msec` isn't `interval`; returns the showing then.
  fn wait_change(
    &self,
    showing: Option<u64>,
    msec: &RwLock<u32>,
    interval: u32,
    deadline: Instant,
  ) -> Option<u64> {
    let timeout = deadline.saturating_duration_since(Instant::now());
    let same = |state: &mut Showing| {
      state.on.then_some(state.count) == showing && *msec.read().unwrap() == interval
    };
    let (state, _) =
      self.changed.wait_timeout_while(self.state.lock().unwrap(), timeout, same).unwrap();
    state.on.then_some(state.count)
  }
}

/// Sends `Event::Update` with metrics on every tick of the interval in `msec`: the first after
/// 100 ms, then anchored on the previous tick. A shorter interval moves the pending tick closer
/// at once, a longer one applies after it. While the panel is `shown` the update also carries
/// processes, when the tick is at least `PROCS_MIN_GAP` after the previous process sample, with
/// the average GPU power of the metrics in between to share by GPU time. Each showing gets a new
/// process sampler with a baseline, so rates don't span the hidden time, ends the metrics window
/// there unless it is shorter than `PROCS_MIN_GAP`, and moves the next tick to `PROCS_MIN_GAP`
/// after it, so the list fills in quickly (also the first tick, as the panel shows on the first
/// frame). Process samples carry their showing, so the app can drop one a hide overtook. Stops
/// once the app is gone or after a metrics error.
fn run_sampler_thread(tx: mpsc::Sender<Event>, msec: Arc<RwLock<u32>>, shown: Arc<ProcsShown>) {
  thread::spawn(move || {
    let sample = || -> WithError<()> {
      let period = |interval: u32| Duration::from_millis(interval.max(TUI_MIN_MS).into());
      let mut sampler = Sampler::new()?;
      let mut interval = *msec.read().unwrap();
      let mut last_tick = Instant::now();
      let mut tick = last_tick + Duration::from_millis(100);
      // the showing, its sampler and the start of its last sample, and the nettop for the
      // network rates, run only while the NET column is on screen (`net_on`, also when it
      // couldn't start, so it isn't tried on every tick)
      let mut procs: Option<(u64, ProcSampler, Instant)> = None;
      let (mut net, mut net_on): (Option<NetTop>, bool) = (None, false);
      // GPU energy (J) and time (s) of the metrics since the last process sample, for its GPU
      // power, and when the last metrics were taken: their window ends there
      let (mut gpu_joules, mut gpu_secs, mut metrics_at) = (0.0, 0.0, Instant::now());

      loop {
        let showing = procs.as_ref().map(|p| p.0);
        let now_showing = shown.wait_change(showing, &msec, interval, tick);
        if now_showing != showing {
          match now_showing {
            // the panel was hidden: stop sampling processes
            None => (procs, net, net_on) = (None, None, false),
            // the panel was shown (or hidden and shown again): the metrics up to now, so the GPU
            // power of the first list covers its own window; a new sampler and its baseline,
            // which has no rates yet, and the first list `PROCS_MIN_GAP` later
            Some(showing) => {
              if metrics_at.elapsed() >= PROCS_MIN_GAP {
                let metrics = Box::new(sampler.get_metrics_now()?);
                metrics_at = Instant::now();
                if tx.send(Event::Update { metrics, procs: None }).is_err() {
                  return Ok(());
                }
              }

              let (started, mut sampler) = (Instant::now(), ProcSampler::new());
              sampler.sample(0.0);
              procs = Some((showing, sampler, started));
              (gpu_joules, gpu_secs) = (0.0, 0.0);
              tick = started + PROCS_MIN_GAP;
            }
          }

          continue;
        }

        let new_interval = *msec.read().unwrap();
        if new_interval != interval {
          interval = new_interval;
          tick = tick.min(crate::next_tick(last_tick, period(interval), Instant::now()));
          continue;
        }

        // metrics first, so they stay on the tick and their windows even; processes after, as
        // their windows are coarse (>= 250 ms) and a slow `ps` delays only the list
        let metrics = Box::new(sampler.get_metrics_now()?);
        let now = Instant::now();
        let secs = now.duration_since(metrics_at).as_secs_f64();
        gpu_joules += metrics.gpu_power as f64 * secs;
        gpu_secs += secs;
        metrics_at = now;

        if procs.is_some() && shown.net() != net_on {
          net_on = !net_on;
          net = net_on.then(NetTop::start).flatten();
        }

        let list = match &mut procs {
          Some((showing, sampler, last)) if procs_due(*last, tick) => {
            *last = tick;
            let gpu_w = (gpu_joules / gpu_secs.max(f64::MIN_POSITIVE)) as f32;
            (gpu_joules, gpu_secs) = (0.0, 0.0);

            let mut list = sampler.sample(gpu_w);
            net.iter().for_each(|net| net.fill(&mut list));
            Some((*showing, list))
          }
          _ => None,
        };
        if tx.send(Event::Update { metrics, procs: list }).is_err() {
          return Ok(());
        }

        last_tick = tick;
        tick = crate::next_tick(tick, period(interval), Instant::now());
      }
    };

    if let Err(err) = sample() {
      let _ = tx.send(Event::Failed(err.to_string()));
    }
  });
}

// MARK: App

#[derive(Debug, Default)]
pub struct App {
  cfg: Config,
  /// Graph bars in three levels (blank, `▄`, `█`): Apple Terminal draws gaps between the eighth
  /// blocks.
  three_level_bars: bool,

  soc: SocInfo,
  mem: MemoryStore,

  cpu_power: PowerStore,
  gpu_power: PowerStore,
  ane_power: PowerStore,
  chip_power: PowerStore,
  sys_power: PowerStore,

  cpu_temp: TempStore,
  gpu_temp: TempStore,
  fans: FanStore,

  /// CPU clusters, lowest tier first (E / P on M1–M4, E / S on M5, P / S on M5 Pro/Max, E / P / S
  /// on M6).
  clusters: CpuClusters,
  igpu_freq: FreqStore,

  /// Process panel state with the latest process list (none until the first sample with rates).
  proc_view: ProcView,
  /// Whether the process panel is on screen; the sampling thread samples processes only then.
  procs_shown: Arc<ProcsShown>,
  /// The window of the last frame has room for the process list, whether it is shown or not;
  /// `p` works only then (no room before the first frame).
  procs_fit: bool,

  /// Whether the help overlay (`?`) is open.
  help: bool,
  /// The info overlay (`i`) of the selected process, while it is open.
  info: Option<Info>,
  /// The kill popup (`k`) for the selected process.
  kill: Kill,
  /// The options page (`o`), while it is open.
  options: Option<Options>,

  /// Whether the Mac page (`m`) is on screen in place of the metrics and the process list.
  system: bool,
  /// The latest sample, for the Mac page and the disk and network rates.
  latest: Metrics,
  /// macOS version and build, such as `27.2.1 (26B131)`.
  os: String,
}

impl App {
  pub fn new() -> WithError<Self> {
    Ok(Self { os: system::os_version(), ..Self::from_parts(SocInfo::new()?, Config::load()) })
  }

  /// App for the chip `soc` with the settings `cfg`. The CPU clusters come from the chip, so the
  /// first frame already has their boxes and the chip title its core counts.
  fn from_parts(soc: SocInfo, cfg: Config) -> Self {
    let clusters = CpuClusters::from_soc(&soc);
    let mut proc_view = ProcView::new(cfg.proc_sort, cfg.proc_sort_desc);
    proc_view.show(cfg.proc_columns.as_deref());
    Self { cfg, soc, clusters, proc_view, ..Default::default() }
  }

  fn update_metrics(&mut self, mut data: Metrics) {
    self.cpu_power.push(data.cpu_power as f64);
    self.gpu_power.push(data.gpu_power as f64);
    self.ane_power.push(data.ane_power as f64);
    self.chip_power.push(data.chip_power as f64);
    self.sys_power.push(data.sys_power as f64);

    self.clusters.push(&data);
    let igpu = FreqSample::new(data.gpu_freq_mhz, data.gpu_scaled_ratio, data.gpu_active_ratio);
    self.igpu_freq.push(igpu);

    self.cpu_temp.push(data.temp.cpu_temp_avg);
    self.gpu_temp.push(data.temp.gpu_temp_avg);
    self.fans.push(std::mem::take(&mut data.fans));

    self.mem.push(&data.memory);
    self.latest = data;
  }

  fn procs_visible(&self) -> bool {
    self.procs_shown.showing().is_some()
  }

  /// Follows the process list visibility (`p` or auto-hidden). A hidden panel drops its
  /// list, so it reads "collecting…" when shown again instead of showing stale rows, and ends
  /// filter input and closes the overlays, so keys don't go to something that isn't on screen.
  fn set_procs_visible(&mut self, visible: bool) {
    self.procs_shown.set(visible);
    if !visible {
      self.proc_view.clear();
      self.info = None;
      self.kill.close();
    }
  }

  /// Stores a process sample started in the panel's `showing`. Only one of the current showing
  /// gets in: one still in flight when the panel got hidden is dropped, also when the panel is
  /// back by now, so a re-shown panel reads "collecting…" until its own first sample. In a VM no
  /// process has a power reading: process energy doesn't move there.
  fn update_procs(&mut self, showing: u64, mut procs: Vec<ProcInfo>) {
    if self.soc.vm {
      procs.iter_mut().for_each(|proc| proc.cpu_power_w = None);
    }
    if self.procs_shown.showing() == Some(showing) {
      self.proc_view.set_procs(procs);
      if let Some(info) = &mut self.info
        && !self.proc_view.paused
      {
        info.update_proc(self.proc_view.procs().unwrap_or_default());
        info.refresh(&*self.kill.sys);
      }
    }
  }

  /// Applies one event. Returns `Break` when the app should quit. Keys can change the interval,
  /// which `msec` hands on to the sampling thread.
  fn handle_event(&mut self, event: Event, msec: &RwLock<u32>) -> ControlFlow<()> {
    let flow = match event {
      Event::Key(key) => self.handle_key(key),
      // a click in the options page can change the interval
      Event::Mouse(mouse) => {
        self.handle_mouse(mouse);
        ControlFlow::Continue(())
      }
      Event::Update { metrics, procs } => {
        self.update_metrics(*metrics);
        if let Some((showing, procs)) = procs {
          self.update_procs(showing, procs);
        }

        return ControlFlow::Continue(());
      }
      // switching away is done typing: keys back as shortcuts, the filter stays
      Event::FocusLost => {
        self.proc_view.end_typing();
        self.info.iter_mut().for_each(|info| info.typing = false);
        return ControlFlow::Continue(());
      }
      Event::Resize => return ControlFlow::Continue(()),
      Event::Failed(_) => return ControlFlow::Break(()),
    };

    self.procs_shown.set_interval(msec, self.cfg.interval());
    flow
  }

  /// Applies a key press; `Break` quits. Outside a typed filter, Ctrl, Alt or Cmd with a key does
  /// nothing (but Ctrl-C quits), a letter of a Russian or Ukrainian layout is the Latin one in its
  /// place, and `q` is Esc while there is something to close, else it quits. A key closes the help
  /// and does what it does (`?` and Esc only close it). The options, the info overlay and the kill
  /// popup take every key, then the process panel on screen goes first, and takes every key but
  /// Ctrl-C while a filter is typed.
  fn handle_key(&mut self, key: KeyEvent) -> ControlFlow<()> {
    if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
      return ControlFlow::Break(());
    }
    // `copied` shows until the next key
    self.proc_view.copied = false;

    let typing = self.proc_view.typing() || self.info.as_ref().is_some_and(|info| info.typing);
    let key = match key.code {
      _ if typing => key,
      _ if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
      {
        return ControlFlow::Continue(());
      }
      KeyCode::Char(c) => KeyEvent::new(KeyCode::Char(latin(c)), key.modifiers),
      _ => key,
    };

    let key = match key.code {
      KeyCode::Char('q') if !typing && self.closes() => KeyEvent::from(KeyCode::Esc),
      KeyCode::Char('q') if !typing => return ControlFlow::Break(()),
      _ => key,
    };

    let help = std::mem::take(&mut self.help);
    if help && matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
      return ControlFlow::Continue(());
    }

    if self.options.is_some() {
      self.options_key(key.code);
      return ControlFlow::Continue(());
    }

    // `m` `o` `p` close the info overlay and go on to their screen; `p` is the list under it
    let leaves =
      |info: &mut Info| !info.typing && matches!(key.code, KeyCode::Char('m' | 'o' | 'p'));
    if self.info.as_mut().is_some_and(leaves) {
      self.info = None;
      if key.code == KeyCode::Char('p') {
        return ControlFlow::Continue(());
      }
    }

    if let Some(mut info) = self.info.take() {
      // the help opens over it, unless `?` is typed into its filter; the overlay sees the key
      // too (it clears `copied`)
      if key.code == KeyCode::Char(' ') && !info.typing {
        self.proc_view.toggle_pause();
      }

      self.help = key.code == KeyCode::Char('?') && !info.typing;
      self.info = info.handle_key(key, &*self.kill.sys).then_some(info);
      return ControlFlow::Continue(());
    }
    if self.kill.is_open() {
      self.kill.handle_key(key);
      return ControlFlow::Continue(());
    }

    if self.procs_visible() && self.update_proc_view(|view| view.handle_key(key)) {
      return ControlFlow::Continue(());
    }

    match key.code {
      KeyCode::Esc if self.system => self.system = false,
      KeyCode::Char('?') => self.help = true,
      KeyCode::Char('m') | KeyCode::Tab | KeyCode::BackTab => self.system = !self.system,
      // from the Mac page `o` goes to the options and `p` to the list; the settings of the metrics
      // wait for them
      KeyCode::Char('o') if self.system => {
        (self.system, self.options) = (false, Some(Options::default()))
      }
      KeyCode::Char('p') if self.system => self.go_to_procs(),
      KeyCode::Char('r' | 'v' | '+' | '=' | '-') if self.system => {}
      KeyCode::Char('o') => self.options = Some(Options::default()),
      KeyCode::Char('r') => self.cfg.toggle_ratio_mode(),
      KeyCode::Char('+') => self.cfg.inc_interval(),
      KeyCode::Char('=') => self.cfg.inc_interval(), // fallback to press without shift
      KeyCode::Char('-') => self.cfg.dec_interval(),
      // a window too small for the list keeps it hidden whatever the setting says, so `p` would
      // change a setting without a change on screen
      KeyCode::Char('p') if self.procs_fit => self.cfg.toggle_procs(),
      KeyCode::Char('v') => self.cfg.toggle_view_type(),
      // the last `Char` arm: it takes every character left while the list is on screen
      KeyCode::Char(_) | KeyCode::Enter | KeyCode::Right if self.procs_visible() => {
        self.act(key.code)
      }
      _ => {}
    }

    ControlFlow::Continue(())
  }

  /// `p` from another screen: back to the list, shown again when it was hidden and the window has
  /// room for it.
  fn go_to_procs(&mut self) {
    (self.system, self.options) = (false, None);
    if !self.cfg.show_procs && self.procs_fit {
      self.cfg.toggle_procs();
    }
  }

  /// Whether `q` is Esc rather than quit: the help, the options, an overlay or a popup is open,
  /// the Mac page is on screen, or the list on screen has a filter. A selection alone doesn't
  /// count.
  fn closes(&self) -> bool {
    let (open, filter) = (self.options.is_some() || self.info.is_some(), self.proc_view.filter());
    let list = self.procs_visible() && !filter.is_empty();
    self.help || open || self.kill.is_open() || self.system || list
  }

  /// A key on the selected process: Enter, `i` or → opens its files (← closes them), `k` the kill
  /// popup (neither on an exited one), `e` shows its exe in Finder, `c` copies its path.
  fn act(&mut self, code: KeyCode) {
    let Some(proc) = self.proc_view.selected() else { return };
    match code {
      KeyCode::Enter | KeyCode::Char('i') | KeyCode::Right if !self.proc_view.exited(proc) => {
        self.info = Some(Info::new(proc, &*self.kill.sys))
      }
      KeyCode::Char('k') if !self.proc_view.exited(proc) => self.kill.open(proc),
      KeyCode::Char('e') if !proc.path.is_empty() => self.kill.sys.reveal(&proc.path),
      KeyCode::Char('c') if !proc.path.is_empty() => {
        self.kill.sys.copy(&proc.path);
        self.proc_view.copied = true;
      }
      _ => {}
    }
  }

  /// Whether the mouse is captured: only for the process list on screen or the options page, and
  /// not under the help, so the terminal handles clicks there (its link, text selection).
  fn wants_mouse(&self) -> bool {
    (self.procs_visible() || self.options.is_some()) && !self.help
  }

  /// Applies a mouse event at the cells of the last frame to the process list, only while the
  /// mouse is captured (events still on the way when capture turns off are dropped). While an
  /// overlay or the options page is open, they go to it; under the help to nothing.
  fn handle_mouse(&mut self, mouse: MouseEvent) {
    if self.help {
      return;
    }
    self.proc_view.copied = false;
    if self.options.is_some() {
      self.options_mouse(mouse);
    } else if let Some(info) = &mut self.info {
      info.handle_mouse(mouse);
    } else if self.kill.is_open() {
      self.kill.handle_mouse(mouse);
    } else if self.wants_mouse() && self.update_proc_view(|view| view.handle_mouse(mouse)) {
      self.act(KeyCode::Enter);
    }
  }

  /// Runs `f` on the process panel state and saves a changed sort order or choice of columns.
  fn update_proc_view<R>(&mut self, f: impl FnOnce(&mut ProcView) -> R) -> R {
    let sort = (self.proc_view.sort, self.proc_view.sort_desc);
    let columns = self.proc_view.columns.clone();
    let result = f(&mut self.proc_view);
    if (self.proc_view.sort, self.proc_view.sort_desc) != sort {
      self.cfg.set_proc_sort(self.proc_view.sort, self.proc_view.sort_desc);
    }

    if self.proc_view.columns != columns {
      self.cfg.set_proc_columns(self.proc_view.columns.clone());
    }

    result
  }

  /// Screen layout for the current settings and metrics.
  fn layout(&self, area: Rect) -> LayoutPlan {
    // the options page takes the place of the list, shown or hidden
    let procs = self.cfg.show_procs || self.options.is_some();
    let clusters = self.clusters.items.len();
    compute_layout(area, procs, clusters, !self.soc.vm)
  }

  /// Layout of a frame for the window `area`, with the state that follows the window updated
  /// before anything is drawn: whether the process list fits, and whether it is on screen.
  fn layout_frame(&mut self, area: Rect) -> LayoutPlan {
    self.procs_fit = layout::procs_fit(area);
    let plan = self.layout(area);
    self.set_procs_visible(plan.proc.is_some() && self.cfg.show_procs && !self.system);
    plan
  }

  fn render(&mut self, f: &mut Frame) {
    let plan = self.layout_frame(f.area());

    // the key hints go on the lowest box: the process box or the options page, or the metrics box
    if self.system {
      self.render_system(f, f.area());
    } else if plan.proc.is_some() || self.options.is_none() {
      self.render_metrics_box(f, &plan);
    }

    if let Some(r) = plan.proc.filter(|_| !self.system && self.options.is_none()) {
      self.render_proc_box(f, r);
      self.info.iter_mut().for_each(|info| info.render(f, r, self.proc_view.paused));
      self.kill.render(f, r);
    }

    // in place of the list, or over the whole screen when it has no room for the list
    self.render_options(f, plan.proc.unwrap_or(f.area()));

    if self.help {
      // the bottom row keeps the key hints of the screen
      let area = f.area();
      help::render(f, Rect { height: area.height.saturating_sub(1), ..area });
    }
  }

  pub fn run_loop(&mut self, interval: Option<u32>) -> WithError<()> {
    // an interval from `-i` is used for this run only, the saved one stays
    if let Some(interval) = interval {
      self.cfg.set_run_interval(interval);
    }
    let msec = Arc::new(RwLock::new(self.cfg.interval()));

    let (tx, rx) = mpsc::channel::<Event>();
    run_sampler_thread(tx.clone(), msec.clone(), self.procs_shown.clone());

    // the guard restores the terminal on every way out of here, `?` included
    let (mut term, _guard) = enter_term()?;
    run_inputs_thread(tx.clone());
    self.three_level_bars = theme::detect_three_level_bars();

    let mut mouse = false;
    loop {
      term.draw(|f| self.render(f))?;
      mouse = set_mouse_capture(&mut stdout(), mouse, self.wants_mouse())?;
      let event = rx.recv()?;
      if let Event::Failed(err) = event {
        return Err(err.into());
      }
      if self.handle_event(event, &msec).is_break() {
        break;
      }
    }

    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use std::num::NonZeroU16;
  use std::ops::ControlFlow;
  use std::sync::RwLock;
  use std::sync::atomic::AtomicBool;
  use std::time::{Duration, Instant};

  use macmon::{CpuTierInfo, CpuTierMetrics, FanMetric, MemMetrics, Metrics, SocInfo, TempMetrics};
  use ratatui::Terminal;
  use ratatui::backend::TestBackend;
  use ratatui::buffer::{Buffer, CellDiffOption};
  use ratatui::crossterm::ExecutableCommand;
  use ratatui::crossterm::event::{
    EnableMouseCapture, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
  };
  use ratatui::layout::Margin;
  use ratatui::style::{Color, Modifier};

  use super::kill::tests::FakeSys;
  use super::layout::Metric;
  use super::theme::{self, gradient};
  use super::{App, Event, ProcsShown, procs_due, restore_term_once};
  use crate::config::{Config, ProcSort, RatioMode, TUI_MIN_MS, TempConfig, ViewType};
  use crate::fds::{Kind, OpenFile};
  use crate::procs::ProcInfo;

  pub(super) fn key(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
  }

  pub(super) fn press(app: &mut App, code: KeyCode) -> ControlFlow<()> {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
  }

  pub(super) fn mouse(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
    MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE }
  }

  pub(super) fn click(app: &mut App, x: u16, y: u16) {
    app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y))
  }

  /// Screen column where `text` starts in the rendered `line`.
  pub(super) fn x_of(line: &str, text: &str) -> u16 {
    let i = line.find(text).unwrap_or_else(|| panic!("no {text:?} in {line}"));
    line[..i].chars().count() as u16
  }

  fn test_soc() -> SocInfo {
    let tier = |label: &str| CpuTierInfo { label: label.to_string(), cores: 6, freqs: vec![] };
    SocInfo {
      chip_name: "Apple M3 Pro".to_string(),
      memory_gb: 36,
      cpu_tiers: vec![tier("E"), tier("P")],
      gpu_cores: 18,
      ..Default::default()
    }
  }

  /// Sampled CPU tier `label` with no per-core metrics.
  fn cpu_tier(label: &str, freq_mhz: u32, scaled_ratio: f32, active_ratio: f32) -> CpuTierMetrics {
    let label = label.to_string();
    CpuTierMetrics { label, freq_mhz, scaled_ratio, active_ratio, cores: vec![] }
  }

  fn test_metrics() -> Metrics {
    Metrics {
      temp: TempMetrics { cpu_temp_avg: Some(45.0), gpu_temp_avg: Some(40.0) },
      memory: MemMetrics {
        ram_total: 36 << 30,
        ram_usage: 20 << 30,
        swap_total: 2 << 30,
        swap_usage: 1 << 30,
        ..Default::default()
      },
      fans: vec![FanMetric { name: "fan0".to_string(), rpm: 1200, max_rpm: Some(6000) }],
      cpu_tiers: vec![cpu_tier("E", 1800, 0.42, 0.5), cpu_tier("P", 3200, 0.77, 0.8)],
      gpu_freq_mhz: 1400,
      gpu_scaled_ratio: 0.23,
      gpu_active_ratio: 0.3,
      cpu_power: 4.5,
      gpu_power: 2.0,
      ane_power: 0.1,
      chip_power: 6.6,
      sys_power: 12.0,
      ..Default::default()
    }
  }

  /// App for `test_soc` with a few samples of `test_metrics` changed by `edit`.
  fn test_app_with(edit: impl Fn(&mut Metrics)) -> App {
    let mut app = App::from_parts(test_soc(), Config::default());
    for _ in 0..3 {
      let mut metrics = test_metrics();
      edit(&mut metrics);
      app.update_metrics(metrics);
    }
    app
  }

  pub(super) fn test_app() -> App {
    test_app_with(|_| {})
  }

  /// `test_app` saving its settings to `file`.
  pub(super) fn saving_app(file: &TempConfig) -> App {
    App { cfg: Config::load_from(Some(file.path())), ..test_app() }
  }

  pub(super) fn render_buffer(app: &mut App, width: u16, height: u16) -> Buffer {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|f| app.render(f)).unwrap();
    term.backend().buffer().clone()
  }

  /// Text of the whole frame, row after row.
  fn screen_text(buf: &Buffer) -> String {
    buf.content.iter().map(|cell| cell.symbol()).collect()
  }

  pub(super) fn render_to_string(app: &mut App, width: u16, height: u16) -> String {
    screen_text(&render_buffer(app, width, height))
  }

  pub(super) fn row(buf: &Buffer, y: u16) -> String {
    (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
  }

  /// Screen row where the process box starts in a 200x50 window: right under the metrics box, 40 %
  /// of the height.
  pub(super) const PROC_Y: u16 = 20;

  /// Text of row `y` of the process box in a 200x50 window: 0 is the title, 1 the header.
  pub(super) fn proc_row(buf: &Buffer, y: u16) -> String {
    row(buf, PROC_Y + y)
  }

  /// Processes that all have a power reading, without readable paths.
  fn test_procs() -> Vec<ProcInfo> {
    let proc = |pid: i32, name: &str| ProcInfo {
      pid,
      name: name.to_string(),
      path: String::new(),
      app: None,
      user: "root".to_string(),
      cpu_pct: 12.5,
      cpu_time_ns: 0,
      mem_bytes: 64 << 20,
      cpu_power_w: Some(0.5),
      gpu_power_w: 0.0,
      gpu_pct: 3.0,
      disk_bps: Some(0),
      net_bps: Some(0),
      started: None,
    };
    vec![proc(1, "launchd"), proc(631, "WindowServer"), proc(2301, "Safari")]
  }

  /// Path of the varied processes.
  const WINDOW_SERVER: &str =
    "/System/Library/PrivateFrameworks/SkyLight.framework/Versions/A/Resources/WindowServer";

  /// Processes with different values, one of them (root's launchd) without a power or disk reading
  /// and a start time; the others started at the second of their pid, as in `FakeSys`.
  pub(super) fn varied_procs() -> Vec<ProcInfo> {
    let path = |name: &str| match name {
      "launchd" => "/sbin/launchd".to_string(),
      "WindowServer" => WINDOW_SERVER.to_string(),
      _ => format!("/Applications/{name}.app/Contents/MacOS/{name}"),
    };
    let rates = |name: &str| match name {
      "launchd" => (0, 12 << 10),
      "WindowServer" => (0, 0),
      _ => (150 << 20, 3 << 20),
    };
    let proc = |pid: i32, name: &str, cpu, secs: u64, mem_mb: u64, power_w, gpu_pct| ProcInfo {
      pid,
      name: name.to_string(),
      path: path(name),
      app: match name {
        "launchd" | "WindowServer" => None,
        _ => Some(name.to_string()),
      },
      user: if pid < 100 { "root" } else { "vlad" }.to_string(),
      cpu_pct: cpu,
      cpu_time_ns: secs * 1_000_000_000,
      mem_bytes: mem_mb << 20,
      cpu_power_w: power_w,
      gpu_power_w: 0.0,
      gpu_pct,
      disk_bps: (pid >= 100).then_some(rates(name).0),
      net_bps: Some(rates(name).1),
      started: (pid >= 100).then_some((pid as u64, 0)),
    };
    vec![
      proc(1, "launchd", 0.0, 3 * 3600 + 25 * 60 + 7, 20, None, 0.0),
      proc(631, "WindowServer", 25.0, 2 * 86_400 + 5 * 3600, 300, Some(1.5), 40.0),
      proc(2301, "Safari", 12.0, 754, 1536, Some(0.8), 5.0),
    ]
  }

  /// Hands `procs` to `app` as a sample of the panel's latest showing.
  fn put_procs(app: &mut App, procs: Vec<ProcInfo>) {
    let showing = app.procs_shown.state.lock().unwrap().count;
    app.update_procs(showing, procs);
  }

  /// `app` with the process panel on screen at 200x50 and `procs` in it.
  pub(super) fn with_procs(mut app: App, procs: Vec<ProcInfo>) -> App {
    render_buffer(&mut app, 200, 50);
    put_procs(&mut app, procs);
    app
  }

  /// `test_app` with the process panel on screen at 200x50 and `procs` in it.
  fn app_with_procs(procs: Vec<ProcInfo>) -> App {
    with_procs(test_app(), procs)
  }

  /// App with 100 processes `proc0`… (pids 1000…) in the same order by CPU and pid; 27 of them
  /// fit in a 200x50 window.
  fn hundred_procs_app() -> App {
    let procs = (0..100).map(|i| ProcInfo {
      pid: 1000 + i,
      name: format!("proc{i}"),
      ..test_procs()[0].clone()
    });
    let mut app = app_with_procs(procs.collect());
    render_buffer(&mut app, 200, 50);
    app
  }

  // Synthetic frame for the GitHub social preview, see scripts/social-card.py
  #[test]
  #[ignore]
  fn dump_card_screen() {
    let tier = |label: &str, cores| CpuTierInfo { label: label.to_string(), cores, freqs: vec![] };
    let soc = SocInfo {
      chip_name: "Apple M5 Pro".to_string(),
      memory_gb: 48,
      cpu_tiers: vec![tier("P", 12), tier("S", 6)],
      gpu_cores: 20,
      ..Default::default()
    };
    let mut cfg = Config::default();
    cfg.proc_sort = ProcSort::Power;
    let mut app = App::from_parts(soc, cfg);

    let mut seed = 7u32;
    let mut noise = move || {
      seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
      (seed >> 16) as f32 / 65_536.0
    };

    for i in 0..240 {
      let t = i as f32;
      let e = (0.35 + 0.2 * (t / 6.0).sin() + 0.25 * noise()).clamp(0.05, 0.95);
      let pc = (0.6 + 0.25 * (t / 9.0).sin() + 0.2 * noise()).clamp(0.05, 0.98);
      let g = (0.55 + 0.3 * (t / 13.0).cos() + 0.15 * noise()).clamp(0.05, 0.98);

      let mut m = test_metrics();
      m.temp =
        TempMetrics { cpu_temp_avg: Some(48.0 + 30.0 * pc), gpu_temp_avg: Some(42.0 + 25.0 * g) };
      m.memory = MemMetrics {
        ram_total: 48 << 30,
        ram_usage: ((28.0 + 6.0 * (t / 40.0).sin()) * (1u64 << 30) as f32) as u64,
        swap_total: 4 << 30,
        swap_usage: 1 << 30,
        pressure_level: Some(0),
        pressure_percent: Some((35.0 + 30.0 * (t / 30.0).sin().abs()) as u8),
        ..Default::default()
      };

      m.cpu_tiers = vec![cpu_tier("P", 3900, e * 0.9, e), cpu_tier("S", 4600, pc * 0.95, pc)];
      m.gpu_freq_mhz = 1578;
      m.gpu_scaled_ratio = g * 0.9;
      m.gpu_active_ratio = g;

      m.cpu_power = 3.0 + 28.0 * pc;
      m.gpu_power = 1.0 + 22.0 * g;
      m.ane_power = 0.6 + 0.5 * (t / 4.0).sin().abs();
      m.ram_power = 0.6 + 2.0 * pc;
      m.chip_power = m.cpu_power + m.gpu_power + m.ane_power + m.ram_power;
      m.sys_power = m.chip_power + 9.0;

      m.fans = vec![FanMetric {
        name: "fan0".to_string(),
        rpm: (1800.0 + 2400.0 * pc) as u32,
        max_rpm: Some(5800),
      }];
      app.update_metrics(m);
    }

    let (w, h) = (92, 27);
    render_buffer(&mut app, w, h);

    let proc =
      |pid: i32, name: &str, user: &str, cpu: f32, mins: u64, mem_mb: u64, power, gpu| ProcInfo {
        pid,
        name: name.to_string(),
        path: String::new(),
        app: None,
        user: user.to_string(),
        cpu_pct: cpu,
        cpu_time_ns: mins * 60_000_000_000,
        mem_bytes: mem_mb << 20,
        cpu_power_w: power,
        gpu_power_w: 0.0,
        gpu_pct: gpu,
        disk_bps: None,
        net_bps: None,
        started: Some((pid as u64, 0)),
      };
    put_procs(
      &mut app,
      vec![
        proc(4120, "ollama", "dev", 412.0, 95, 18_400, Some(14.2), 71.0),
        proc(3881, "rustc", "dev", 612.0, 12, 2_150, Some(9.8), 0.0),
        proc(3790, "cargo", "dev", 38.0, 14, 310, Some(1.1), 0.0),
        proc(512, "WindowServer", "_windowserver", 24.0, 2_900, 640, None, 9.0),
        proc(2210, "Safari", "dev", 11.0, 340, 1_420, Some(0.7), 3.0),
        proc(2655, "node", "dev", 18.0, 210, 880, Some(0.6), 0.0),
        proc(2302, "Code Helper (GPU)", "dev", 6.0, 150, 420, Some(0.4), 4.0),
        proc(1, "launchd", "root", 0.3, 410, 24, None, 0.0),
        proc(301, "kernel_task", "root", 9.0, 5_200, 2_048, None, 0.0),
        proc(2811, "Docker", "dev", 4.0, 600, 3_900, Some(0.3), 0.0),
        proc(2490, "Terminal", "dev", 2.0, 120, 180, Some(0.1), 0.5),
        proc(1800, "mds_stores", "root", 3.0, 90, 160, None, 0.0),
        proc(2101, "Finder", "dev", 0.8, 45, 210, Some(0.05), 0.2),
        proc(2958, "python3", "dev", 7.5, 25, 640, Some(0.3), 0.0),
        proc(410, "sshd", "root", 0.1, 3, 12, None, 0.0),
        proc(2730, "git", "dev", 1.5, 1, 48, Some(0.08), 0.0),
        proc(1650, "photoanalysisd", "dev", 0.5, 30, 150, Some(0.02), 0.0),
      ],
    );
    let buf = render_buffer(&mut app, w, h);
    let cells: Vec<_> = buf
      .content
      .iter()
      .map(|c| {
        serde_json::json!([
          c.symbol(),
          format!("{:?}", c.fg),
          format!("{:?}", c.bg),
          c.modifier.bits()
        ])
      })
      .collect();
    let out = std::env::var("CARD_OUT").unwrap();
    std::fs::write(out, serde_json::json!({"w": w, "h": h, "cells": cells}).to_string()).unwrap();
  }

  fn shown_pids(app: &App) -> Vec<i32> {
    app.proc_view.rows().map(|p| p.pid).collect()
  }

  #[test]
  fn restoring_the_terminal_turns_mouse_capture_off_once() {
    let active = AtomicBool::new(true);
    let mut out = vec![];
    let mut raw_off = 0;
    assert!(restore_term_once(&active, &mut out, || {
      raw_off += 1;
      Ok(())
    }));

    // every mouse mode that mouse capture turns on goes off, then back to the main screen
    let text = String::from_utf8(out).unwrap();
    let mut on = vec![];
    on.execute(EnableMouseCapture).unwrap();
    let on = String::from_utf8(on).unwrap();
    let modes: Vec<&str> = on.split("\x1b[?").filter_map(|mode| mode.strip_suffix('h')).collect();
    assert_eq!(modes.len(), 5, "{on:?}");
    for mode in modes {
      assert!(text.contains(&format!("\x1b[?{mode}l")), "{mode} stays on: {text:?}");
    }
    assert!(text.contains("\x1b[?1004l"), "focus reports stay on: {text:?}");
    // the main screen, with the cursor that drawing hid (a panic never drops the terminal)
    assert!(text.ends_with("\x1b[?1049l\x1b[?25h"), "{text:?}");
    assert_eq!(raw_off, 1);

    // the normal exit, the guard of an error return and the panic hook can all get here: only
    // the first one writes anything
    let mut out = vec![];
    assert!(!restore_term_once(&active, &mut out, || {
      raw_off += 1;
      Ok(())
    }));
    assert!(out.is_empty());
    assert_eq!(raw_off, 1);
  }

  #[test]
  fn quit_keys_break() {
    let mut app = App::default();
    assert_eq!(app.handle_key(key('q')), ControlFlow::Break(()));

    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(app.handle_key(ctrl_c), ControlFlow::Break(()));
  }

  #[test]
  fn setting_keys_change_and_save_the_config() {
    let file = TempConfig::new("setting_keys_change_and_save_the_config");
    let mut app = saving_app(&file);

    // r: active ratios, E-CPU 50 % instead of 42 %
    assert!(app.handle_key(key('r')).is_continue());
    assert_eq!(file.saved()["ratio_mode"], "Active");
    assert!(render_to_string(&mut app, 200, 50).contains("╭─ E-CPU 50% @ 1800 MHz ─"));

    // -/+ step the interval along its ladder; `=` is `+` without shift
    for (c, interval) in [('+', 2000), ('=', 5000), ('-', 2000)] {
      assert!(app.handle_key(key(c)).is_continue());
      let saved = (app.cfg.interval(), file.saved()["interval"].clone());
      assert_eq!(saved, (interval, interval.into()), "{c}");
    }

    // v: the load boxes become gauges filled to the load, saved under the released name
    assert!(app.handle_key(key('v')).is_continue());
    assert_eq!(file.saved()["view_type"], "Gauge");
    let buf = render_buffer(&mut app, 200, 50);
    let gauge = app.layout(buf.area).boxes[0].1.inner(Margin::new(1, 1));
    let filled = (f64::from(gauge.width) * 0.5).round() as usize;
    let line = format!("{}{}", "█".repeat(filled), " ".repeat(usize::from(gauge.width) - filled));
    for y in gauge.top()..gauge.bottom() {
      let cells: String = (gauge.left()..gauge.right()).map(|x| buf[(x, y)].symbol()).collect();
      assert_eq!(cells, line, "row {y}");
    }
    // the key hints show the interval in seconds
    let hints = " procs | options | mac | -/+ 2s | ? ─╯";
    assert!(row(&buf, 49).ends_with(hints), "{}", row(&buf, 49));

    assert!(app.handle_key(key('v')).is_continue());
    assert_eq!(app.cfg.view_type, ViewType::Graph);
    assert_eq!(file.saved()["view_type"], "Sparkline");
  }

  #[test]
  fn p_toggles_the_list_unless_the_window_is_too_small() {
    let file = TempConfig::new("p_toggles_the_list_unless_the_window_is_too_small");
    let mut app = with_procs(saving_app(&file), varied_procs());
    assert!(app.procs_visible());

    // hidden: the metrics take the whole screen, and no process is sampled
    assert!(app.handle_key(key('p')).is_continue());
    assert_eq!(file.saved()["show_procs"], false);
    let buf = render_buffer(&mut app, 200, 50);
    assert_eq!(app.layout(buf.area).top, Some(buf.area));
    assert!(!screen_text(&buf).contains("WindowServer") && !app.procs_visible());

    // shown again: collecting until the next sample
    assert!(app.handle_key(key('p')).is_continue());
    assert_eq!(file.saved()["show_procs"], true);
    assert!(render_to_string(&mut app, 200, 50).contains("collecting…"));
    assert!(app.procs_visible());

    // a window too small for the list keeps it hidden whatever the setting: `p` changes nothing
    render_buffer(&mut app, 100, 12);
    assert!(!app.procs_visible());
    assert!(app.handle_key(key('p')).is_continue());
    assert!(app.cfg.show_procs);
  }

  #[test]
  fn help_opens_over_the_screen_and_lets_the_keys_through() {
    let file = TempConfig::new("help_opens_over_the_screen_and_lets_the_keys_through");
    let mut app = with_procs(saving_app(&file), varied_procs());
    assert!(press(&mut app, KeyCode::Down).is_continue());
    let screen = render_to_string(&mut app, 200, 50);

    // `q`, Esc and `?` only close it
    for close in [KeyCode::Char('q'), KeyCode::Esc, KeyCode::Char('?')] {
      assert!(app.handle_key(key('?')).is_continue());
      let help = render_to_string(&mut app, 200, 50);
      assert!(help.contains("╭─ help ─") && help.contains("o        options"));
      assert!(press(&mut app, close).is_continue() && !app.help, "{close:?}");
      assert_eq!(render_to_string(&mut app, 200, 50), screen);
    }

    assert!(!file.path().exists(), "nothing saved");

    // another key closes it and does what it does
    assert!(app.handle_key(key('?')).is_continue() && app.handle_key(key('v')).is_continue());
    assert!(!app.help && app.cfg.view_type == ViewType::Gauge);
    assert_eq!(app.proc_view.selected_pid(), Some(631));

    // without the list the same help, `p` to show it first
    assert!(app.handle_key(key('p')).is_continue() && app.handle_key(key('?')).is_continue());
    let help = render_to_string(&mut app, 200, 50);
    assert!(help.contains("╭─ help ─") && help.contains("p        show / hide the process list"));
    assert!(help.contains("/        filter"));
  }

  #[test]
  fn m_o_and_p_go_to_their_screen_from_every_screen() {
    let mut app = with_procs(test_app(), varied_procs());
    // the Mac page and the options go to each other
    assert!(app.handle_key(key('m')).is_continue() && app.handle_key(key('o')).is_continue());
    assert!(!app.system && app.options.is_some());
    assert!(app.handle_key(key('m')).is_continue() && app.system && app.options.is_none());

    // `p` from the Mac page goes to the list, and shows it when it was hidden
    assert!(app.handle_key(key('p')).is_continue() && !app.system && app.cfg.show_procs);
    assert!(app.handle_key(key('p')).is_continue() && !app.cfg.show_procs);
    assert!(app.handle_key(key('m')).is_continue() && app.handle_key(key('p')).is_continue());
    assert!(!app.system && app.cfg.show_procs);

    // the files of a process close for them, `p` back to the list under them; while typed into
    // they are text
    for c in ['m', 'o', 'p'] {
      let (mut app, _fake) = info_app();
      assert!(app.handle_key(key('i')).is_continue() && app.handle_key(key(c)).is_continue());

      let went = match c {
        'm' => app.system,
        'o' => app.options.is_some(),
        _ => app.cfg.show_procs,
      };

      assert!(app.info.is_none() && went, "{c}");
    }

    let (mut app, _fake) = info_app();
    for c in ['i', '/', 'm'] {
      assert!(app.handle_key(key(c)).is_continue());
    }

    assert!(app.info.as_ref().is_some_and(|info| info.typing) && !app.system);
  }

  #[test]
  fn right_opens_the_files_and_left_closes_them() {
    let (mut app, _fake) = info_app();
    assert!(press(&mut app, KeyCode::Right).is_continue() && app.info.is_some());
    assert!(press(&mut app, KeyCode::Left).is_continue() && app.info.is_none());

    // while typed into its filter, ← moves the cursor
    assert!(
      press(&mut app, KeyCode::Right).is_continue() && app.handle_key(key('/')).is_continue()
    );
    assert!(press(&mut app, KeyCode::Left).is_continue() && app.info.is_some());
  }

  #[test]
  fn help_draws_in_any_window_even_without_rows_or_columns() {
    for (width, height) in [(5, 0), (0, 5), (0, 0), (1, 1), (3, 2), (80, 1), (1, 24)] {
      let mut app = with_procs(test_app(), varied_procs());
      assert!(app.handle_key(key('?')).is_continue());
      render_buffer(&mut app, width, height); // must not panic
      assert!(app.help, "{width}x{height}");
    }
  }

  #[test]
  fn help_links_github_and_the_support_page_centered_and_only_when_the_line_fits() {
    let link = |text: &str, url: &str| format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\");
    let star = link("Star it on GitHub", "https://github.com/vladkens/macmon");
    let coffee = link("buy me a coffee", "https://buymeacoffee.com/vladkens");
    let mut app = with_procs(test_app(), varied_procs());
    assert!(app.handle_key(key('?')).is_continue());

    let buf = render_buffer(&mut app, 200, 50);
    let find = |link: &str| buf.content.iter().position(|cell| cell.symbol() == link);
    let (at, end) = (find(&star).expect("no star link"), find(&coffee).expect("no coffee link"));
    for (i, width) in [(at, 17), (end, 15)] {
      assert_eq!(
        buf.content[i].diff_option,
        CellDiffOption::ForcedWidth(NonZeroU16::new(width).unwrap())
      );
    }

    // centered: as many blank cells on each side up to the box borders, ±1; the line is
    // "Like macmon? " (13 cells), the first link, " or ", the second link (15 cells)
    let (x, y) = ((at % 200) as u16, (at / 200) as u16);
    let end_x = (end % 200) as u16 + 15;
    assert_eq!((end / 200) as u16, y);
    let blank = |x: u16| buf[(x, y)].symbol() == " ";
    let left = (0..x - 13).rev().take_while(|&x| blank(x)).count();
    let right = (end_x..200).take_while(|&x| blank(x)).count();
    assert!(left.abs_diff(right) <= 1, "{left} blank cells on the left, {right} on the right");

    // still whole in a 60 cells window; cut in a narrower one: plain text, no link
    let buf = render_buffer(&mut app, 60, 50);
    assert!(buf.content.iter().any(|cell| cell.symbol() == star));
    assert!(buf.content.iter().any(|cell| cell.symbol() == coffee));
    let buf = render_buffer(&mut app, 40, 50);
    assert!(screen_text(&buf).contains("Like macmon"));
    assert!(!buf.content.iter().any(|cell| cell.symbol().contains("\x1b]8")));
  }

  #[test]
  fn m_shows_the_mac_in_place_of_the_metrics_and_the_list() {
    let file = TempConfig::new("m_shows_the_mac_in_place_of_the_metrics_and_the_list");
    let mut app = with_procs(saving_app(&file), varied_procs());
    app.soc.mac_name = "MacBook Air (13-inch, M5)".into();
    app.soc.mac_model = "Mac17,3".into();
    app.os = "27.2.1 (26B131)".into();
    app.update_metrics(Metrics {
      uptime: Some(3 * 86400 + 4 * 3600 + 12 * 60),
      disk_free: Some(126 << 30),
      disk_total: Some(926 << 30),
      battery_percent: Some(87),
      battery_charging: Some(true),
      battery_cycles: Some(142),
      battery_design_cycles: Some(1000),
      battery_capacity_mah: Some(4310),
      battery_design_capacity_mah: Some(4629),
      dc_in_power: Some(34.6),
      adapter_watts: Some(58),
      ..test_metrics()
    });

    assert!(app.handle_key(key('m')).is_continue());
    let buf = render_buffer(&mut app, 120, 40);
    let text = screen_text(&buf);
    assert!(row(&buf, 0).starts_with("╭─ Apple M3 Pro (6E+6P+18GPU 36GB) ─"), "{}", row(&buf, 0));
    assert!(row(&buf, 39).ends_with("─── m back | ? ─╯"), "{}", row(&buf, 39));

    // the numbers right-aligned in each block, the units after them
    for fact in [
      "─┤  M3 Pro  ├─",
      "MacBook Air (13-inch, M5) ",
      "Model                           Mac17,3",
      "macOS                   27.2.1 (26B131)",
      "Disk       ■■■■■■ 135 GB free of 994 GB",
      "Uptime                       3d 04h 12m",
      "GPU cores  18   ",
      "Memory     36 GB",
      "Health      ■■■■■■  93%",
      "Capacity   4310 of 4629 mAh",
      "Cycles      142 of 1000",
      "Power charging",
      "Charge      ■■■■■■  87%",
      "Adapter    34.6W of 58W",
    ] {
      assert!(text.contains(fact), "{fact}");
    }

    // the rating alone where the Mac doesn't report the power coming in
    app.latest.dc_in_power = None;
    let screen = render_to_string(&mut app, 120, 40);
    assert!(screen.contains("Adapter            58W") && !screen.contains("of 58W"));

    // no list, no box of a metric, no reading without a source
    assert!(!app.procs_visible() && !text.contains("WindowServer") && !text.contains("E-CPU"));
    assert!(!text.contains("Wired") && !text.contains("Compressed"));

    // the settings of the metrics do nothing; the help is the one of every screen
    for c in ['v', 'r', '+', '-'] {
      assert!(app.handle_key(key(c)).is_continue());
    }

    assert!(!file.path().exists(), "nothing saved");
    assert!(app.handle_key(key('?')).is_continue());
    assert!(render_to_string(&mut app, 120, 40).contains("╭─ help ─"));

    // `q` closes the help, then goes back, as Esc, `m` and Tab do
    assert!(app.handle_key(key('q')).is_continue() && app.handle_key(key('q')).is_continue());
    assert!(render_to_string(&mut app, 120, 40).contains("E-CPU") && app.procs_visible());
    for code in [KeyCode::Esc, KeyCode::Char('m'), KeyCode::Tab] {
      assert!(app.handle_key(key('m')).is_continue() && app.system);
      assert!(press(&mut app, code).is_continue() && !app.system, "{code:?}");
    }
  }

  #[test]
  fn the_mac_draws_in_any_window() {
    let mut app = test_app_with(|m| (m.uptime, m.battery_percent) = (Some(60), Some(50)));
    assert!(app.handle_key(key('m')).is_continue());
    for (width, height) in (0..90).step_by(7).flat_map(|w| (0..30).map(move |h| (w, h))) {
      render_buffer(&mut app, width, height); // must not panic
    }

    // side by side, or one under the other when they don't fit
    let mut at = |width| {
      let buf = render_buffer(&mut app, width, 30);
      let rows: Vec<String> = (0..30).map(|y| row(&buf, y)).collect();
      let find = |text| rows.iter().position(|row| row.contains(text)).unwrap();
      (find("Chip"), find("Power"))
    };
    let (chip, battery) = at(80);
    assert_eq!(chip, battery);
    let (chip, battery) = at(30);
    assert!(chip < battery);
  }

  #[test]
  fn the_metrics_box_shows_the_disk_and_network_rates_on_its_bottom_border() {
    let mut app = test_app_with(|m| {
      (m.disk_read, m.disk_write) = (Some(6 << 20), Some(1 << 20));
      (m.net_in, m.net_out) = (Some(825 << 10), Some(10 << 10));
    });
    // disk and net centered together, 8 border cells apart
    let border = |app: &mut App, width, height| {
      let buf = render_buffer(app, width, height);
      let y = (0..height).find(|&y| row(&buf, y).starts_with('╰')).unwrap();
      row(&buf, y)
    };
    let (disk, net) = (" disk ↓  6M/s ↑  1M/s ", " net ↓825K/s ↑ 10K/s ");
    let dashes = |n| "─".repeat(n);
    let line = |left, right| format!("╰{}{disk}{}{net}{}╯", dashes(left), dashes(8), dashes(right));
    assert_eq!(border(&mut app, 80, 24), line(13, 14));
    assert_eq!(border(&mut app, 66, 20), line(6, 7));

    // without the list the key hints come here, right of the rates, 2 cells or more between them;
    // those before the interval drop first
    assert!(app.handle_key(key('p')).is_continue());
    let hints = |n: [usize; 3], hints| {
      format!("╰{}{disk}{}{net}{}{hints} ─╯", dashes(n[0]), dashes(n[1]), dashes(n[2]))
    };
    assert_eq!(border(&mut app, 80, 24), hints([4, 6, 4], " procs | -/+ 1s | ?"));
    assert_eq!(border(&mut app, 66, 20), hints([2, 3, 3], " -/+ 1s | ?"));
    assert!(app.handle_key(key('p')).is_continue());

    // a window too low for the list: no `procs`, as `p` can't show it
    assert!(border(&mut app, 80, 13).ends_with("─ options | mac | -/+ 1s | ? ─╯"));

    // 1000–1023 K is 1.0M, 1000–1023 M is 1.0G and 13.5G is 14G, so a rate stays in 4 cells
    let text = |app: &App| {
      app.io_parts()[0].iter().flatten().map(|x| x.content.to_string()).collect::<String>()
    };
    for (bytes, rate) in [(1010 << 10, "1.0M"), (1010 << 20, "1.0G"), (27 << 29, " 14G")] {
      app.latest.disk_read = Some(bytes);
      assert_eq!(text(&app), format!("disk ↓{rate}/s ↑  1M/s"));
    }

    // by how busy: dim at rest, the text color, yellow, red; net from rates 10 times lower
    let colors = [theme::DIM, theme::TEXT, Color::Yellow, Color::Red];
    for (i, bytes) in [5u64 << 20, 50 << 20, 500 << 20, 2 << 30].into_iter().enumerate() {
      (app.latest.disk_read, app.latest.net_in) = (Some(bytes), Some(bytes / 10));
      let [disk, net] = app.io_parts().map(|x| x.unwrap()[2].style.fg);
      assert_eq!((disk, net), (Some(colors[i]), Some(colors[i])), "{bytes}");
    }

    // a part without its readings is left out
    let mut app = test_app_with(|m| m.net_in = Some(1));
    assert!(row(&render_buffer(&mut app, 200, 50), PROC_Y - 1).starts_with("╰────"));
  }

  #[test]
  fn help_releases_the_mouse_for_its_link() {
    let mut app = with_procs(test_app(), varied_procs());
    assert!(app.wants_mouse());
    assert!(app.handle_key(key('?')).is_continue());
    assert!(!app.wants_mouse());

    // a click on the way when capture turned off doesn't reach the list under the help
    click(&mut app, 10, PROC_Y + 3);
    assert!(press(&mut app, KeyCode::Esc).is_continue());
    assert_eq!(app.proc_view.selected_pid(), None);
    assert!(app.wants_mouse());
  }

  #[test]
  fn disabling_a_saved_filter_does_not_report_no_match_for_an_empty_sample() {
    let mut app = app_with_procs(varied_procs());
    for c in "/nothing-matches".chars() {
      assert!(app.handle_key(key(c)).is_continue());
    }

    assert!(press(&mut app, KeyCode::Enter).is_continue());
    assert!(screen_text(&render_buffer(&mut app, 200, 50)).contains("no process matches"));
    assert!(app.handle_key(key('f')).is_continue());
    app.proc_view.set_procs(vec![]);
    let screen = screen_text(&render_buffer(&mut app, 200, 50));
    assert!(!screen.contains("no process matches"));
    assert!(screen.contains("proc 0 ─ / nothing-matches"));
    assert!(app.handle_key(key('f')).is_continue());
    assert!(screen_text(&render_buffer(&mut app, 200, 50)).contains("no process matches"));
  }

  #[test]
  fn typing_filter_ignores_global_keys() {
    let mut app = app_with_procs(varied_procs());
    assert!(app.handle_key(key('/')).is_continue());

    // only the filter keys on the bottom border: the arrows end the input as Enter does
    let footer = row(&render_buffer(&mut app, 200, 50), 49);
    assert!(footer.ends_with("─ enter keep | esc cancel ─╯"), "{footer}");

    for c in ['q', 'v', 'r', 'p', '+', '-', 's', '?', 'c'] {
      assert_eq!(app.handle_key(key(c)), ControlFlow::Continue(()), "{c:?} while typing");
    }
    assert_eq!(app.proc_view.filter(), "qvrp+-s?c");
    assert_eq!((app.cfg.view_type, app.cfg.ratio_mode), (ViewType::Graph, RatioMode::Scaled));
    assert_eq!((app.cfg.interval(), app.cfg.show_procs), (1000, true));
    assert_eq!((app.cfg.proc_sort, app.help), (ProcSort::Cpu, false));

    // ctrl-c still quits; after Esc `q` quits again
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(app.handle_key(ctrl_c), ControlFlow::Break(()));
    assert!(press(&mut app, KeyCode::Esc).is_continue());
    assert!(!app.proc_view.typing());
    assert_eq!(app.handle_key(key('q')), ControlFlow::Break(()));
  }

  #[test]
  fn focus_loss_and_clicks_end_typing_and_keep_the_filter() {
    let msec = RwLock::new(TUI_MIN_MS);
    let typing = |app: &mut App| {
      for c in "/saf".chars() {
        assert!(app.handle_key(key(c)).is_continue());
      }
      assert!(app.proc_view.typing());
    };

    // switching to another window
    let mut app = app_with_procs(varied_procs());
    typing(&mut app);
    assert!(app.handle_event(super::Event::FocusLost, &msec).is_continue());
    assert_eq!((app.proc_view.typing(), app.proc_view.filter()), (false, "saf"));
    // `q` clears the filter as Esc does, then quits
    assert!(app.handle_key(key('q')).is_continue());
    assert_eq!(app.proc_view.filter(), "");
    assert_eq!(app.handle_key(key('q')), ControlFlow::Break(()));

    // a click, which also selects the row under it: Safari below the `saf` total and its line
    let mut app = app_with_procs(varied_procs());
    typing(&mut app);
    render_buffer(&mut app, 200, 50);
    click(&mut app, 10, PROC_Y + 4);
    assert_eq!((app.proc_view.typing(), app.proc_view.filter()), (false, "saf"));
    assert_eq!(app.proc_view.selected().map(|p| p.pid), Some(2301));
  }

  #[test]
  fn click_on_header_sorts_and_again_reverses() {
    use ProcSort::{Mem, Pid, Time};
    let file = TempConfig::new("click_on_header_sorts_and_again_reverses");
    let mut app = with_procs(saving_app(&file), varied_procs());
    let header = |app: &mut App| proc_row(&render_buffer(app, 200, 50), 1);

    // (header, sort key, its first direction, pids then, pids reversed): numbers sort largest
    // first, PIDs and text from the start
    let cases = [
      ("MEM", Mem, true, [2301, 631, 1], [1, 631, 2301]),
      ("TIME", Time, true, [631, 1, 2301], [2301, 1, 631]),
      ("PID", Pid, false, [1, 631, 2301], [2301, 631, 1]),
    ];
    for (column, sort, desc, first, reversed) in cases {
      let line = header(&mut app);
      click(&mut app, x_of(&line, column), PROC_Y + 1);
      assert_eq!((app.cfg.proc_sort, app.cfg.proc_sort_desc), (sort, desc), "{column}");
      assert_eq!(shown_pids(&app), first, "{column}");

      // again, on the arrow this time: the whole header cell counts
      let line = header(&mut app);
      click(&mut app, x_of(&line, column) + column.len() as u16 + 1, PROC_Y + 1);
      assert_eq!((app.cfg.proc_sort, app.cfg.proc_sort_desc), (sort, !desc), "{column}");
      assert_eq!(shown_pids(&app), reversed, "{column}");
      // saved like `s` / `S`
      assert_eq!(file.saved()["proc_sort"], format!("{sort:?}"), "{column}");
      assert_eq!(file.saved()["proc_sort_desc"], !desc, "{column}");
    }
  }

  #[test]
  fn click_on_row_selects_and_again_opens_its_files() {
    let mut app = app_with_procs(varied_procs()); // [631, 2301, 1]
    render_buffer(&mut app, 200, 50);

    // anywhere across the row, the blank cells at the borders too
    for (x, row, pid) in [(100, 1, 2301), (1, 2, 1), (198, 0, 631)] {
      click(&mut app, x, PROC_Y + 2 + row);
      assert_eq!(app.proc_view.selected_pid(), Some(pid), "x {x}, row {row}");
    }

    // blank rows below the last process keep the selection, the selected row opens its files
    click(&mut app, 100, PROC_Y + 10);
    assert_eq!((app.proc_view.selected_pid(), app.info.is_some()), (Some(631), false));
    click(&mut app, 30, PROC_Y + 2);
    assert_eq!((app.proc_view.selected_pid(), app.info.is_some()), (Some(631), true));
  }

  #[test]
  fn wheel_scrolls_and_moves_the_selection() {
    use MouseEventKind::{ScrollDown, ScrollUp};
    let mut app = hundred_procs_app();
    let wheel = |app: &mut App, kind| app.handle_mouse(mouse(kind, 100, PROC_Y + 10));
    let top = |app: &mut App| proc_row(&render_buffer(app, 200, 50), 2);

    // without a selection it only scrolls; a click selects the row on screen
    wheel(&mut app, ScrollDown);
    wheel(&mut app, ScrollDown);
    assert!(top(&mut app).contains(" proc6 "), "{}", top(&mut app));
    click(&mut app, 50, PROC_Y + 2);
    assert_eq!(app.proc_view.selected_pid(), Some(1006));

    // with one, the selection moves along and keeps its place on screen
    wheel(&mut app, ScrollDown);
    assert_eq!(app.proc_view.selected_pid(), Some(1009));
    assert!(top(&mut app).contains(" proc9 "), "{}", top(&mut app));
    wheel(&mut app, ScrollUp);
    assert_eq!(app.proc_view.selected_pid(), Some(1006));

    // the wheel over the metrics box doesn't move the list
    app.handle_mouse(mouse(ScrollUp, 100, 3));
    assert_eq!(app.proc_view.selected_pid(), Some(1006));
  }

  #[test]
  fn a_scrollbar_on_the_right_border_shows_where_the_rows_on_screen_are() {
    // the right border from the header to the corner: beside the 27 rows of 100 processes `↑`, a
    // track of 25 cells with a thumb of 7 (27 / 100 of it), `↓`
    let mut app = hundred_procs_app();
    let border = |app: &mut App| {
      let buf = render_buffer(app, 200, 50);
      (PROC_Y + 1..50).map(|y| buf[(199, y)].symbol().to_string()).collect::<String>()
    };
    let bar = |above: usize, below: usize| {
      format!("│↑{}{}{}↓╯", "│".repeat(above), "┃".repeat(7), "│".repeat(below))
    };
    assert_eq!(border(&mut app), bar(0, 18));
    // scrolled to row 36 of the 73 it can start at, then to the end
    for _ in 0..12 {
      app.handle_mouse(mouse(MouseEventKind::ScrollDown, 100, PROC_Y + 10));
    }
    assert_eq!(border(&mut app), bar(9, 9));
    assert!(press(&mut app, KeyCode::End).is_continue());
    assert_eq!(border(&mut app), bar(18, 0));
    // the arrows in the border color, the thumb in the text color
    let buf = render_buffer(&mut app, 200, 50);
    let fg = |y: u16| buf[(199, PROC_Y + y)].fg;
    assert_eq!([fg(2), fg(27), fg(28)], [theme::BORDER, theme::TEXT, theme::BORDER]);

    // the 11 rows of `proc9` fit: the plain border
    for c in "/proc9".chars() {
      assert!(app.handle_key(key(c)).is_continue());
    }
    assert_eq!(border(&mut app), format!("{}╯", "│".repeat(28)));

    // in any window the box keeps its corners
    let widths = [1, 2, 3, 5, 10, 20, 40, 60, 80, 100, 119];
    for (width, height) in widths.into_iter().flat_map(|w| (1..40).map(move |h| (w, h))) {
      let mut app = hundred_procs_app();
      let buf = render_buffer(&mut app, width, height);
      let Some(r) = app.layout(buf.area).proc.filter(|r| r.width >= 2 && r.height >= 2) else {
        continue;
      };
      let (right, bottom) = (r.right() - 1, r.bottom() - 1);
      let corners = [(right, r.y, "╮"), (right, bottom, "╯")];
      for (x, y, corner) in corners {
        assert_eq!(buf[(x, y)].symbol(), corner, "{width}x{height}");
      }
    }
  }

  #[test]
  fn mouse_does_nothing_while_process_list_hidden() {
    let mut app = app_with_procs(varied_procs());
    let mem = (x_of(&proc_row(&render_buffer(&mut app, 200, 50), 1), "MEM"), PROC_Y + 1);
    let try_all = |app: &mut App| {
      for (x, y) in [mem, (100, PROC_Y + 2)] {
        click(app, x, y);
        app.handle_mouse(mouse(MouseEventKind::ScrollDown, x, y));
      }
      assert_eq!((app.cfg.proc_sort, app.proc_view.selected_pid()), (ProcSort::Cpu, None));
    };

    // hidden with `p`, then auto-hidden in a small window
    assert!(app.handle_key(key('p')).is_continue());
    render_buffer(&mut app, 200, 50);
    try_all(&mut app);
    assert!(app.handle_key(key('p')).is_continue());
    let mut app = with_procs(app, varied_procs());
    render_buffer(&mut app, 200, 50);
    render_buffer(&mut app, 60, 12);
    try_all(&mut app);

    // back on screen, the same click sorts again
    let mut app = with_procs(app, varied_procs());
    render_buffer(&mut app, 200, 50);
    click(&mut app, mem.0, mem.1);
    assert_eq!(app.cfg.proc_sort, ProcSort::Mem);
  }

  #[test]
  fn renders_every_box_at_any_size() {
    use Metric::*;
    let every_box = [Cluster(0), Cluster(1), Gpu, Ram, CpuPower, GpuPower, AnePower, TotalPower];
    let sizes = [
      (400, 120),
      (200, 50),
      (80, 24),
      (60, 15),
      (60, 12),
      (30, 8),
      (5, 3),
      (1, 1),
      (5, 0),
      (0, 5),
    ];
    for (width, height) in sizes {
      let bare = test_app_with(|m| {
        m.memory.swap_total = 0;
        m.fans.clear();
        m.sys_power = 0.0;
      });
      // with every sensor, without swap, fans and system power, and before the first sample
      for (i, mut app) in [test_app(), bare, App::default()].into_iter().enumerate() {
        app.proc_view.set_procs(varied_procs());
        let buf = render_buffer(&mut app, width, height);
        let plan = app.layout(buf.area);
        let ctx = format!("app {i} at {width}x{height}");
        if i < 2 && height >= 8 {
          let boxes: Vec<Metric> = plan.boxes.iter().map(|(metric, _)| *metric).collect();
          assert_eq!(boxes, every_box, "{ctx}");
        }

        // every box drawn where the layout puts it: no title, summary, hint, graph or table cell
        // lands on a corner
        let boxes = plan.top.into_iter().chain(plan.proc).chain(plan.boxes.iter().map(|b| b.1));
        for r in boxes.filter(|r| r.width >= 2 && r.height >= 2) {
          let (right, bottom) = (r.right() - 1, r.bottom() - 1);
          let corners =
            [(r.x, r.y, "╭"), (right, r.y, "╮"), (r.x, bottom, "╰"), (right, bottom, "╯")];
          for (x, y, corner) in corners {
            assert_eq!(buf[(x, y)].symbol(), corner, "{ctx}: {r:?}");
          }
        }
      }
    }
  }

  /// Full box titles of `test_metrics`: the original format without the RAM total and without
  /// alignment padding.
  const TITLES: [&str; 8] = [
    "E-CPU 42% @ 1800 MHz",
    "P-CPU 77% @ 3200 MHz",
    "GPU 23% @ 1400 MHz",
    "RAM 20.00 GB (55.6%) · SWAP 1.00 / 2.0 GB",
    "CPU 4.50W (4.50, 4.50)",
    "GPU 2.00W (2.00, 2.00)",
    "ANE 0.10W (0.10, 0.10)",
    "Total 12.00W (12.00, 12.00)",
  ];

  /// Top border of the metric box `metric` in a rendered frame.
  fn box_top(app: &App, buf: &Buffer, metric: Metric) -> String {
    box_row(app, buf, metric, false)
  }

  /// Top or bottom border of the metric box `metric` in a rendered frame.
  fn box_row(app: &App, buf: &Buffer, metric: Metric, bottom: bool) -> String {
    let boxes = app.layout(buf.area).boxes;
    let (_, area) = boxes.into_iter().find(|(m, _)| *m == metric).expect("metric box");
    let y = if bottom { area.bottom() - 1 } else { area.y };
    (area.left()..area.right()).map(|x| buf[(x, y)].symbol()).collect()
  }

  #[test]
  fn renders_three_cpu_tiers() {
    // M6 of issue #80: 6E + 4P + 2S
    let tier = |label: &str, cores| CpuTierInfo { label: label.into(), cores, freqs: vec![] };
    let soc = SocInfo {
      chip_name: "Apple M6".to_string(),
      memory_gb: 32,
      cpu_tiers: vec![tier("E", 6), tier("P", 4), tier("S", 2)],
      gpu_cores: 12,
      ..Default::default()
    };
    let mut app = App::from_parts(soc, Config::default());
    let cpu_tiers = vec![
      cpu_tier("E", 2940, 0.71, 0.71),
      cpu_tier("P", 2394, 0.25, 0.25),
      cpu_tier("S", 4776, 0.5, 0.5),
    ];
    app.update_metrics(Metrics { cpu_tiers, ..test_metrics() });

    let buf = render_buffer(&mut app, 200, 50);
    assert!(row(&buf, 0).starts_with("╭─ Apple M6 (6E+4P+2S+12GPU 32GB) ─"), "{}", row(&buf, 0));
    let screen = screen_text(&buf);
    for title in ["E-CPU 71% @ 2940 MHz", "P-CPU 25% @ 2394 MHz", "S-CPU 50% @ 4776 MHz"] {
      assert!(screen.contains(&format!("╭─ {title} ─")), "missing {title}");
    }
  }

  #[test]
  fn renders_a_single_cpu_tier_without_frequencies() {
    // a macOS VM: one perflevel, no frequency tables, no GPU cores
    let tier = CpuTierInfo { label: "_".into(), cores: 4, freqs: vec![] };
    let soc = SocInfo {
      chip_name: "Apple M2 (Virtual)".to_string(),
      memory_gb: 8,
      cpu_tiers: vec![tier],
      vm: true,
      ..Default::default()
    };
    let mut app = App::from_parts(soc, Config::default());
    let metrics = Metrics { cpu_tiers: vec![cpu_tier("_", 0, 0.63, 0.63)], ..Default::default() };
    app.update_metrics(Metrics { memory: test_metrics().memory, ..metrics });
    // own processes have an energy counter, but it does not move in a VM; launchd has none
    let app = &mut with_procs(app, varied_procs());

    let buf = render_buffer(app, 200, 50);
    assert!(row(&buf, 0).starts_with("╭─ Apple M2 (Virtual) (4CPU 8GB) ─"), "{}", row(&buf, 0));
    let screen = screen_text(&buf);
    for title in ["CPU 63% ─", "GPU 0% ─"] {
      assert!(screen.contains(&format!("╭─ {title}")), "missing {title}");
    }
    assert!(!screen.contains("MHz") && !screen.contains("_-CPU"));

    // no power row: CPU, GPU and RAM take the whole metrics box, the process box stays
    let boxes = app.layout(buf.area).boxes;
    let rows = boxes.iter().map(|(m, r)| (*m, r.y, r.height)).collect::<Vec<_>>();
    assert_eq!(rows, [(Metric::Cluster(0), 1, 18), (Metric::Gpu, 1, 18), (Metric::Ram, 1, 18)]);
    assert!(!screen.contains("0.00W") && !screen.contains("ANE"), "{screen}");
    assert!(proc_row(&buf, 0).starts_with("╭─ proc 3 "), "{}", proc_row(&buf, 0));
    // POWER reads `-` for every process, without the note on own processes
    for y in [2, 3, 4] {
      let words = proc_row(&buf, y).split_whitespace().map(str::to_string).collect::<Vec<_>>();
      assert_eq!(words[words.len() - 4], "-", "{words:?}");
    }
    assert!(!row(&buf, 49).contains("POWER"), "{}", row(&buf, 49));
  }

  #[test]
  fn only_a_vm_drops_the_power_row_and_process_power() {
    // processes sampled before the first metrics sample: the chip already tells a VM
    for (vm, boxes, power) in [(false, 8, "1.50W"), (true, 4, "-")] {
      let soc = SocInfo { vm, ..test_soc() };
      let app = &mut with_procs(App::from_parts(soc, Config::default()), varied_procs());
      let buf = render_buffer(app, 200, 50);
      assert_eq!(app.layout(buf.area).boxes.len(), boxes, "vm {vm}");
      let words = proc_row(&buf, 2).split_whitespace().map(str::to_string).collect::<Vec<_>>();
      assert_eq!((words[2].as_str(), words[8].as_str()), ("WindowServer", power));
    }
  }

  #[test]
  fn renders_original_titles() {
    let mut app = test_app();
    let buf = render_buffer(&mut app, 200, 50);
    let screen = screen_text(&buf);
    for title in TITLES {
      assert!(screen.contains(&format!("╭─ {title} ─")), "missing {title}");
    }

    // the chip with its core counts left on the metrics box, the version right
    let version = format!("─ macmon v{} ─╮", env!("CARGO_PKG_VERSION"));
    let top = row(&buf, 0);
    assert!(top.starts_with("╭─ Apple M3 Pro (6E+6P+18GPU 36GB) ─") && top.ends_with(&version));

    // whole-degree temperatures right on the CPU / GPU power boxes, none for ANE
    assert!(box_top(&app, &buf, Metric::CpuPower).ends_with("─ 45°C ─╮"));
    assert!(box_top(&app, &buf, Metric::GpuPower).ends_with("─ 40°C ─╮"));
    assert!(box_top(&app, &buf, Metric::AnePower).ends_with("───╮"));
    // nothing right on the total power box; no summary on the bottom border of the metrics box
    assert!(box_top(&app, &buf, Metric::TotalPower).ends_with("───╮"));
    assert_eq!(row(&buf, PROC_Y - 1), format!("╰{}╯", "─".repeat(198)));
  }

  #[test]
  fn fans_on_the_bottom_border_of_the_total_power_box() {
    let cases: [(&[u32], &str); 5] = [
      (&[1200], "─ 1200 rpm ─╯"),
      (&[1200, 1300], "─ 1200/1300 rpm ─╯"),
      (&[0, 1300], "─ 0/1300 rpm ─╯"),
      (&[0, 0], "─ fans off ─╯"),
      (&[], "─────────────────────────╯"),
    ];
    for (rpms, end) in cases {
      let fan = |&rpm: &u32| FanMetric { name: "fan".to_string(), rpm, max_rpm: None };
      let mut app = test_app_with(|m| m.fans = rpms.iter().map(fan).collect());
      let buf = render_buffer(&mut app, 200, 50);
      let bottom = box_row(&app, &buf, Metric::TotalPower, true);
      assert!(bottom.starts_with("╰───") && bottom.ends_with(end), "{bottom}");
    }
  }

  #[test]
  fn total_power_falls_back_to_the_soc_sum_without_the_system_sensor() {
    // without the system power sensor and fans: CPU + GPU + ANE, nothing on the right
    let mut app = test_app_with(|m| {
      m.sys_power = 0.0;
      m.fans.clear();
    });
    let buf = render_buffer(&mut app, 200, 50);
    let top = box_top(&app, &buf, Metric::TotalPower);
    assert!(top.starts_with("╭─ Power 6.60W (6.60, 6.60) ───") && top.ends_with("───╮"), "{top}");

    // a sensor that stops reading falls back with its first zero sample
    let mut app = test_app();
    app.update_metrics(Metrics { sys_power: 0.0, ..test_metrics() });
    let buf = render_buffer(&mut app, 200, 50);
    let top = box_top(&app, &buf, Metric::TotalPower);
    assert!(top.starts_with("╭─ Power 6.60W (6.60, 6.60) ───"), "{top}");
  }

  #[test]
  fn ram_title_keeps_swap_as_long_as_it_fits_and_never_cuts_a_number() {
    const GIB: f64 = (1u64 << 30) as f64;
    // 16.81 of 24 GB RAM in use (70.0 %) and 2.37 of 3 GB swap (79.0 %), or no swap
    let ram_app = |swap: bool| {
      test_app_with(|m| {
        m.memory = MemMetrics {
          ram_total: 24 << 30,
          ram_usage: (16.81 * GIB) as u64,
          swap_total: if swap { 3 << 30 } else { 0 },
          swap_usage: if swap { (2.37 * GIB) as u64 } else { 0 },
          ..Default::default()
        }
      })
    };
    // (box width, title): each from the width where it fits whole (its text + 6 cells); the swap
    // part drops whole, then the title
    let swap = [
      (47, "RAM 16.81 GB (70.0%) · SWAP 2.37 / 3.0 GB"),
      (46, "RAM 70% · SWAP 79%"),
      (24, "RAM 70% · SWAP 79%"),
      (23, "RAM 70% SW 79%"),
      (20, "RAM 70% SW 79%"),
      (19, "RAM 70%"),
      (13, "RAM 70%"),
      (12, ""),
    ];
    let no_swap = [(26, "RAM 16.81 GB (70.0%)"), (25, "RAM 70%"), (13, "RAM 70%"), (12, "")];

    for (has_swap, cases) in [(true, &swap[..]), (false, &no_swap[..])] {
      let mut app = ram_app(has_swap);
      for &(width, title) in cases {
        // the clusters, GPU and RAM boxes `width` cells each, side by side
        let buf = render_buffer(&mut app, width * 4 + 2, 50);
        let title = if title.is_empty() { String::new() } else { format!("─ {title} ") };
        let dashes = "─".repeat(usize::from(width) - 2 - title.chars().count());
        let top = box_top(&app, &buf, Metric::Ram);
        assert_eq!(top, format!("╭{title}{dashes}╮"), "swap {has_swap} at {width}");
      }
    }
  }

  #[test]
  fn ram_box_plots_the_pressure_in_the_color_of_its_level() {
    use ratatui::style::Color::{Green, Red, Yellow};

    // (RAM %, level, pressure %, color of the newest bar, whether it reaches the top); the last
    // two rows have no reading, so the RAM in its load colors
    let cases = [
      (20, Some(0), Some(100), Green, true),
      (20, None, Some(100), Green, true),
      (20, Some(1), Some(100), Yellow, true),
      (20, Some(2), Some(100), Red, true),
      (100, Some(0), Some(1), Green, false),
      (100, None, None, Red, true),
      (20, Some(2), None, Green, false),
    ];
    for (ram, level, percent, color, top) in cases {
      let mut app = test_app_with(|m| {
        m.memory.ram_usage = m.memory.ram_total / 100 * ram;
        m.memory.pressure_level = level;
        m.memory.pressure_percent = percent;
      });
      let buf = render_buffer(&mut app, 330, 50);
      let (_, r) = app.layout(buf.area).boxes.into_iter().find(|x| x.0 == Metric::Ram).unwrap();
      assert_eq!(buf[(r.right() - 2, r.bottom() - 2)].fg, color);
      assert_eq!(buf[(r.right() - 2, r.y + 1)].symbol() != " ", top);

      // the gauge: as many of the 80 cells as the pressure or the RAM take, in the same color
      app.cfg.view_type = ViewType::Gauge;
      let buf = render_buffer(&mut app, 330, 50);
      let cells = (r.x + 1..r.right() - 1).filter(|&x| buf[(x, r.y + 1)].symbol() != " ");
      let share = percent.map_or(ram, u64::from);
      assert_eq!(cells.count() as u64, (share * 80 + 50) / 100);
      assert_eq!(buf[(r.x + 1, r.y + 1)].fg, color);
    }
  }

  #[test]
  fn disk_and_net_show_at_120_columns_and_at_80_only_sorted() {
    // the header and the rows of the process table in a `width` x `height` window
    let table = |sort, width, height| {
      let mut cfg = Config::default();
      cfg.proc_sort = sort;
      let mut app = with_procs(App::from_parts(test_soc(), cfg), varied_procs());
      let buf = render_buffer(&mut app, width, height);
      let rows: Vec<String> = (0..height).map(|y| row(&buf, y)).collect();
      let header = rows.iter().position(|row| row.contains(" PID NAME ")).unwrap();
      rows[header..header + 4].to_vec()
    };

    let wide = table(ProcSort::Cpu, 120, 30);
    assert!(wide[0].ends_with(" POWER   DISK    NET │"), "{}", wide[0]);
    assert!(wide[2].ends_with(" 0.80W 150M/s   3M/s │"), "{}", wide[2]);
    let launchd = &wide[3];
    assert!(launchd.contains(" launchd ") && launchd.ends_with("-      -  12K/s │"), "{launchd}");

    // too narrow for both: NAME keeps 16 cells, unless the table is sorted by one of them
    let narrow = table(ProcSort::Cpu, 80, 24);
    assert!(
      narrow[0].ends_with(" GPU%   POWER │") && narrow[0].contains(" TIME "),
      "{}",
      narrow[0]
    );
    let by_net = table(ProcSort::Net, 80, 24);
    assert!(by_net[0].ends_with(" POWER  NET ↓ │") && !by_net[0].contains("DISK"), "{}", by_net[0]);
    let pids: Vec<_> =
      by_net[1..].iter().map(|row| row.split_whitespace().nth(1).unwrap()).collect();
    assert_eq!(pids, ["2301", "1", "631"]);
    let by_disk = table(ProcSort::Disk, 80, 24);
    assert!(by_disk[0].ends_with(" POWER DISK ↓ │"), "{}", by_disk[0]);
    // launchd, without a reading, last
    assert!(by_disk[3].contains(" launchd "), "{}", by_disk[3]);
  }

  #[test]
  fn proc_table_renders_rows() {
    let mut app = app_with_procs(varied_procs());
    let buf = render_buffer(&mut app, 200, 50);

    // the count and the filter hint on the title (no `kill` without a selection), the sort arrow
    // by the sorted column
    let title = proc_row(&buf, 0);
    assert!(title.starts_with("╭─ proc 3 ─ / filter ───"), "{title}");
    let header = proc_row(&buf, 1);
    assert!(header.starts_with("│   PID NAME "), "{header}");
    assert!(header.ends_with(" TIME CPU% ↓    MEM   GPU%   POWER   DISK    NET │"), "{header}");

    // sorted by CPU, descending; numbers right-aligned, a dash for a missing reading
    let words = |y| proc_row(&buf, y).split_whitespace().map(str::to_string).collect::<Vec<_>>();
    let window_server = ["631", "WindowServer", "vlad", "2d05h", "25.0", "300M", "40.0", "1.50W"];
    assert_eq!(words(2)[1..9], window_server);
    let safari = ["2301", "Safari", "vlad", "12:34.00", "12.0", "1.5G", "5.0", "0.80W", "150M/s"];
    assert_eq!(words(3)[1..11], [&safari[..], &["3M/s"]].concat());
    let launchd = ["│", "1", "launchd", "root", "3:25:07", "0.0", "20M", "0.0", "-", "-", "12K/s"];
    assert_eq!(words(4), [&launchd[..], &["│"]].concat());
    let window_server = proc_row(&buf, 2);
    let end = "   2d05h   25.0   300M   40.0   1.50W   0K/s   0K/s │";
    assert!(window_server.ends_with(end), "{window_server}");

    // load values on the gradient, rates by how busy they are
    let cpu = x_of(&proc_row(&buf, 2), "25.0");
    assert_eq!(buf[(cpu, PROC_Y + 2)].fg, gradient(0.25));
    let rate = |y, text| buf[(x_of(&proc_row(&buf, y), text), PROC_Y + y)].fg;
    let colors = [rate(3, "150M/s"), rate(3, "3M/s"), rate(2, "0K/s"), rate(4, "12K/s")];
    assert_eq!(colors, [Color::Yellow, theme::TEXT, theme::DIM, theme::DIM]);
  }

  #[test]
  fn webkit_rows_show_and_sort_by_the_responsible_app() {
    let template = test_procs()[0].clone();
    let webkit = |pid, app: &str, cpu_pct| ProcInfo {
      pid,
      name: "com.apple.WebKit.WebContent".into(),
      path: "/System/Library/Frameworks/WebKit.framework/WebContent".into(),
      app: Some(app.into()),
      cpu_pct,
      ..template.clone()
    };
    let mut app =
      app_with_procs(vec![webkit(19728, "Readwise Reader", 80.0), webkit(2793, "Muse", 10.0)]);
    // APP is off until it is shown
    app.proc_view.toggle_column(ProcSort::App);
    let before = render_buffer(&mut app, 200, 50);
    assert!(proc_row(&before, 1).contains("APP"));
    assert!(proc_row(&before, 2).contains("Readwise Reader"));
    assert!(proc_row(&before, 2).contains("com.apple.WebKit.WebContent"));

    // From CPU, nine `s` presses reach APP. Its default order is ascending by app name.
    for _ in 0..9 {
      assert!(app.handle_key(key('s')).is_continue());
    }
    let after = render_buffer(&mut app, 200, 50);
    assert!(proc_row(&after, 1).contains("APP ↑"));
    assert!(proc_row(&after, 2).contains("Muse"));
    assert!(proc_row(&after, 2).contains("com.apple.WebKit.WebContent"));
    assert!(proc_row(&after, 3).contains("Readwise Reader"));
  }

  #[test]
  fn info_finder_kill_are_on_the_process_title_with_a_selection_while_not_typing() {
    let title = |app: &mut App, width| proc_row(&render_buffer(app, width, 50), 0);
    let mut app = app_with_procs(varied_procs()); // [631, 2301, 1]
    assert!(!title(&mut app, 200).contains("kill"), "no selection");
    assert!(press(&mut app, KeyCode::Down).is_continue());
    let wide = title(&mut app, 200);
    assert!(wide.starts_with("╭─ proc 3 ─ / filter ───"), "{wide}");
    assert!(wide.ends_with("─ info | finder | copy | kill ─╮"), "{wide}");

    // the count bold and plain, the hint keys cyan, their labels faint, the separators dim
    let buf = render_buffer(&mut app, 200, 50);
    let style = |text| {
      let cell = &buf[(x_of(&wide, text), PROC_Y)];
      (cell.fg, cell.modifier)
    };
    let (bold, plain) = ((theme::TEXT, Modifier::BOLD), (theme::TEXT, Modifier::empty()));
    let (cyan, faint) = ((theme::KEY, Modifier::empty()), (theme::TEXT, Modifier::DIM));
    let sep = (theme::DIM, Modifier::empty());
    let cells = ["proc", " 3", "/ ", " filter", "info", "nfo", " | "];
    assert_eq!(cells.map(style), [bold, plain, cyan, faint, cyan, faint, sep]);

    // `e` inside `finder`
    let cells = ["finder", "er | ", "r | ", "| copy", "copy", "opy", "| kill", "kill", "ill"];
    assert_eq!(cells.map(style), [faint, cyan, faint, sep, cyan, faint, sep, cyan, faint]);

    // on a narrow box they go first, all together
    let narrow = "╭─ proc 3 ─ / filter ─ info | finder | copy | kill ─╮";
    assert_eq!(title(&mut app, 53), narrow);
    assert_eq!(title(&mut app, 52), format!("╭─ proc 3 ─ / filter {}╮", "─".repeat(30)));

    // typing: keys are text, no hints; then a set filter with the selection in it
    for c in "/saf".chars() {
      assert!(app.handle_key(key(c)).is_continue());
    }
    let typing = title(&mut app, 200);
    assert!(typing.starts_with("╭─ proc 1/3 ─ / saf█ ───") && !typing.contains("sort"), "{typing}");
    assert!(!typing.contains("kill"), "{typing}");
    assert!(press(&mut app, KeyCode::Down).is_continue());
    let filtered = title(&mut app, 200);
    assert!(
      filtered.starts_with("╭─ proc 1/3 ─ / saf ───")
        && filtered.ends_with(" info | finder | copy | kill ─╮")
    );
  }

  #[test]
  fn filter_terms_show_their_totals_above_the_processes() {
    let mut app = app_with_procs(varied_procs()); // [631, 2301, 1]
    for c in "/a, w".chars() {
      assert!(press(&mut app, KeyCode::Char(c)).is_continue());
    }
    let buf = render_buffer(&mut app, 200, 50);
    let words = |y| proc_row(&buf, y).split_whitespace().map(str::to_string).collect::<Vec<_>>();

    // sorted by CPU like the processes; `a`: Safari and launchd, whose missing power reading
    // makes the sum a lower bound; DISK and NET sum the known rates
    let window_server = ["2d05h", "25.0", "300M", "40.0", "1.50W", "0K/s", "0K/s", "│"];
    assert_eq!(words(2), [&["│", "×1", "w"][..], &window_server].concat());
    let a = ["3:37:41", "12.0", "1.5G", "5.0", "≥0.80W", "150M/s", "3M/s", "│"];
    assert_eq!(words(3), [&["│", "×2", "a"][..], &a].concat());
    assert!(proc_row(&buf, 4).starts_with("│ ────"), "{}", proc_row(&buf, 4));
    assert_eq!(words(5)[1..3], ["631", "WindowServer"]);
    let total = x_of(&proc_row(&buf, 3), "×2");
    assert!(buf[(total, PROC_Y + 3)].modifier.contains(ratatui::style::Modifier::BOLD));

    // a click on the first process below the totals selects it
    click(&mut app, 10, PROC_Y + 5);
    assert_eq!(app.proc_view.selected().map(|p| p.pid), Some(631));
  }

  #[test]
  fn the_bottom_border_has_no_note_and_not_the_selected_process() {
    let bottom = |app: &mut App| row(&render_buffer(app, 200, 50), 49);
    let mut app = app_with_procs(varied_procs()); // [631, 2301, 1]
    // no note, though launchd has no POWER reading next to processes with one; no PID or path
    for _ in 0..2 {
      let shown = bottom(&mut app);
      assert!(shown.starts_with("╰──────") && !shown.contains("631"), "{shown}");
      assert!(press(&mut app, KeyCode::Down).is_continue());
    }
  }

  #[test]
  fn the_name_column_has_the_arguments_of_own_processes() {
    let (mut app, fake) = kill_app();
    for (pid, args) in [(1, "no"), (631, "-daemon"), (2301, &format!("--a {}", "x".repeat(300)))] {
      fake.0.borrow_mut().args.insert(pid, args.to_string());
    }
    assert!(press(&mut app, KeyCode::Esc).is_continue());
    put_procs(&mut app, varied_procs());

    let buf = render_buffer(&mut app, 200, 50);
    let rows: Vec<String> = (0..50).map(|y| row(&buf, y)).collect();
    let find = |name: &str| rows.iter().position(|row| row.contains(name)).unwrap();
    let server = &rows[find("WindowServer")];
    assert!(server.contains("WindowServer -daemon  "), "{server}");
    let x = server[..server.find("-daemon").unwrap()].chars().count() as u16;
    assert_eq!(buf[(x, find("WindowServer") as u16)].fg, theme::DIM);

    // cut at the end of the column, and none for a process of another user
    assert!(
      rows[find("Safari")].contains("Safari --a xxx") && rows[find("Safari")].contains("x… ")
    );
    assert!(!rows[find("launchd")].contains("launchd no"));

    // one read a row for all the frames of a sample
    render_buffer(&mut app, 200, 50);
    assert_eq!(fake.0.borrow().arg_reads, 2);
    put_procs(&mut app, varied_procs());
    render_buffer(&mut app, 200, 50);
    assert_eq!(fake.0.borrow().arg_reads, 4);
  }

  /// `app_with_procs` of `varied_procs` with WindowServer selected, killing through a fake with
  /// their processes.
  fn kill_app() -> (App, FakeSys) {
    let mut app = app_with_procs(varied_procs()); // [631, 2301, 1]
    let (kill, fake) = FakeSys::kill(&[1, 631, 2301]);
    app.kill = kill;
    assert!(press(&mut app, KeyCode::Down).is_continue());
    (app, fake)
  }

  #[test]
  fn k_opens_a_popup_and_enter_kills_its_process() {
    let (mut app, fake) = kill_app();
    assert!(app.handle_key(key('k')).is_continue());
    // centered over the process box
    let buf = render_buffer(&mut app, 200, 50);
    assert!(row(&buf, 31).contains("╭─ Kill process? ──"), "{}", row(&buf, 31));
    assert!(row(&buf, 33).contains("│  WindowServer "), "{}", row(&buf, 33));
    assert!(row(&buf, 34).contains("│  pid 631 · vlad "), "{}", row(&buf, 34));

    // a new sample without WindowServer drops the selection: Enter still kills the popup's process
    let mut procs = varied_procs();
    procs.remove(1);
    put_procs(&mut app, procs);
    assert_eq!(app.proc_view.selected_pid(), None);
    assert!(press(&mut app, KeyCode::Enter).is_continue());
    assert!(!app.kill.is_open());
    assert_eq!(fake.calls(), [(631, 0), (631, libc::SIGTERM)]);
  }

  #[test]
  fn q_is_esc_while_something_is_open_and_other_layouts_act_as_latin() {
    let mut app = app_with_procs(varied_procs()); // [631, 2301, 1]
    render_buffer(&mut app, 200, 50);
    // Ctrl, Alt or Cmd with a letter does nothing
    for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT, KeyModifiers::SUPER] {
      for c in ['q', 'm', 'j'] {
        assert!(app.handle_key(KeyEvent::new(KeyCode::Char(c), modifiers)).is_continue());
      }
    }

    assert_eq!((app.system, app.proc_view.selected_pid()), (false, None));

    // q goes back from the Mac page (`ь` is `m`), the help and the options (`й` is `q`)
    assert!(app.handle_key(key('ь')).is_continue() && app.system);
    assert!(app.handle_key(key('q')).is_continue() && !app.system);
    assert!(app.handle_key(key('?')).is_continue() && app.help);
    assert!(app.handle_key(key('q')).is_continue() && !app.help);
    assert!(app.handle_key(key('o')).is_continue() && app.options.is_some());
    assert!(app.handle_key(key('й')).is_continue() && app.options.is_none());

    // ↓ selects; Enter opens the files, `ш` (`i`) closes them; Esc deselects and never quits
    assert!(press(&mut app, KeyCode::Down).is_continue());
    assert_eq!(app.proc_view.selected_pid(), Some(631));
    assert!(press(&mut app, KeyCode::Enter).is_continue() && app.info.is_some());
    assert!(app.handle_key(key('ш')).is_continue() && app.info.is_none());
    assert!(press(&mut app, KeyCode::Esc).is_continue());
    assert_eq!(app.proc_view.selected_pid(), None);
    assert!(press(&mut app, KeyCode::Esc).is_continue());

    // a selection alone doesn't keep `q` from quitting
    assert!(press(&mut app, KeyCode::Down).is_continue());
    assert!(app.handle_key(key('й')).is_break());
  }

  #[test]
  fn q_closes_the_kill_popup_without_quitting() {
    let (mut app, fake) = kill_app();
    assert!(app.handle_key(key('k')).is_continue());
    assert!(app.handle_key(key('q')).is_continue());
    assert!(!app.kill.is_open());
    assert_eq!(fake.calls(), [(631, 0)]);
    // closed: `q` quits again
    assert!(app.handle_key(key('q')).is_break());
  }

  #[test]
  fn the_kill_popup_takes_clicks_on_its_buttons_and_closes_with_the_list() {
    let (mut app, fake) = kill_app();
    assert!(app.handle_key(key('k')).is_continue());
    let buf = render_buffer(&mut app, 200, 50);
    // the wheel and focus loss leave the popup and the list as they are
    app.handle_mouse(mouse(MouseEventKind::ScrollDown, 100, PROC_Y + 10));
    assert!(app.handle_event(Event::FocusLost, &RwLock::new(TUI_MIN_MS)).is_continue());
    assert!(app.kill.is_open() && app.proc_view.selected_pid() == Some(631));

    let y = (0..50).find(|&y| row(&buf, y).contains("[ Force kill ]")).unwrap();
    click(&mut app, x_of(&row(&buf, y), "[ Force kill ]"), y);
    assert!(!app.kill.is_open());
    assert_eq!(fake.calls(), [(631, 0), (631, libc::SIGKILL)]);

    // a click outside closes it, sending nothing, and leaves the list as it is
    assert!(app.handle_key(key('k')).is_continue());
    render_buffer(&mut app, 200, 50);
    click(&mut app, 10, PROC_Y + 3);
    assert!(!app.kill.is_open() && app.proc_view.selected_pid() == Some(631));
    assert_eq!(fake.calls(), [(631, 0), (631, libc::SIGKILL), (631, 0)]);

    // the window too small for the list
    assert!(app.handle_key(key('k')).is_continue());
    drop(render_buffer(&mut app, 60, 12));
    assert!(!app.kill.is_open());
  }

  /// `kill_app` with the cwd and a log file open in WindowServer.
  fn info_app() -> (App, FakeSys) {
    let (app, fake) = kill_app();
    let cwd = OpenFile { fd: None, kind: Kind::Cwd, text: "/".into(), mode: "" };
    let log =
      OpenFile { fd: Some(3), kind: Kind::File, text: "/var/log/system.log".into(), mode: "r-" };
    fake.0.borrow_mut().files.insert(631, Ok(vec![cwd, log]));
    (app, fake)
  }

  #[test]
  fn paused_overlay_holds_files_and_metrics_keep_updating() {
    let (mut app, fake) = info_app();
    assert!(app.handle_key(key('i')).is_continue());
    assert!(app.handle_key(key(' ')).is_continue());
    let lines = |app: &mut App| [1, 2].map(|y| proc_row(&render_buffer(app, 200, 50), y));
    let before = lines(&mut app);
    fake.0.borrow_mut().files.get_mut(&631).unwrap().as_mut().unwrap().clear();
    let mut procs = varied_procs();
    procs[1].cpu_pct = 99.0;
    put_procs(&mut app, procs);
    assert_eq!(lines(&mut app), before);
    let metrics = Metrics { sys_power: 42.0, ..test_metrics() };
    assert!(
      app
        .handle_event(
          Event::Update { metrics: Box::new(metrics), procs: None },
          &RwLock::new(TUI_MIN_MS)
        )
        .is_continue()
    );
    assert_eq!(app.sys_power.items[0], 42000);
    assert!(app.handle_key(key('q')).is_continue());
    assert_eq!(app.proc_view.selected().unwrap().cpu_pct, 99.0);
    assert!(app.handle_key(key('i')).is_continue());
    assert!(proc_row(&render_buffer(&mut app, 200, 50), 2).contains("0 fds"));
    assert!(app.handle_key(key('/')).is_continue());
    assert!(app.handle_key(key(' ')).is_continue());
    assert!(app.proc_view.paused, "Space in a filter is text");
    let mut term = Terminal::new(TestBackend::new(20, 20)).unwrap();
    term.draw(|f| app.info.as_mut().unwrap().render(f, f.area(), true)).unwrap();
    assert!(row(term.backend().buffer(), 19).contains("paused"));
    assert!(press(&mut app, KeyCode::Esc).is_continue());
    for width in [200, 60, 20] {
      let mut term = Terminal::new(TestBackend::new(width, 20)).unwrap();
      term.draw(|f| app.info.as_mut().unwrap().render(f, f.area(), true)).unwrap();
      assert!(screen_text(term.backend().buffer()).contains("paused"));
    }

    assert!(app.handle_key(key(' ')).is_continue());
    put_procs(&mut app, varied_procs());
    assert!(!app.proc_view.paused);
  }

  #[test]
  fn paused_rows_dim_exits_preserve_safe_actions_and_indicator_with_filters() {
    let (mut app, fake) = info_app();
    assert!(app.handle_key(key(' ')).is_continue());
    let mut procs = varied_procs();
    procs.retain(|p| p.pid != 631);
    let mut new = procs[1].clone();
    new.pid = 9000;
    new.name = "new worker".into();
    procs.push(new);
    put_procs(&mut app, procs);

    let buf = render_buffer(&mut app, 200, 50);
    let exited = proc_row(&buf, 2);
    assert!(exited.contains("WindowServer") && !exited.contains("(exited)"), "{exited}");
    assert_eq!(exited.split_whitespace().filter(|s| *s == "-").count(), 7);
    assert!(!screen_text(&buf).contains("new worker"));

    let pid = &buf[(2, PROC_Y + 2)];
    assert_eq!(pid.fg, ratatui::style::Color::Red);
    assert!(pid.modifier.contains(Modifier::DIM));
    assert!(!pid.modifier.contains(Modifier::REVERSED));
    let name_x = exited[..exited.find("WindowServer").unwrap()].chars().count() as u16;
    let name = &buf[(name_x, PROC_Y + 2)];
    assert!(name.modifier.contains(Modifier::REVERSED));
    assert!(!name.modifier.contains(Modifier::DIM));
    assert_eq!(name.fg, theme::TEXT);
    assert!(press(&mut app, KeyCode::Down).is_continue());
    let dimmed = render_buffer(&mut app, 200, 50);
    assert!(dimmed[(2, PROC_Y + 2)].modifier.contains(Modifier::DIM));
    assert_ne!(dimmed[(2, PROC_Y + 2)].fg, ratatui::style::Color::Red);
    let live_pid = &dimmed[(2, PROC_Y + 3)];
    assert_eq!(live_pid.fg, theme::TEXT);
    assert!(live_pid.modifier.contains(Modifier::REVERSED));
    assert!(!live_pid.modifier.contains(Modifier::DIM));
    assert!(press(&mut app, KeyCode::Up).is_continue());
    for width in [200, 60, 30, 20, 12] {
      let mut term = Terminal::new(TestBackend::new(width, 50)).unwrap();
      term.draw(|f| app.render_proc_box(f, f.area())).unwrap();
      let buf = term.backend().buffer();
      let footer = row(buf, 49);
      assert!(footer.contains("paused"), "{width}: {footer}");
      let x = footer[..footer.find("paused").unwrap()].chars().count() as u16;
      assert_eq!(buf[(x, 49)].fg, ratatui::style::Color::Yellow);
      assert!(buf[(x, 49)].modifier.contains(Modifier::BOLD));
    }

    for code in [KeyCode::Char('i'), KeyCode::Enter, KeyCode::Char('k')] {
      assert!(press(&mut app, code).is_continue());
    }

    assert!(app.info.is_none() && !app.kill.is_open() && fake.calls().is_empty());
    assert!(app.handle_key(key('c')).is_continue());
    assert_eq!(fake.0.borrow().copied, [WINDOW_SERVER]);
    let footer = row(&render_buffer(&mut app, 200, 50), 49);
    assert!(footer.contains("copied") && footer.contains("paused"));
    for c in "/this is a very long filter".chars() {
      assert!(app.handle_key(key(c)).is_continue());
    }

    assert!(app.handle_key(key(' ')).is_continue());
    assert!(app.proc_view.paused && app.proc_view.filter().ends_with(' '));
    assert!(row(&render_buffer(&mut app, 30, 50), 49).contains("paused"));
    assert!(press(&mut app, KeyCode::Enter).is_continue());
    // over the help Space closes it and resumes the list
    assert!(app.handle_key(key('?')).is_continue());
    assert!(app.handle_key(key(' ')).is_continue() && !app.help && !app.proc_view.paused);
    assert!(press(&mut app, KeyCode::Esc).is_continue());
    render_buffer(&mut app, 60, 12);
    assert!(!app.proc_view.paused);
  }

  #[test]
  fn i_opens_the_files_of_the_selected_process_over_the_list() {
    let (mut app, fake) = info_app();
    assert!(app.handle_key(key('i')).is_continue());
    let buf = render_buffer(&mut app, 200, 50);
    let title = proc_row(&buf, 0);
    assert!(title.starts_with("╭─ WindowServer 631 ───"), "{title}");
    assert!(title.ends_with("─ finder | copy ─╮"), "{title}");
    assert!(proc_row(&buf, 2).starts_with("│ 1 fds  1 files "), "{}", proc_row(&buf, 2));
    assert!(proc_row(&buf, 3).starts_with("├─ / filter ───"), "{}", proc_row(&buf, 3));
    assert!(proc_row(&buf, 4).starts_with(&format!("│ exe       {WINDOW_SERVER} ")));
    assert!(proc_row(&buf, 5).starts_with("│ cwd       / "), "{}", proc_row(&buf, 5));
    assert!(proc_row(&buf, 6).starts_with("│ file  r-  /var/log/system.log "));
    assert_eq!(proc_row(&buf, 29), format!("╰{} i back | ? ─╯", "─".repeat(185)));

    // it takes the keys of the list and the settings (`i` and `q` close it, `m` `o` `p` go on to
    // their screen); Ctrl-C still quits
    for c in ['k', 's', 'v'] {
      assert!(app.handle_key(key(c)).is_continue(), "{c}");
    }
    assert!(!app.kill.is_open() && app.cfg.show_procs && app.cfg.view_type == ViewType::Graph);
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(app.handle_key(ctrl_c), ControlFlow::Break(()));
    // the wheel moves its selection, not the list's; `e` reveals the selected file, `f` nothing
    app.handle_mouse(mouse(MouseEventKind::ScrollDown, 100, PROC_Y + 6));
    app.handle_mouse(mouse(MouseEventKind::ScrollDown, 100, PROC_Y + 6));
    assert!(app.handle_key(key('f')).is_continue() && fake.0.borrow().revealed.is_empty());
    assert!(app.handle_key(key('e')).is_continue());
    assert_eq!(fake.0.borrow().revealed, ["/var/log/system.log"]);
    assert_eq!(app.proc_view.selected_pid(), Some(631));

    // each sample reads the files again, and the name and path of the process (an exec)
    let pipe = OpenFile { fd: Some(4), kind: Kind::Pipe, text: String::new(), mode: "" };
    fake.0.borrow_mut().files.get_mut(&631).unwrap().as_mut().unwrap().push(pipe);
    let mut procs = varied_procs();
    (procs[1].name, procs[1].path) = ("zsh".into(), "/bin/zsh".into());
    put_procs(&mut app, procs);
    let buf = render_buffer(&mut app, 200, 50);
    assert!(proc_row(&buf, 0).starts_with("╭─ zsh 631 ─"), "{}", proc_row(&buf, 0));
    assert!(proc_row(&buf, 2).starts_with("│ 2 fds  1 files  1 pipes "));
    assert!(proc_row(&buf, 4).starts_with("│ exe       /bin/zsh "));
    // focus loss ends filter input, Esc then closes it and the list has its keys back
    assert!(app.handle_key(key('/')).is_continue());
    assert!(app.handle_event(Event::FocusLost, &RwLock::new(TUI_MIN_MS)).is_continue());
    assert!(press(&mut app, KeyCode::Esc).is_continue());
    assert!(app.info.is_none());
    assert!(press(&mut app, KeyCode::Down).is_continue());
    assert_eq!(app.proc_view.selected_pid(), Some(2301));

    // it closes with the list
    assert!(press(&mut app, KeyCode::Up).is_continue() && app.handle_key(key('i')).is_continue());
    render_buffer(&mut app, 60, 12);
    assert!(app.info.is_none());
  }

  #[test]
  fn the_help_opens_over_the_info_overlay_and_closes_back_to_it() {
    let (mut app, _fake) = info_app();
    assert!(app.handle_key(key('i')).is_continue() && press(&mut app, KeyCode::Down).is_continue());
    let cwd_selected = |app: &mut App| {
      let buf = render_buffer(app, 200, 50);
      buf[(2, PROC_Y + 5)].modifier.contains(Modifier::REVERSED)
    };
    assert!(cwd_selected(&mut app));

    // over it the help takes the wheel; Esc closes the help, not the overlay, and `copied` went
    // with the `?`
    assert!(app.handle_key(key('c')).is_continue());
    assert!(row(&render_buffer(&mut app, 200, 50), 49).starts_with("╰─ copied ─"));
    assert!(app.handle_key(key('?')).is_continue());
    assert!(render_to_string(&mut app, 200, 50).contains("╭─ help ─"));
    app.handle_mouse(mouse(MouseEventKind::ScrollDown, 100, PROC_Y + 6));
    assert!(press(&mut app, KeyCode::Esc).is_continue());
    assert!(!app.help && app.info.is_some() && cwd_selected(&mut app));
    assert!(!row(&render_buffer(&mut app, 200, 50), 49).contains("copied"));

    // another key closes it and goes to the overlay
    assert!(app.handle_key(key('?')).is_continue() && app.handle_key(key('c')).is_continue());
    assert!(!app.help && row(&render_buffer(&mut app, 200, 50), 49).starts_with("╰─ copied ─"));

    // typed into its filter `?` is text
    assert!(app.handle_key(key('/')).is_continue() && app.handle_key(key('?')).is_continue());
    assert!(!app.help);
    assert!(proc_row(&render_buffer(&mut app, 200, 50), 3).starts_with("├─ / ?█ "));
  }

  #[test]
  fn q_closes_the_info_overlay_without_quitting() {
    let (mut app, _fake) = info_app();
    let row = |app: &mut App, y| proc_row(&render_buffer(app, 200, 50), y);
    assert!(app.handle_key(key('i')).is_continue());
    // typed into its filter `q` is text
    assert!(app.handle_key(key('/')).is_continue() && app.handle_key(key('q')).is_continue());
    assert!(press(&mut app, KeyCode::Enter).is_continue());
    assert!(row(&mut app, 3).starts_with("├─ / q ───"), "{}", row(&mut app, 3));
    // then, as Esc, it clears the filter and closes the overlay
    assert!(app.handle_key(key('q')).is_continue());
    assert!(row(&mut app, 3).starts_with("├─ / filter ───"), "{}", row(&mut app, 3));
    assert!(app.handle_key(key('q')).is_continue());
    assert!(app.info.is_none());
    assert!(row(&mut app, 0).starts_with("╭─ proc 3 ─"), "{}", row(&mut app, 0));
    // closed: `q` quits again
    assert!(app.handle_key(key('q')).is_break());
  }

  #[test]
  fn e_shows_the_selected_process_in_finder() {
    let (mut app, fake) = info_app();
    // `f` is not bound
    assert!(app.handle_key(key('f')).is_continue() && fake.0.borrow().revealed.is_empty());
    assert!(app.handle_key(key('e')).is_continue());
    assert_eq!(fake.0.borrow().revealed, [WINDOW_SERVER]);

    // typed into the filter it is text; without a selection `i` and `e` do nothing
    assert!(app.handle_key(key('/')).is_continue() && app.handle_key(key('e')).is_continue());
    assert_eq!(app.proc_view.filter(), "e");
    for code in [KeyCode::Esc, KeyCode::Esc, KeyCode::Char('e'), KeyCode::Char('i')] {
      assert!(press(&mut app, code).is_continue());
    }
    assert_eq!((app.proc_view.selected_pid(), app.info.is_none()), (None, true));
    assert_eq!(fake.0.borrow().revealed.len(), 1);

    // nothing for a process without a readable path
    let mut app = app_with_procs(test_procs());
    let (kill, fake) = FakeSys::kill(&[]);
    app.kill = kill;
    assert!(press(&mut app, KeyCode::Down).is_continue() && app.handle_key(key('e')).is_continue());
    assert!(fake.0.borrow().revealed.is_empty());
  }

  #[test]
  fn c_copies_the_path_of_the_selected_process() {
    let (mut app, fake) = info_app();
    let bottom = |app: &mut App| row(&render_buffer(app, 200, 50), 49);
    assert!(app.handle_key(key('c')).is_continue());
    assert_eq!(fake.0.borrow().copied, [WINDOW_SERVER]);
    // `copied` faint until the next key
    let buf = render_buffer(&mut app, 200, 50);
    assert!(row(&buf, 49).starts_with("╰─ copied ─"), "{}", row(&buf, 49));
    assert_eq!(buf[(3, 49)].modifier, Modifier::DIM);
    assert!(press(&mut app, KeyCode::Down).is_continue());
    assert!(!bottom(&mut app).contains("copied"));

    // typed into the filter it is text; nothing for a process without a readable path
    assert!(app.handle_key(key('/')).is_continue() && app.handle_key(key('c')).is_continue());
    assert_eq!((app.proc_view.filter(), fake.0.borrow().copied.len()), ("c", 1));
    let mut app = app_with_procs(test_procs());
    let (kill, fake) = FakeSys::kill(&[]);
    app.kill = kill;
    assert!(press(&mut app, KeyCode::Down).is_continue() && app.handle_key(key('c')).is_continue());
    assert!(fake.0.borrow().copied.is_empty() && !bottom(&mut app).contains("copied"));
  }

  #[test]
  fn k_typed_into_the_filter_stays_text() {
    let (mut app, fake) = kill_app();
    assert!(app.handle_key(key('/')).is_continue() && app.handle_key(key('k')).is_continue());
    assert_eq!((app.proc_view.filter(), app.kill.is_open(), fake.calls()), ("k", false, vec![]));
  }

  #[test]
  fn k_after_moving_from_the_filter_into_the_list_opens_the_popup() {
    let mut app = app_with_procs(varied_procs());
    for c in "/saf".chars() {
      assert!(app.handle_key(key(c)).is_continue());
    }
    assert!(press(&mut app, KeyCode::Down).is_continue());
    assert!(app.handle_key(key('k')).is_continue());
    assert_eq!((app.proc_view.filter(), app.kill.is_open()), ("saf", true));
  }

  #[test]
  fn a_sample_started_before_a_hide_and_show_never_reaches_the_list() {
    let mut app = test_app();
    render_buffer(&mut app, 200, 50);
    let msec = RwLock::new(app.cfg.interval());
    let update = |showing| Event::Update {
      metrics: Box::new(test_metrics()),
      procs: Some((showing, test_procs())),
    };

    // a sample started in this showing arrives after the panel was hidden and shown again
    let stale = app.procs_shown.showing().unwrap();
    render_buffer(&mut app, 60, 12);
    render_buffer(&mut app, 200, 50);
    assert!(app.procs_visible());
    assert!(app.handle_event(update(stale), &msec).is_continue());
    assert_eq!(app.proc_view.procs(), None, "a stale sample reached the list");
    assert!(render_to_string(&mut app, 200, 50).contains("collecting…"));

    // a sample of the new showing fills the list
    let showing = app.procs_shown.showing().unwrap();
    assert!(app.handle_event(update(showing), &msec).is_continue());
    assert_eq!(app.proc_view.procs(), Some(test_procs().as_slice()));
  }

  #[test]
  fn processes_join_ticks_at_least_250_ms_apart() {
    for (msec, every) in [(100, 3), (150, 2), (250, 1), (1000, 1)] {
      let interval = Duration::from_millis(msec);
      let baseline = Instant::now();
      let (mut tick, mut last, mut joined) = (baseline, baseline, vec![]);
      for n in 1..=12 {
        tick = crate::next_tick(tick, interval, tick);
        if procs_due(last, tick) {
          last = tick;
          joined.push(n);
        }
      }

      assert_eq!(joined, (1..=12).filter(|n| n % every == 0).collect::<Vec<_>>(), "{msec}");
    }
  }

  #[test]
  fn network_is_sampled_only_while_net_is_on_screen() {
    // wide: NET shown; narrow: dropped first; hidden in the options; sorted by while hidden
    let mut app = with_procs(test_app(), varied_procs());
    render_buffer(&mut app, 160, 40);
    assert!(app.procs_shown.net());
    render_buffer(&mut app, 80, 40);
    assert!(!app.procs_shown.net());

    app.proc_view.columns.retain(|c| *c != ProcSort::Net);
    render_buffer(&mut app, 160, 40);
    assert!(!app.procs_shown.net());
    app.proc_view.sort = ProcSort::Net;
    render_buffer(&mut app, 160, 40);
    assert!(app.procs_shown.net());

    // the list hidden or shown again: off until it is drawn with NET
    assert!(app.handle_key(key('p')).is_continue());
    render_buffer(&mut app, 160, 40);
    assert!(!app.procs_shown.net());
    app.procs_shown.set_net(true);
    assert!(!app.procs_shown.net());
  }

  #[test]
  fn wait_change_returns_on_a_change_of_showing_or_interval_and_else_at_the_deadline() {
    let (shown, msec) = (ProcsShown::default(), RwLock::new(1000));
    let far = Instant::now() + Duration::from_secs(5);

    // a hide with a show right after it: the new showing, at once
    shown.set(true);
    let first = shown.showing();
    shown.set(false);
    shown.set(true);
    assert_ne!(shown.showing(), first);
    assert_eq!(shown.wait_change(first, &msec, 1000, far), shown.showing());

    // a new interval: at once
    shown.set_interval(&msec, 100);
    assert_eq!(shown.wait_change(shown.showing(), &msec, 1000, far), shown.showing());
    assert!(Instant::now() < far - Duration::from_secs(4));

    // no change: at the deadline
    let deadline = Instant::now() + Duration::from_millis(50);
    assert_eq!(shown.wait_change(shown.showing(), &msec, 100, deadline), shown.showing());
    assert!(Instant::now() >= deadline);
  }
}
