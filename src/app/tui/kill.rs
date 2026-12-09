//! Killing the selected process (`k`) from a popup: Terminate (SIGTERM), Force kill (SIGKILL) or
//! Cancel. Only the sampled process gets a signal: a `ps` row (no sampled start time) gets none,
//! and the start time is read again right before `kill()`; macOS has no identity-bound kill.

use std::fmt;
use std::io::{self, Write};
use std::process::{self, Command, Stdio};

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Margin, Position, Rect};
use ratatui::text::{Line, Text};
use ratatui::widgets::Clear;

use super::boxes::{Titles, cells, draw_box};
use super::proc_view::{cut_end, cut_start};
use super::theme::{self, dim, faint, heading, text};
use crate::fds::{self, OpenFile};
use crate::procs::{self, ProcInfo};

/// A button: its label and the signal it sends (none: it closes the popup). The buttons with a
/// signal are pressed by the first letter of their label (in lower case), shown as a key when not
/// selected; Cancel has no letter (Esc and `q` close, as in macOS dialogs and the help); an error
/// has only OK.
type Button = (&'static str, Option<i32>);
const CHOICES: [Button; 3] =
  [("Terminate", Some(libc::SIGTERM)), ("Force kill", Some(libc::SIGKILL)), ("Cancel", None)];
const OK: [Button; 1] = [("OK", None)];

/// System calls of the process actions (kill, info, reveal, copy), so tests can use a fake.
pub(super) trait ProcSys: fmt::Debug {
  /// `kill(pid, sig)`; the errno when it fails.
  fn signal(&self, pid: i32, sig: i32) -> Result<(), i32>;
  /// Start time of `pid` (seconds, microseconds), as `ProcInfo::started` has it; `None` when it
  /// is gone, a zombie or not readable for this user.
  fn identity(&self, pid: i32) -> Option<(u64, u64)>;
  /// The working directory and open descriptors of `pid`; the errno when it can't be read.
  fn open_files(&self, pid: i32) -> Result<Vec<OpenFile>, i32>;
  /// The arguments of `pid` after `argv[0]`, joined by spaces; `None` when they can't be read.
  fn args(&self, pid: i32) -> Option<String>;
  /// `open -R path`: shows it in Finder.
  fn reveal(&self, path: &str);
  /// Puts `text` on the clipboard (`pbcopy`).
  fn copy(&self, text: &str);
}

/// The real system calls.
#[derive(Debug)]
pub(super) struct LibcSys;

impl ProcSys for LibcSys {
  fn signal(&self, pid: i32, sig: i32) -> Result<(), i32> {
    let failed = unsafe { libc::kill(pid, sig) } != 0;
    if failed { Err(io::Error::last_os_error().raw_os_error().unwrap_or(0)) } else { Ok(()) }
  }

  fn identity(&self, pid: i32) -> Option<(u64, u64)> {
    let info = procs::bsd_info(pid)?;
    (info.pbi_status != libc::SZOMB).then_some((info.pbi_start_tvsec, info.pbi_start_tvusec))
  }

  fn open_files(&self, pid: i32) -> Result<Vec<OpenFile>, i32> {
    fds::open_files(pid)
  }

  fn args(&self, pid: i32) -> Option<String> {
    Some(procs::args(pid)?.get(1..)?.join(" "))
  }

  /// Spawned with null stdio and reaped on a thread, so the UI never waits and no zombie stays.
  fn reveal(&self, path: &str) {
    let mut open = Command::new("/usr/bin/open");
    open.args(["-R", path]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Ok(mut child) = open.spawn() {
      std::thread::spawn(move || child.wait());
    }
  }

  /// Written and reaped on a thread, as `reveal`. pbcopy reads its input in the locale's
  /// encoding, so the text, UTF-8, gets a UTF-8 locale whatever macmon was started with.
  fn copy(&self, text: &str) {
    let mut pbcopy = Command::new("/usr/bin/pbcopy");
    pbcopy.env("LC_ALL", "en_US.UTF-8").stdin(Stdio::piped());
    pbcopy.stdout(Stdio::null()).stderr(Stdio::null());
    if let Ok(mut child) = pbcopy.spawn() {
      let (stdin, text) = (child.stdin.take(), text.to_string());
      std::thread::spawn(move || {
        // closing stdin ends pbcopy's input
        stdin.map(|mut stdin| stdin.write_all(text.as_bytes()));
        child.wait()
      });
    }
  }
}

/// The text for a failed call: `Already exited`, `Not permitted`, or the `strerror`.
pub(super) fn failure(errno: i32) -> String {
  let text = io::Error::from_raw_os_error(errno).to_string();
  match errno {
    libc::ESRCH => "Already exited".into(),
    libc::EPERM => "Not permitted".into(),
    _ => text.replace(&format!(" (os error {errno})"), ""),
  }
}

/// The popup for one process: its start time or why it can't be killed, and its buttons' state.
#[derive(Debug)]
struct Popup {
  proc: ProcInfo,
  state: Result<(u64, u64), String>,
  selected: usize,
  rects: Vec<Rect>,
}

/// The kill popup (`k`) with the system calls it goes through.
#[derive(Debug)]
pub(super) struct Kill {
  /// Shared with the info overlay and `e`, which `App` hands them to.
  pub(super) sys: Box<dyn ProcSys>,
  popup: Option<Popup>,
}

/// The real system calls; in tests a fake without processes, so no test signals a real one.
impl Default for Kill {
  fn default() -> Self {
    #[cfg(not(test))]
    let sys = LibcSys;
    #[cfg(test)]
    let sys = tests::FakeSys::default();
    Self { sys: Box::new(sys), popup: None }
  }
}

impl Kill {
  /// Whether the popup is open: every key goes to `handle_key` then.
  pub(super) fn is_open(&self) -> bool {
    self.popup.is_some()
  }

  /// Opens the popup for `proc`, Terminate selected.
  pub(super) fn open(&mut self, proc: &ProcInfo) {
    let state = self.check(proc.pid, proc.started);
    self.popup = Some(Popup { proc: proc.clone(), state, selected: 0, rects: vec![] });
  }

  /// `started`, when `pid` may be signalled and is still the process sampled with it.
  fn check(&self, pid: i32, started: Option<(u64, u64)>) -> Result<(u64, u64), String> {
    match pid {
      ..=0 => return Err(format!("Won't kill pid {pid}")),
      1 => return Err("Won't kill launchd".into()),
      _ if pid as u32 == process::id() => return Err("Won't kill macmon itself".into()),
      _ => {}
    }
    self.sys.signal(pid, 0).map_err(failure)?;
    let started = started.ok_or_else(|| failure(libc::EPERM))?;
    // gone since the sample, or a zombie (unreadable)
    if self.sys.identity(pid) != Some(started) {
      return Err(failure(libc::ESRCH));
    }
    Ok(started)
  }

  pub(super) fn close(&mut self) {
    self.popup = None;
  }

  /// A key while the popup is open: `←` `→` and Tab select, Enter presses the selected button,
  /// `t` `f` theirs (no modifier, no error), Esc and `q` (no modifier) the last one (Cancel, OK),
  /// as in the help; others do nothing.
  pub(super) fn handle_key(&mut self, key: KeyEvent) {
    let Some(popup) = self.popup.as_mut() else { return };
    let (ok, selected) = (popup.state.is_ok(), popup.selected);
    let buttons = if ok { &CHOICES[..] } else { &OK };
    let letter = |b: &Button, c| b.1.is_some() && b.0.to_lowercase().starts_with(c);
    let shortcut = |c: char| CHOICES.iter().position(|b| ok && letter(b, c));
    let (plain, close) = (key.modifiers.is_empty(), Some(buttons.len() - 1));
    match key.code {
      KeyCode::Left | KeyCode::BackTab => popup.selected = selected.saturating_sub(1),
      KeyCode::Right | KeyCode::Tab => popup.selected = (selected + 1).min(buttons.len() - 1),
      KeyCode::Enter => self.press(Some(selected)),
      KeyCode::Esc => self.press(close),
      KeyCode::Char('q') if plain => self.press(close),
      KeyCode::Char(c) if plain => self.press(shortcut(c)),
      _ => {}
    }
  }

  /// A left click on a button presses it; other mouse events do nothing.
  pub(super) fn handle_mouse(&mut self, mouse: MouseEvent) {
    let at = Position::new(mouse.column, mouse.row);
    let hit = self.popup.as_ref().and_then(|p| p.rects.iter().position(|r| r.contains(at)));
    self.press(hit.filter(|_| mouse.kind == MouseEventKind::Down(MouseButton::Left)));
  }

  /// Presses button `i` (of `CHOICES` without an error), if any: a signal closes the popup or shows
  /// why it failed, over OK; Cancel and OK close it.
  fn press(&mut self, i: Option<usize>) {
    let (Some(popup), Some(i)) = (self.popup.as_mut(), i) else { return };
    let (&Ok(started), Some(sig)) = (&popup.state, CHOICES[i].1) else { return self.close() };
    // read again right before `kill()`: a pid reused since `k` gets no signal
    let same = self.sys.identity(popup.proc.pid) == Some(started);
    let sent = if same { self.sys.signal(popup.proc.pid, sig) } else { Err(libc::ESRCH) };
    match sent {
      Ok(()) => self.close(),
      Err(errno) => (popup.state, popup.selected, popup.rects) = (Err(failure(errno)), 0, vec![]),
    }
  }

  /// Draws the popup over `area`: `Kill <name>?`, `pid · user` and the path or the error, buttons.
  pub(super) fn render(&mut self, f: &mut Frame, area: Rect) {
    let Some(popup) = self.popup.as_mut().filter(|_| !area.is_empty()) else { return };
    let (proc, ok) = (&popup.proc, popup.state.is_ok());
    let (buttons, width) = (if ok { &CHOICES[..] } else { &OK }, usize::from(area.width.min(60)));
    let owner = format!("pid {} · {}", proc.pid, proc.user);
    // two blank columns on both sides of the text, the borders
    let lines = match &popup.state {
      Ok(_) if proc.path.is_empty() => vec![text(owner)],
      Ok(_) => vec![text(owner), dim(cut_start(&proc.path, width.saturating_sub(6)))],
      Err(error) => vec![text(error.as_str()), dim(owner)],
    };
    let rows = cells(lines.len());
    let rect = area.centered(Constraint::Length(cells(width)), Constraint::Length(rows + 6));
    f.render_widget(Clear, rect);
    // cut by hand, so `?` stays: `Kill ` and `?` and a blank cell and a border cell on both sides
    let name = cut_end(&proc.name, width.saturating_sub(12)) + if ok { "?" } else { "" };
    let inner = draw_box(f, rect, Titles::new(heading(format!("Kill {name}"))));
    // a blank row above, between and below when there is room
    let gap = u16::from(inner.height >= rows + 4);
    f.render_widget(Text::from_iter(lines), inner.inner(Margin::new(2, gap)));
    // centred; cut, or none, when they don't fit
    let row = buttons.iter().map(|b| b.0.len() + 7).sum::<usize>() - 3;
    let y = inner.y + rows + 2 * gap;
    let mut x = inner.x + inner.width.saturating_sub(cells(row)) / 2;
    popup.rects.clear();
    for (i, &(label, sig)) in buttons.iter().enumerate() {
      // selected: plain text in the reversed bar; others: dim brackets around a faint label, its
      // first letter a key when it is a shortcut (a button with a signal)
      let line = match (i == popup.selected, sig) {
        (true, _) => Line::from(text(format!("[ {label} ]"))).style(theme::SELECTED),
        (false, Some(_)) => {
          let (first, rest) = label.split_at(1);
          Line::from(vec![dim("[ "), theme::key(first), faint(rest), dim(" ]")])
        }
        (false, None) => Line::from(vec![dim("[ "), faint(label), dim(" ]")]),
      };
      let rect = Rect::new(x, y, cells(label.len() + 4), 1).intersection(inner);
      f.render_widget(line, rect);
      popup.rects.push(rect);
      x = x.saturating_add(cells(label.len() + 7));
    }
  }
}

#[cfg(test)]
pub(super) mod tests {
  use std::cell::RefCell;
  use std::collections::HashMap;
  use std::os::unix::process::ExitStatusExt;
  use std::process::{Child, Command};
  use std::rc::Rc;

  use ratatui::Terminal;
  use ratatui::backend::TestBackend;
  use ratatui::buffer::Buffer;
  use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
  };
  use ratatui::style::Modifier;

  use super::{Kill, LibcSys, ProcSys, theme};
  use crate::fds::OpenFile;
  use crate::procs::{self, ProcInfo};

  /// A fake process: its start second (`None`: unreadable, as a zombie) and the errno of signals.
  type FakeProc = (Option<u64>, Option<i32>);

  /// The fake processes, `(pid, signal)` of every `signal` call, the open files of each pid (none
  /// listed: `ESRCH`), the arguments and the reads of them, the path of every `reveal` call and the
  /// text of every `copy` call.
  #[derive(Debug, Default)]
  pub(crate) struct FakeState {
    procs: HashMap<i32, FakeProc>,
    calls: Vec<(i32, i32)>,
    pub(crate) files: HashMap<i32, Result<Vec<OpenFile>, i32>>,
    pub(crate) args: HashMap<i32, String>,
    pub(crate) arg_reads: usize,
    pub(crate) revealed: Vec<String>,
    pub(crate) copied: Vec<String>,
  }

  /// Fake system calls: only the processes it is given exist, and every `signal` and `reveal` call
  /// is logged. Clones share all that, so a test keeps one while the app owns another. No test may
  /// use the real ones (but those on their own processes): the test pids are real pids on the dev
  /// machine, and a reveal opens Finder.
  #[derive(Debug, Default, Clone)]
  pub(crate) struct FakeSys(pub(crate) Rc<RefCell<FakeState>>);

  impl FakeSys {
    /// `Kill` through a fake with the processes `pids`, each started at the second of its pid.
    pub(crate) fn kill(pids: &[i32]) -> (Kill, Self) {
      let fake = Self::default();
      pids.iter().for_each(|&pid| fake.set(pid, Some((Some(pid as u64), None))));
      (Kill { sys: Box::new(fake.clone()), popup: None }, fake)
    }

    /// `pid` becomes `proc`, or exits with `None`.
    fn set(&self, pid: i32, proc: Option<FakeProc>) {
      let procs = &mut self.0.borrow_mut().procs;
      match proc {
        Some(proc) => procs.insert(pid, proc),
        None => procs.remove(&pid),
      };
    }

    /// `(pid, signal)` of every `signal` call, the checks with signal 0 too.
    pub(crate) fn calls(&self) -> Vec<(i32, i32)> {
      self.0.borrow().calls.clone()
    }
  }

  impl ProcSys for FakeSys {
    fn signal(&self, pid: i32, sig: i32) -> Result<(), i32> {
      let state = &mut *self.0.borrow_mut();
      state.calls.push((pid, sig));
      state.procs.get(&pid).map_or(Err(libc::ESRCH), |&(_, errno)| errno.map_or(Ok(()), Err))
    }

    fn identity(&self, pid: i32) -> Option<(u64, u64)> {
      Some((self.0.borrow().procs.get(&pid)?.0?, 0))
    }

    fn open_files(&self, pid: i32) -> Result<Vec<OpenFile>, i32> {
      self.0.borrow().files.get(&pid).cloned().unwrap_or(Err(libc::ESRCH))
    }

    fn args(&self, pid: i32) -> Option<String> {
      let state = &mut *self.0.borrow_mut();
      state.arg_reads += 1;
      state.args.get(&pid).cloned()
    }

    fn reveal(&self, path: &str) {
      self.0.borrow_mut().revealed.push(path.into());
    }

    fn copy(&self, text: &str) {
      self.0.borrow_mut().copied.push(text.into());
    }
  }

  fn code(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
  }

  fn key(c: char) -> KeyEvent {
    code(KeyCode::Char(c))
  }

  /// WindowServer sampled with `pid`, started at the second of its pid as in `FakeSys::kill`.
  fn window_server(pid: i32) -> ProcInfo {
    ProcInfo {
      pid,
      name: "WindowServer".into(),
      path: "/System/Library/PrivateFrameworks/SkyLight.framework/Resources/WindowServer".into(),
      app: None,
      user: "_windowserver".into(),
      cpu_pct: 0.0,
      cpu_time_ns: 0,
      mem_bytes: 0,
      cpu_power_w: None,
      gpu_power_w: 0.0,
      gpu_pct: 0.0,
      started: Some((pid as u64, 0)),
    }
  }

  /// The popup's error (`Ok` with the three buttons) and its selected button; `None` when closed.
  fn shown(kill: &Kill) -> Option<(Result<(), String>, usize)> {
    kill.popup.as_ref().map(|popup| (popup.state.clone().map(|_| ()), popup.selected))
  }

  #[test]
  fn k_on_a_process_that_cant_be_killed_shows_why() {
    let own = std::process::id() as i32;
    let sampled = Some((631, 0));
    // the pid, 631 at `k` (`None`: exited), its sampled start time, the error
    let cases = [
      (0, None, sampled, "Won't kill pid 0"),
      (-1, None, sampled, "Won't kill pid -1"),
      (1, None, sampled, "Won't kill launchd"),
      (own, None, sampled, "Won't kill macmon itself"),
      (631, Some((Some(631), Some(libc::EPERM))), sampled, "Not permitted"),
      (631, Some((Some(631), Some(libc::EINVAL))), sampled, "Invalid argument"),
      (631, None, sampled, "Already exited"),
      // a `ps` row: alive, but the process with its pid now may be another one
      (631, Some((Some(631), None)), None, "Not permitted"),
      // restarted since the sample, or a zombie
      (631, Some((Some(2000), None)), sampled, "Already exited"),
      (631, Some((None, None)), sampled, "Already exited"),
    ];
    for (pid, proc, started, error) in cases {
      let (mut kill, fake) = FakeSys::kill(&[1, own]);
      fake.set(631, proc);
      kill.open(&ProcInfo { started, ..window_server(pid) });
      // only OK: the keys of the other buttons do nothing, Enter closes
      for key in [key('t'), key('f'), key('c'), code(KeyCode::Right), code(KeyCode::Tab)] {
        kill.handle_key(key);
        assert_eq!(shown(&kill), Some((Err(error.into()), 0)), "{error}");
      }
      kill.handle_key(code(KeyCode::Enter));
      // refusals make no system call at all, the rest only checks
      let checked = if pid == 631 { vec![(631, 0)] } else { vec![] };
      assert_eq!((shown(&kill), fake.calls()), (None, checked), "{error}");
    }
  }

  #[test]
  fn keys_select_and_press_buttons_and_other_keys_do_nothing() {
    use KeyCode::{BackTab, Down, Enter, Esc, Left, Right, Tab};
    let chord = |c, modifiers| KeyEvent::new(KeyCode::Char(c), modifiers);
    let (term, force) = (vec![(631, libc::SIGTERM)], vec![(631, libc::SIGKILL)]);
    // the keys, the button selected after them (`None`: closed), the signals sent
    let cases = [
      (vec![code(Enter)], None, term.clone()),
      (vec![key('t')], None, term.clone()),
      (vec![key('f')], None, force.clone()),
      (vec![code(Right), code(Enter)], None, force.clone()),
      (vec![code(Tab), code(Tab), code(BackTab), code(Enter)], None, force),
      (vec![code(Right), code(Left), code(Enter)], None, term.clone()),
      // a shortcut presses its button whatever is selected
      (vec![code(Right), code(Right), key('t')], None, term),
      // no wrap around, Cancel, Esc and `q` only close
      (vec![code(Right); 4], Some(2), vec![]),
      (vec![code(Left), code(BackTab)], Some(0), vec![]),
      (vec![code(Right), code(Right), code(Enter)], None, vec![]),
      (vec![code(Right), code(Esc)], None, vec![]),
      (vec![key('q')], None, vec![]),
      (vec![code(Right), key('q')], None, vec![]),
      // other keys (Cancel has no letter) and the shortcuts with a modifier do nothing
      (vec![key('c'), key('C'), key('Q')], Some(0), vec![]),
      (vec![code(Right), code(Right), key('c')], Some(2), vec![]),
      (vec![key('y'), key('k'), key('n'), key('T'), code(Down)], Some(0), vec![]),
      (vec![chord('t', KeyModifiers::CONTROL), chord('f', KeyModifiers::ALT)], Some(0), vec![]),
      (vec![chord('q', KeyModifiers::CONTROL)], Some(0), vec![]),
      (vec![chord('t', KeyModifiers::SUPER)], Some(0), vec![]),
    ];
    for (keys, selected, sent) in cases {
      let (mut kill, fake) = FakeSys::kill(&[631]);
      kill.open(&window_server(631));
      keys.iter().for_each(|&key| kill.handle_key(key));
      assert_eq!(shown(&kill), selected.map(|i| (Ok(()), i)), "{keys:?}");
      assert_eq!(fake.calls(), [vec![(631, 0)], sent].concat(), "{keys:?}");
    }
  }

  #[test]
  fn a_signal_that_fails_shows_why_over_ok() {
    let failing = Some((Some(631), Some(libc::EINVAL)));
    let (esc, q) = (code(KeyCode::Esc), key('q'));
    // 631 at the key (`None`: exited), the key, the error shown, the signals sent, the key closing
    let cases = [
      (None, key('t'), "Already exited", vec![], esc),
      (Some((Some(2000), None)), key('t'), "Already exited", vec![], q),
      (Some((None, None)), key('f'), "Already exited", vec![], esc),
      (failing, code(KeyCode::Enter), "Invalid argument", vec![(631, libc::SIGTERM)], q),
    ];
    for (proc, press, error, sent, close) in cases {
      let (mut kill, fake) = FakeSys::kill(&[631]);
      kill.open(&window_server(631));
      fake.set(631, proc);
      // OK selected, the keys of the other buttons do nothing, Esc and `q` close
      for key in [press, key('t'), key('f'), key('c'), code(KeyCode::Right)] {
        kill.handle_key(key);
        assert_eq!(shown(&kill), Some((Err(error.into()), 0)), "{error}");
      }
      kill.handle_key(close);
      assert_eq!((shown(&kill), fake.calls()), (None, [vec![(631, 0)], sent].concat()), "{error}");
    }
  }

  /// `kill` drawn over a window `width` by `height`.
  fn render(kill: &mut Kill, width: u16, height: u16) -> Buffer {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|f| kill.render(f, f.area())).unwrap();
    term.backend().buffer().clone()
  }

  fn rows(buf: &Buffer) -> Vec<String> {
    let area = buf.area;
    (0..area.height).map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect()).collect()
  }

  /// The first cell of `text` in `rows`.
  fn find(rows: &[String], text: &str) -> (u16, u16) {
    let (y, row) = rows.iter().enumerate().find(|(_, row)| row.contains(text)).unwrap();
    (row[..row.find(text).unwrap()].chars().count() as u16, y as u16)
  }

  /// A mouse event `kind` on the first cell of `text` in the frame `buf` of `kill`.
  fn mouse_on(kill: &mut Kill, buf: &Buffer, kind: MouseEventKind, text: &str) {
    let (column, row) = find(&rows(buf), text);
    kill.handle_mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE });
  }

  #[test]
  fn a_click_on_a_button_presses_it_other_mouse_events_do_nothing() {
    let (left, right) =
      (MouseEventKind::Down(MouseButton::Left), MouseEventKind::Down(MouseButton::Right));
    let (mut kill, fake) = FakeSys::kill(&[631]);
    kill.open(&window_server(631));
    let buf = render(&mut kill, 80, 12);
    for (kind, text) in
      [(left, "WindowServer"), (right, "[ Force"), (MouseEventKind::ScrollDown, "[ Force")]
    {
      mouse_on(&mut kill, &buf, kind, text);
      assert_eq!(shown(&kill), Some((Ok(()), 0)), "{kind:?}");
    }
    mouse_on(&mut kill, &buf, left, "kill ]");
    assert_eq!((shown(&kill), fake.calls()), (None, vec![(631, 0), (631, libc::SIGKILL)]));

    // Cancel, and OK under an error, only close
    for (pid, button) in [(631, "[ Cancel ]"), (1, "[ OK ]")] {
      kill.open(&window_server(pid));
      let buf = render(&mut kill, 80, 12);
      mouse_on(&mut kill, &buf, left, button);
      assert_eq!(shown(&kill), None, "{button}");
    }
    assert_eq!(fake.calls(), [(631, 0), (631, libc::SIGKILL), (631, 0)]);
  }

  #[test]
  fn the_popup_draws_in_any_window() {
    let (mut kill, _) = FakeSys::kill(&[33928]);
    let teams = "Microsoft Teams WebView Helper (Renderer)";
    let path = format!("/Applications/{teams}.app/Contents/MacOS/{teams}");
    kill.open(&ProcInfo { name: teams.into(), path, user: "user".into(), ..window_server(33928) });
    for (width, height) in (0..70).flat_map(|w| (0..10).map(move |h| (w, h))) {
      render(&mut kill, width, height);
    }
    // the path cut from the start, the buttons centred
    let popup = [
      "╭─ Kill Microsoft Teams WebView Helper (Renderer)? ────────╮",
      "│                                                          │",
      "│  pid 33928 · user                                        │",
      "│  …tents/MacOS/Microsoft Teams WebView Helper (Renderer)  │",
      "│                                                          │",
      "│       [ Terminate ]   [ Force kill ]   [ Cancel ]        │",
      "│                                                          │",
      "╰──────────────────────────────────────────────────────────╯",
    ];
    let buf = render(&mut kill, 60, 8);
    let shown = rows(&buf);
    assert_eq!(shown, popup);
    // the selected button reversed plain text; the others with dim brackets, the letter of their
    // shortcut a key and the rest faint, Cancel (no shortcut) all faint; the path dim
    let style = |text| {
      let cell = &buf[find(&shown, text)];
      (cell.fg, cell.modifier)
    };
    let selected = (theme::TEXT, Modifier::REVERSED);
    let (bracket, key, label) = (
      (theme::DIM, Modifier::empty()),
      (theme::KEY, Modifier::empty()),
      (theme::TEXT, Modifier::DIM),
    );
    let terminate = ["[ Terminate", "Terminate", "erminate", "e ]", "]   [ Force"];
    assert_eq!(terminate.map(style), [selected; 5]);
    assert_eq!(
      ["[ Force", "Force", "orce", "l ]", "]   [ Cancel", "Cancel", "ancel", "el ]"].map(style),
      [bracket, key, label, label, bracket, label, label, label]
    );
    let (x, y) = find(&shown, "[ Cancel ]");
    assert!((x..x + 10).all(|x| buf[(x, y)].fg != theme::KEY), "a key in Cancel");
    assert_eq!(buf[find(&shown, "…tents")].fg, theme::DIM);

    // the name cut before `?`, without the blank rows when low
    let narrow = [
      "╭─ Kill Microsoft Teams WebView Helper (Rende…? ─╮",
      "│  pid 33928 · user                              │",
      "│  …S/Microsoft Teams WebView Helper (Renderer)  │",
      "│  [ Terminate ]   [ Force kill ]   [ Cancel ]   │",
    ];
    assert_eq!(rows(&render(&mut kill, 50, 6))[..4], narrow);

    // an error over OK
    kill.open(&window_server(1));
    let error = [
      "╭─ Kill WindowServer ────────────────────────────────────╮",
      "│                                                        │",
      "│  Won't kill launchd                                    │",
      "│  pid 1 · _windowserver                                 │",
      "│                                                        │",
      "│                         [ OK ]                         │",
      "│                                                        │",
      "╰────────────────────────────────────────────────────────╯",
    ];
    let buf = render(&mut kill, 58, 8);
    let shown = rows(&buf);
    assert_eq!(shown, error);
    for text in ["[ OK", "OK", "K ]"] {
      let cell = &buf[find(&shown, text)];
      assert_eq!((cell.fg, cell.modifier), selected, "{text}");
    }
  }

  /// A child of the test, killed and reaped when the test ends, however it ends.
  struct OwnChild(Child);

  impl Drop for OwnChild {
    fn drop(&mut self) {
      // after a `wait`, neither signals the pid again
      let _ = self.0.kill();
      let _ = self.0.wait();
    }
  }

  /// The only test with the real system calls, on a child of its own.
  #[test]
  fn t_terminates_a_real_child() {
    let mut child = OwnChild(Command::new("sleep").arg("30").spawn().unwrap());
    let pid = child.0.id() as i32;
    let info = procs::bsd_info(pid).unwrap();
    let mut kill = Kill { sys: Box::new(LibcSys), popup: None };
    let started = Some((info.pbi_start_tvsec, info.pbi_start_tvusec));
    kill.open(&ProcInfo { name: "sleep".into(), started, ..window_server(pid) });
    assert_eq!(shown(&kill), Some((Ok(()), 0)));
    kill.handle_key(key('t'));
    assert_eq!(shown(&kill), None);
    assert_eq!(child.0.wait().unwrap().signal(), Some(libc::SIGTERM));
  }
}
