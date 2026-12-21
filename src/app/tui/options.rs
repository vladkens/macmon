//! Options window (`o`): the settings of `v`, `r`, `-` / `+` and `p` and the columns of the
//! process list in one place, switched with the arrows and Space instead of a key each.

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Clear;

use super::App;
use super::boxes::{
  Titles, cells, draw_box, draw_divider, draw_scrollbar, hint, render_bottom_border, seconds,
};
use super::proc_view::{OPTIONAL, nav_code, scroll_offset, step};
use super::theme::{self, dim, faint, heading, text};
use crate::config::{ProcSort, RatioMode, ViewType};

/// Width of the window with its borders: the longest column row with a blank cell on both sides.
const WIDTH: u16 = 42;
/// Cells before the value of a setting or what a column shows, so they line up.
const NAME_WIDTH: usize = 13;

/// A row the cursor goes over: a setting or a column of the process list.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Row {
  View,
  Usage,
  Interval,
  Procs,
  Column(ProcSort),
}

const SETTINGS: [Row; 4] = [Row::View, Row::Usage, Row::Interval, Row::Procs];

/// The settings, then the columns.
fn rows() -> Vec<Row> {
  SETTINGS.into_iter().chain(OPTIONAL.iter().map(|&c| Row::Column(c))).collect()
}

/// A line of the window: row `i` of `rows()`, the divider over the columns or a blank line.
#[derive(Clone, Copy, PartialEq)]
enum Item {
  Row(usize),
  Divider,
  Blank,
}

/// The lines of the window: the settings, the `columns` divider, the columns; with `gaps` a blank
/// line on both sides of each section.
fn items(gaps: bool) -> Vec<Item> {
  let gap = gaps.then_some(Item::Blank);
  let settings = (0..SETTINGS.len()).map(Item::Row);
  let columns = (SETTINGS.len()..rows().len()).map(Item::Row);
  let items = gap.into_iter().chain(settings).chain(gap).chain([Item::Divider]).chain(gap);
  items.chain(columns).chain(gap).collect()
}

/// State of the open window.
#[derive(Debug, Default)]
pub(super) struct Options {
  /// Row of the cursor in `rows()`.
  at: usize,
  /// First line on screen.
  offset: usize,
  /// Lines on screen at the last render, the PgUp / PgDn step.
  page: usize,
  /// The window at the last render, borders included, and its rows on screen, for the mouse.
  rect: Rect,
  targets: Vec<(Rect, usize)>,
}

impl App {
  /// A key while the options window is open: `↑` `↓` (`k` `j`) move the cursor around, `g` `G`
  /// (Home, End) to the first or last row, Space, Enter and `→` (`l`) change the row to its next
  /// value, `←` (`h`) to the previous one, Esc and `o` close the window (`App` turns `q` into
  /// Esc); others do nothing.
  pub(super) fn options_key(&mut self, code: KeyCode) {
    let Some(options) = &mut self.options else { return };
    let code = match code {
      KeyCode::Char('h') => KeyCode::Left,
      KeyCode::Char('l') => KeyCode::Right,
      code => nav_code(code, false),
    };

    let rows = rows();
    if let Some(at) = step(code, options.at, options.page.max(1), rows.len()) {
      options.at = at;
      return;
    }

    let row = rows[options.at];
    match code {
      KeyCode::Char(' ') | KeyCode::Enter | KeyCode::Right => self.change_option(row, true),
      KeyCode::Left => self.change_option(row, false),
      KeyCode::Esc | KeyCode::Char('o') => self.options = None,
      _ => {}
    }
  }

  /// A left click on a row moves the cursor there and changes it as Space does; outside the
  /// window it closes the window. Other mouse events do nothing.
  pub(super) fn options_mouse(&mut self, mouse: MouseEvent) {
    let Some(options) = &mut self.options else { return };
    if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
      return;
    }

    let at = Position::new(mouse.column, mouse.row);
    if let Some(&(_, row)) = options.targets.iter().find(|(r, _)| r.contains(at)) {
      options.at = row;
      self.change_option(rows()[row], true);
    } else if !options.rect.contains(at) {
      self.options = None;
    }
  }

  /// Changes `row` to its next value (`up`) or the previous one and saves it, as its key does: a
  /// setting with two values switches either way, the interval steps as `-` `+` and stops at its
  /// ends.
  fn change_option(&mut self, row: Row, up: bool) {
    match row {
      Row::View => self.cfg.toggle_view_type(),
      Row::Usage => self.cfg.toggle_ratio_mode(),
      Row::Interval if up => self.cfg.inc_interval(),
      Row::Interval => self.cfg.dec_interval(),
      // as `p`: a window too small for the list keeps it hidden whatever the setting says
      Row::Procs if self.procs_fit => self.cfg.toggle_procs(),
      Row::Procs => {}
      Row::Column(column) => self.update_proc_view(|view| view.toggle_column(column)),
    }
  }

  /// Row `row` of the window: a setting with its values, the one in use bold and the other faint
  /// (`graph / gauge`), or a column with what it shows, checked and bold while it is shown. The
  /// row of the cursor has no faint text, which reads badly in the selection bar.
  fn option_line(&self, row: Row, selected: bool) -> Line<'static> {
    let quiet = |s: String| if selected { text(s) } else { faint(s) };
    let pair = |a: &'static str, b: &'static str, first: bool| {
      let value = |s: &'static str, on: bool| if on { heading(s) } else { quiet(s.into()) };
      vec![value(a, first), dim(" / "), value(b, !first)]
    };
    let setting = |name: &str, value: Vec<Span<'static>>| {
      let mut spans = vec![text(format!("  {name:<0$}", NAME_WIDTH - 2))];
      spans.extend(value);
      Line::from(spans)
    };

    let cfg = &self.cfg;
    match row {
      Row::View => setting("view", pair("graph", "gauge", cfg.view_type == ViewType::Graph)),
      Row::Usage => {
        let scaled = cfg.ratio_mode == RatioMode::Scaled;
        setting("usage", pair("by frequency", "busy time", scaled))
      }
      Row::Interval => setting("interval", vec![heading(seconds(cfg.interval()))]),
      Row::Procs if self.procs_fit => setting("processes", pair("shown", "hidden", cfg.show_procs)),
      Row::Procs => setting("processes", vec![quiet("window too small".into())]),
      Row::Column(column) => {
        let shown = self.proc_view.columns.contains(&column);
        let mark = if shown { "✓" } else { " " };
        let name = format!("  {mark} {:<1$}", column.header(), NAME_WIDTH - 4);
        match shown {
          true => Line::from(vec![heading(name), text(column.about())]),
          false => Line::from(quiet(name + column.about())),
        }
      }
    }
  }

  /// Draws the open window centered over `area`, with blank lines around the sections when they
  /// fit; a lower window scrolls with the cursor. The bottom border says how to change the row of
  /// the cursor. Keeps the window and its rows for the mouse.
  pub(super) fn render_options(&mut self, f: &mut Frame, area: Rect) {
    let Some(at) = self.options.as_ref().map(|o| o.at) else { return };
    let rows = rows();
    let lines: Vec<Line> =
      rows.iter().enumerate().map(|(i, &row)| self.option_line(row, i == at)).collect();
    let items = items(area.height >= cells(items(true).len() + 2));
    let rect = area.centered(Constraint::Length(WIDTH), Constraint::Length(cells(items.len() + 2)));
    let Some(options) = self.options.as_mut().filter(|_| !rect.is_empty()) else { return };

    f.render_widget(Clear, rect);
    let list = draw_box(f, rect, Titles::new(heading("options")));
    let change = match rows[at] {
      Row::Interval => hint("← →", "change"),
      Row::Column(_) => hint("space", "show / hide"),
      _ => hint("space", "change"),
    };

    render_bottom_border(f, rect, vec![change, hint("esc", "close")], |_| vec![]);

    let cursor = items.iter().position(|&item| item == Item::Row(at));
    options.page = usize::from(list.height);
    options.offset = scroll_offset(options.offset, cursor, options.page, items.len());
    (options.rect, options.targets) = (rect, vec![]);
    for (y, &item) in (list.y..list.bottom()).zip(items.iter().skip(options.offset)) {
      let line = Rect { y, height: 1, ..list };
      match item {
        Item::Row(i) => {
          f.render_widget(lines[i].clone(), line);
          if i == at {
            f.buffer_mut().set_style(line, theme::SELECTED);
          }

          options.targets.push((line, i));
        }
        Item::Divider => draw_divider(f, rect, y, Titles::new(heading("columns"))),
        Item::Blank => {}
      }
    }

    draw_scrollbar(f, rect, list, items.len(), options.offset);
  }
}

#[cfg(test)]
mod tests {
  use std::sync::RwLock;

  use ratatui::buffer::Buffer;
  use ratatui::crossterm::event::{KeyCode, MouseButton, MouseEventKind};
  use ratatui::style::Modifier;

  use super::WIDTH;
  use crate::config::{ProcSort, TempConfig, ViewType};
  use crate::tui::tests::{
    PROC_Y, click, key, mouse, press, render_buffer, render_to_string, row, saving_app, test_app,
    varied_procs, with_procs, x_of,
  };
  use crate::tui::{App, Event};

  /// The options window in a `width` x `height` frame of `app`: its column and top row on screen
  /// and its rows, borders included.
  fn window(app: &mut App, width: u16, height: u16) -> (Buffer, u16, u16, Vec<String>) {
    let buf = render_buffer(app, width, height);
    let top = (0..height).find(|&y| row(&buf, y).contains("╭─ options ─")).expect("no window");
    let x = x_of(&row(&buf, top), "╭─ options");
    let line = |y| (x..x + WIDTH).map(|x| buf[(x, y)].symbol()).collect::<String>();
    let bottom = (top..height).find(|&y| buf[(x, y)].symbol() == "╰").unwrap();
    let rows = (top..=bottom).map(line).collect();
    (buf, x, top, rows)
  }

  /// The window of the default settings with the process list shown and the cursor on the first
  /// row.
  const DEFAULT: [&str; 20] = [
    "╭─ options ──────────────────────────────╮",
    "│                                        │",
    "│  view       graph / gauge              │",
    "│  usage      by frequency / busy time   │",
    "│  interval   1s                         │",
    "│  processes  shown / hidden             │",
    "│                                        │",
    "├─ columns ──────────────────────────────┤",
    "│                                        │",
    "│    APP      app the process belongs to │",
    "│  ✓ USER     owner of the process       │",
    "│  ✓ TIME     CPU time since it started  │",
    "│  ✓ CPU%     100% is one busy core      │",
    "│  ✓ MEM      memory in use              │",
    "│  ✓ GPU%     share of GPU time          │",
    "│  ✓ POWER    CPU power + GPU share      │",
    "│  ✓ DISK     disk read + write          │",
    "│  ✓ NET      network in + out           │",
    "│                                        │",
    "╰───────────── space change | esc close ─╯",
  ];

  #[test]
  fn o_opens_the_options_over_the_main_screen_and_esc_q_o_close_them() {
    let file = TempConfig::new("o_opens_the_options_over_the_main_screen");
    let mut app = with_procs(saving_app(&file), varied_procs());
    let screen = render_to_string(&mut app, 80, 24);
    for close in [KeyCode::Esc, KeyCode::Char('q'), KeyCode::Char('o')] {
      assert!(app.handle_key(key('o')).is_continue());
      assert_eq!(window(&mut app, 80, 24).3, DEFAULT);
      assert!(press(&mut app, close).is_continue() && app.options.is_none(), "{close:?}");
      assert_eq!(render_to_string(&mut app, 80, 24), screen);
    }

    // it takes every key: no sort, filter, help, Mac page or process overlay
    assert!(app.handle_key(key('o')).is_continue() && press(&mut app, KeyCode::Down).is_continue());
    for c in ['s', '/', '?', 'm', 'i', 'k', 'v', 'p', 'x'] {
      assert!(app.handle_key(key(c)).is_continue(), "{c}");
    }

    assert_eq!((app.cfg.proc_sort, app.proc_view.typing()), (ProcSort::Cpu, false));
    assert!(!app.help && !app.system && app.info.is_none() && !app.kill.is_open());
    assert!(!file.path().exists(), "nothing saved");

    // with the list hidden too, where it takes the mouse while it is open
    assert!(press(&mut app, KeyCode::Esc).is_continue() && app.handle_key(key('p')).is_continue());
    render_buffer(&mut app, 80, 24);
    assert!(!app.wants_mouse() && app.handle_key(key('o')).is_continue());
    assert!(window(&mut app, 80, 24).3[5].contains("processes  shown / hidden"));
    assert!(app.wants_mouse());

    // not on the Mac page
    assert!(press(&mut app, KeyCode::Esc).is_continue() && app.handle_key(key('m')).is_continue());
    assert!(app.handle_key(key('o')).is_continue() && app.options.is_none());
  }

  #[test]
  fn the_cursor_wraps_around_and_g_goes_to_the_first_or_last_row() {
    let mut app = with_procs(test_app(), varied_procs());
    assert!(app.handle_key(key('o')).is_continue());
    let at = |app: &App| app.options.as_ref().unwrap().at;
    let moves = [
      (KeyCode::Up, 12),
      (KeyCode::Down, 0),
      (KeyCode::Char('k'), 12),
      (KeyCode::Char('j'), 0),
      (KeyCode::Char('G'), 12),
      (KeyCode::Char('g'), 0),
      (KeyCode::End, 12),
      (KeyCode::Home, 0),
    ];
    for (code, row) in moves {
      assert!(press(&mut app, code).is_continue());
      assert_eq!(at(&app), row, "{code:?}");
    }

    // the selection bar on the row of the cursor, across the window
    let (buf, x, top, rows) = window(&mut app, 80, 24);
    let reversed =
      |y: u16| (x + 1..x + WIDTH - 1).all(|x| buf[(x, y)].modifier.contains(Modifier::REVERSED));
    assert!(rows[2].contains("view") && reversed(top + 2) && !reversed(top + 3));
  }

  #[test]
  fn each_setting_changes_with_space_or_the_arrows_and_is_saved() {
    let file = TempConfig::new("each_setting_changes_with_space_or_the_arrows");
    let mut app = with_procs(saving_app(&file), varied_procs());
    let line = |app: &mut App, i: usize| window(app, 80, 24).3[i].clone();
    assert!(app.handle_key(key('o')).is_continue());

    // view: Space and Enter, the value in use bold and the other faint off the cursor
    assert!(press(&mut app, KeyCode::Char(' ')).is_continue());
    assert_eq!(
      (app.cfg.view_type, file.saved()["view_type"].clone()),
      (ViewType::Gauge, "Gauge".into())
    );
    assert!(press(&mut app, KeyCode::Down).is_continue());
    let (buf, x, top, rows) = window(&mut app, 80, 24);
    let style = |word| buf[(x + x_of(&rows[2], word), top + 2)].modifier;
    assert_eq!((style("gauge"), style("graph")), (Modifier::BOLD, Modifier::DIM));
    assert!(
      press(&mut app, KeyCode::Up).is_continue() && press(&mut app, KeyCode::Enter).is_continue()
    );
    assert_eq!(file.saved()["view_type"], "Sparkline");

    // usage: the arrows and `h` / `l` switch a setting of two values either way
    assert!(app.handle_key(key('j')).is_continue());
    for (code, mode) in
      [(KeyCode::Right, "Active"), (KeyCode::Char('h'), "Scaled"), (KeyCode::Left, "Active")]
    {
      assert!(press(&mut app, code).is_continue());
      assert_eq!(file.saved()["ratio_mode"], mode, "{code:?}");
    }
    assert!(line(&mut app, 3).contains("usage      by frequency / busy time"));

    // interval: the steps of `-` `+` shown in seconds, as on the bottom border; Space as `→`; it
    // stops at its ends
    assert!(app.handle_key(key('j')).is_continue());
    let steps = [
      (KeyCode::Right, 2000),
      (KeyCode::Char('l'), 5000),
      (KeyCode::Char(' '), 10000),
      (KeyCode::Left, 5000),
      (KeyCode::Char('h'), 2000),
      (KeyCode::Char('h'), 1000),
      (KeyCode::Char('h'), 500),
      (KeyCode::Char('h'), 250),
    ];
    for (code, msec) in steps {
      assert!(press(&mut app, code).is_continue());
      assert_eq!(
        (app.cfg.interval(), file.saved()["interval"].clone()),
        (msec, msec.into()),
        "{code:?}"
      );
    }

    assert!(line(&mut app, 4).contains("interval   0.25s"));
    assert!(line(&mut app, 19).contains("─ ← → change | esc close ─╯"));
    for _ in 0..10 {
      assert!(press(&mut app, KeyCode::Left).is_continue());
    }

    assert!(line(&mut app, 4).contains("interval   0.1s"));
    for _ in 0..50 {
      assert!(press(&mut app, KeyCode::Right).is_continue());
    }

    assert!(line(&mut app, 4).contains("interval   10s"));

    // processes: the list goes, the window stays
    assert!(
      app.handle_key(key('j')).is_continue() && press(&mut app, KeyCode::Char(' ')).is_continue()
    );
    assert_eq!(file.saved()["show_procs"], false);
    let (buf, ..) = window(&mut app, 80, 24);
    assert!(!app.procs_visible() && row(&buf, 23).ends_with("? | -/+ 10s ─╯"));
    assert!(press(&mut app, KeyCode::Char(' ')).is_continue());
    assert_eq!(file.saved()["show_procs"], true);

    // as `p`, a window too small for the list keeps it hidden, so the row changes nothing
    let rows = window(&mut app, 100, 12).3;
    assert!(rows.iter().any(|row| row.contains("processes  window too small")), "{rows:#?}");
    assert!(press(&mut app, KeyCode::Char(' ')).is_continue() && app.cfg.show_procs);
  }

  #[test]
  fn columns_show_and_hide_with_space_or_a_click_and_are_saved() {
    let file = TempConfig::new("columns_show_and_hide_with_space_or_a_click");
    let mut app = with_procs(saving_app(&file), varied_procs());
    let header = |app: &mut App| row(&render_buffer(app, 200, 50), PROC_Y + 1);
    assert!(!header(&mut app).contains("APP"), "off until it is shown");

    // APP is the first column: shown at once, checked and bold
    assert!(app.handle_key(key('o')).is_continue());
    for _ in 0..4 {
      assert!(app.handle_key(key('j')).is_continue());
    }

    assert!(window(&mut app, 80, 24).3[19].contains("─ space show / hide | esc close ─╯"));
    assert!(press(&mut app, KeyCode::Char(' ')).is_continue());
    assert!(app.proc_view.columns.contains(&ProcSort::App));
    let (buf, x, top, rows) = window(&mut app, 80, 24);
    assert!(rows[9].starts_with("│  ✓ APP      app"), "{}", rows[9]);
    assert_eq!(buf[(x + 5, top + 9)].modifier, Modifier::BOLD | Modifier::REVERSED);

    // a click on a row moves the cursor there and changes it as Space does: USER goes
    click(&mut app, x + 20, top + 10);
    assert_eq!(app.options.as_ref().unwrap().at, 5);
    assert!(!app.proc_view.columns.contains(&ProcSort::User));
    let saved = serde_json::json!(["App", "Time", "Cpu", "Mem", "Gpu", "Power", "Disk", "Net"]);
    assert_eq!(file.saved()["proc_columns"], saved);

    // hiding the sorted column sorts by CPU, as it always did
    app.proc_view.sort = ProcSort::Mem;
    let (_, x, top, _) = window(&mut app, 80, 24);
    click(&mut app, x + 20, top + 13);
    assert_eq!(
      (app.proc_view.sort, file.saved()["proc_sort"].clone()),
      (ProcSort::Cpu, "Cpu".into())
    );

    // a click on the border or a blank line does nothing, the wheel neither; outside it closes,
    // and the list under it doesn't get it
    for (x, y) in [(x, top + 9), (x + 20, top + 1), (x + 20, top + 7)] {
      click(&mut app, x, y);
    }

    app.handle_mouse(mouse(MouseEventKind::ScrollDown, x + 20, top + 12));
    assert_eq!(
      file.saved()["proc_columns"],
      serde_json::json!(["App", "Time", "Cpu", "Gpu", "Power", "Disk", "Net"])
    );
    assert!(app.options.is_some());
    click(&mut app, 2, 20);
    assert!(app.options.is_none() && app.proc_view.selected_pid().is_none());
  }

  #[test]
  fn a_click_reaches_the_sampler_as_a_key_does() {
    let msec = RwLock::new(1000);
    let mut app = with_procs(test_app(), varied_procs());
    assert!(app.handle_event(Event::Key(key('o')), &msec).is_continue());
    let (_, x, top, rows) = window(&mut app, 80, 24);
    assert!(rows[4].contains("interval"));
    let down = mouse(MouseEventKind::Down(MouseButton::Left), x + 20, top + 4);
    assert!(app.handle_event(Event::Mouse(down), &msec).is_continue());
    assert_eq!(*msec.read().unwrap(), 2000);
  }

  #[test]
  fn the_window_fits_66x20_and_80x24_and_scrolls_with_the_cursor_in_a_lower_one() {
    // whole, with the list shown or hidden
    for (width, height) in [(66, 20), (80, 24)] {
      for list in [true, false] {
        let mut app = with_procs(test_app(), varied_procs());
        if !list {
          assert!(app.handle_key(key('p')).is_continue());
        }

        assert!(app.handle_key(key('o')).is_continue());
        let rows = window(&mut app, width, height).3;
        assert_eq!(rows, DEFAULT, "{width}x{height}, list {list}");
      }
    }

    // without the blank lines in a window 14 rows high, then a scrollbar on the right border
    let mut app = with_procs(test_app(), varied_procs());
    assert!(app.handle_key(key('o')).is_continue());
    let rows = window(&mut app, 80, 14).3;
    assert_eq!(rows.len(), 14);
    assert!(
      rows[1].contains("view") && rows[5].starts_with("├─ columns") && rows[12].contains("POWER")
    );
    let rows = window(&mut app, 100, 10).3;
    assert_eq!(rows.len(), 10);
    assert!(
      rows[1].contains("view") && rows[1].ends_with('↑') && rows[8].ends_with('↓'),
      "{rows:#?}"
    );

    // the last row in view at `G`, the first at `g`
    assert!(app.handle_key(key('G')).is_continue());
    let rows = window(&mut app, 100, 10).3;
    assert!(rows[8].contains("NET") && !rows.iter().any(|row| row.contains("view")), "{rows:#?}");
    assert!(app.handle_key(key('g')).is_continue());
    assert!(window(&mut app, 100, 10).3[1].contains("view"));

    // any window, even without rows or columns
    for (width, height) in [(0, 0), (5, 0), (0, 5), (1, 1), (3, 2), (20, 3), (80, 1)] {
      render_buffer(&mut app, width, height); // must not panic
    }
  }
}
