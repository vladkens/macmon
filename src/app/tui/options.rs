//! Options page (`o`): the settings of `v`, `r`, `-` / `+` and `p` and the columns of the process
//! list, in place of the list under the live metrics box, as htop's setup under its meters.

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Margin, Position, Rect};
use ratatui::text::{Line, Span};

use super::App;
use super::boxes::{
  Titles, cells, cut_spans, draw_box, draw_scrollbar, hint, render_bottom_border, seconds,
};
use super::proc_view::{OPTIONAL, nav_code, scroll_offset, step};
use super::theme::{self, faint, heading, text};
use crate::config::{ProcSort, RatioMode, ViewType};

/// Cells of a setting's name, of its longest value (`by frequency`), and of a column's check mark
/// and name.
const NAME_WIDTH: usize = 11;
const VALUE_WIDTH: usize = 12;
const COLUMN_WIDTH: usize = 9;
/// What `processes` reads when the window has no room for the list, and a shown column the list
/// has no room for, in yellow: a bigger window shows them.
const NO_ROOM: &str = "no room";
const NO_FIT: &str = "needs a wider window";
/// Blank cells between the settings and the columns, at most.
const GAP: u16 = 8;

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

/// Rows in each block: the settings, then the columns.
const LENS: [usize; 2] = [SETTINGS.len(), OPTIONAL.len()];

/// The block of row `i` of `rows()` (0 the settings, 1 the columns) and its line in the block.
fn line_of(i: usize) -> (usize, usize) {
  i.checked_sub(SETTINGS.len()).map_or((0, i), |line| (1, line))
}

/// Row of `rows()` at `line` of `block`, as `line_of` gives them.
fn row_of(block: usize, line: usize) -> usize {
  block * SETTINGS.len() + line
}

/// State of the open page.
#[derive(Debug, Default)]
pub(super) struct Options {
  /// Row of the cursor in `rows()`, and its line in each block when it was last there, for Tab.
  at: usize,
  last: [usize; 2],
  /// First row of each block on screen, on a page too low for all of them: each scrolls alone.
  offsets: [usize; 2],
  /// The page at the last render, borders included, and its rows on screen, for the mouse.
  rect: Rect,
  targets: Vec<(Rect, usize)>,
}

impl App {
  /// A key while the options page is open: `↑` `↓` move in the block of the cursor, Tab to where it
  /// was in the other, `←` `→` change the row and stop at the ends, Space and Enter go round, the
  /// keys of the settings work as on the main screen, Esc and `o` go back.
  pub(super) fn options_key(&mut self, code: KeyCode) {
    let Some(options) = &mut self.options else { return };
    let code = match code {
      KeyCode::Char('h') => KeyCode::Left,
      KeyCode::Char('l') => KeyCode::Right,
      code => nav_code(code, false),
    };

    let (block, line) = line_of(options.at);
    if let KeyCode::Tab | KeyCode::BackTab = code {
      options.last[block] = line;
      options.at = row_of(1 - block, options.last[1 - block]);
      return;
    }

    if let Some(line) = step(code, line, LENS[block], LENS[block]) {
      options.at = row_of(block, line);
      return;
    }

    let row = rows()[options.at];
    match code {
      KeyCode::Char(' ') | KeyCode::Enter => self.change_option(row, None),
      KeyCode::Right => self.change_option(row, Some(true)),
      KeyCode::Left => self.change_option(row, Some(false)),
      KeyCode::Char('v') => self.change_option(Row::View, None),
      KeyCode::Char('r') => self.change_option(Row::Usage, None),
      KeyCode::Char('+' | '=') => self.change_option(Row::Interval, Some(true)),
      KeyCode::Char('-') => self.change_option(Row::Interval, Some(false)),
      KeyCode::Char('p') => self.go_to_procs(),
      KeyCode::Char('m') => (self.options, self.system) = (None, true),
      KeyCode::Char('?') => self.help = true,
      KeyCode::Esc | KeyCode::Char('o') => self.options = None,
      _ => {}
    }
  }

  /// A left click on a row moves the cursor there and changes it as Space does; outside the page,
  /// on the metrics box, it goes back. Other mouse events do nothing.
  pub(super) fn options_mouse(&mut self, mouse: MouseEvent) {
    let Some(options) = &mut self.options else { return };
    if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
      return;
    }

    let at = Position::new(mouse.column, mouse.row);
    if let Some(&(_, row)) = options.targets.iter().find(|(r, _)| r.contains(at)) {
      let (block, line) = line_of(options.at);
      options.last[block] = line;
      options.at = row;
      self.change_option(rows()[row], None);
    } else if !options.rect.contains(at) {
      self.options = None;
    }
  }

  /// Changes `row` and saves it, as its key does: a setting of two values and a column switch, the
  /// interval steps up or down (`up`) and stops at its ends, or without `up` goes round.
  fn change_option(&mut self, row: Row, up: Option<bool>) {
    match row {
      Row::View => self.cfg.toggle_view_type(),
      Row::Usage => self.cfg.toggle_ratio_mode(),
      Row::Interval => match up {
        Some(true) => self.cfg.inc_interval(),
        Some(false) => self.cfg.dec_interval(),
        None => self.cfg.cycle_interval(),
      },
      // as `p`: a window too small for the list keeps it hidden whatever the setting says
      Row::Procs if self.procs_fit => self.cfg.toggle_procs(),
      Row::Procs => {}
      Row::Column(column) => self.update_proc_view(|view| view.toggle_column(column)),
    }
  }

  /// Row `row` of the page on a screen `width` cells wide: a setting's name faint and its value, or
  /// a column checked and plain while shown, faint while hidden, with what it shows faint, or
  /// `NO_FIT` when the list has no room for it. The row of the cursor has no faint text, which
  /// reads badly in the selection bar.
  fn option_line(&self, row: Row, selected: bool, width: u16) -> Line<'static> {
    let quiet = |s: &str| if selected { text(s.to_string()) } else { faint(s.to_string()) };
    let setting = |name: &str, value: &str| {
      Line::from(vec![quiet(&format!("{name:<NAME_WIDTH$}")), text(value.to_string())])
    };
    let pick = |first: bool, a: &'static str, b: &'static str| if first { a } else { b };

    let cfg = &self.cfg;
    match row {
      Row::View => setting("view", pick(cfg.view_type == ViewType::Graph, "graph", "gauge")),
      Row::Usage => {
        setting("usage", pick(cfg.ratio_mode == RatioMode::Scaled, "by frequency", "busy time"))
      }
      Row::Interval => setting("interval", &seconds(cfg.interval())),
      Row::Procs if !self.procs_fit => {
        Line::from(vec![quiet(&format!("{:<NAME_WIDTH$}", "processes")), theme::caution(NO_ROOM)])
      }
      Row::Procs => setting("processes", pick(cfg.show_procs, "shown", "hidden")),
      Row::Column(column) => {
        let shown = self.proc_view.columns.contains(&column);
        let name = format!("{} {:<2$}", pick(shown, "✓", " "), column.header(), COLUMN_WIDTH - 2);
        match shown {
          false => Line::from(quiet(&(name + column.about()))),
          true if self.proc_view.fits(width, column) => {
            Line::from(vec![text(name), quiet(column.about())])
          }
          true => Line::from(vec![text(name), theme::caution(NO_FIT)]),
        }
      }
    }
  }

  /// The key hints of the page with the cursor on `row`: what the arrows turn it into, the way to
  /// the other block, then the way back.
  fn options_hints(&self, row: Row) -> Vec<Vec<Span<'static>>> {
    let pick = |first: bool, a: &'static str, b: &'static str| if first { a } else { b };
    let cfg = &self.cfg;
    let change = match row {
      Row::View => Some(pick(cfg.view_type == ViewType::Graph, "gauge", "graph")),
      Row::Usage => Some(pick(cfg.ratio_mode == RatioMode::Scaled, "busy time", "by frequency")),
      Row::Interval => Some("change"),
      Row::Procs if !self.procs_fit => None,
      Row::Procs => Some(pick(cfg.show_procs, "hide", "show")),
      Row::Column(column) => Some(pick(self.proc_view.columns.contains(&column), "hide", "show")),
    };

    let change = change.map(|value| hint("← →", value)).into_iter().collect();
    let other = hint("tab", pick(matches!(row, Row::Column(_)), "settings", "columns"));

    [change, vec![other, hint("esc", "back"), hint("?", "")]].concat()
  }

  /// Draws the options page over `page`, the place of the process list: the settings on the left
  /// and the columns on the right under their headings, side by side and centered, the odd blank
  /// line below; on a page too low for them each block scrolls alone with the cursor. The bottom
  /// border says what Space does on the row and how to go back. Keeps the page and its rows for
  /// the mouse.
  pub(super) fn render_options(&mut self, f: &mut Frame, page: Rect) {
    let Some(at) = self.options.as_ref().map(|o| o.at) else { return };
    if page.is_empty() {
      return; // a window resized to zero rows or columns
    }

    let rows = rows();
    let lines: Vec<Line> =
      rows.iter().enumerate().map(|(i, &row)| self.option_line(row, i == at, page.width)).collect();
    let inner = draw_box(f, page, Titles::new(heading("options")));
    render_bottom_border(f, page, self.options_hints(rows[at]), |_| vec![]);

    // each block as wide as its longest text and a blank cell on both sides for the bar, so a
    // change never moves a row; a heading above each
    let (about, len) =
      (OPTIONAL.iter().map(|c| c.about().len()).max().unwrap_or(0), OPTIONAL.len());
    let (left, right) = (cells(NAME_WIDTH + VALUE_WIDTH + 2), cells(COLUMN_WIDTH + about + 2));
    let gap = GAP.min(inner.width.saturating_sub(left + right + 2));
    let x = inner.x + inner.width.saturating_sub(left + gap + right) / 2;
    // no headings on a page too low for them and the settings
    let head = u16::from(inner.height > cells(SETTINGS.len()));
    let y = inner.y + inner.height.saturating_sub(cells(len) + head) / 2;
    let blocks = [(x, left, "settings", SETTINGS.len()), (x + left + gap, right, "columns", len)];
    let body = Rect { y: y + head, height: inner.bottom().saturating_sub(y + head), ..inner };

    let Some(options) = self.options.as_mut() else { return };
    (options.rect, options.targets) = (page, vec![]);
    for (block, &(x, width, title, len)) in blocks.iter().enumerate() {
      let cursor = Some(line_of(at)).filter(|&(b, _)| b == block).map(|(_, line)| line);
      // a block without the cursor keeps its place
      let offset = scroll_offset(options.offsets[block], cursor, body.height.into(), len);

      options.offsets[block] = offset;
      let title_rect = Rect::new(x + 1, y, width.saturating_sub(2), head).intersection(inner);
      f.render_widget(Line::from(heading(title)), title_rect);
      if block == 1 {
        draw_scrollbar(f, page, body, len, offset);
      }

      for (i, line) in lines.iter().enumerate().filter(|&(i, _)| line_of(i).0 == block) {
        let Some(dy) = line_of(i).1.checked_sub(offset) else { continue };
        let bar = Rect::new(x, body.y + cells(dy), width, 1).intersection(body);
        let cell = bar.inner(Margin::new(1, 0));
        f.render_widget(Line::from(cut_spans(line.spans.clone(), cell.width.into())), cell);
        if i == at {
          f.buffer_mut().set_style(bar, theme::SELECTED);
        }

        options.targets.push((bar, i));
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::RwLock;

  use ratatui::buffer::Buffer;
  use ratatui::crossterm::event::{KeyCode, MouseButton, MouseEventKind};
  use ratatui::style::{Color, Modifier};

  use crate::config::{ProcSort, TempConfig, ViewType};
  use crate::tui::tests::{
    click, key, mouse, press, render_buffer, render_to_string, row, saving_app, test_app,
    varied_procs, with_procs, x_of,
  };
  use crate::tui::{App, Event};

  /// The options page in a `width` x `height` frame of `app`: the frame and the rows of the page,
  /// from its top border to the bottom of the frame.
  fn page(app: &mut App, width: u16, height: u16) -> (Buffer, u16, Vec<String>) {
    let buf = render_buffer(app, width, height);
    let top = (0..height).find(|&y| row(&buf, y).starts_with("╭─ options ─")).expect("no page");
    let rows = (top..height).map(|y| row(&buf, y)).collect();
    (buf, top, rows)
  }

  /// The page at 80x24 with the default settings and the list shown, the cursor on `view`: in
  /// place of the list, under the 10 rows of the metrics box.
  const DEFAULT: [&str; 14] = [
    "╭─ options ────────────────────────────────────────────────────────────────────╮",
    "│                                                                              │",
    "│       settings                         columns                               │",
    "│       view       graph                   APP    app it belongs to            │",
    "│       usage      by frequency          ✓ USER   owner of the process         │",
    "│       interval   1s                    ✓ TIME   CPU time since start         │",
    "│       processes  shown                 ✓ CPU%   100% is one busy core        │",
    "│                                        ✓ MEM    memory in use                │",
    "│                                        ✓ GPU%   share of GPU time            │",
    "│                                        ✓ POWER  CPU power + GPU share        │",
    "│                                        ✓ DISK   needs a wider window         │",
    "│                                        ✓ NET    needs a wider window         │",
    "│                                                                              │",
    "╰───────────────────────────────────── ← → gauge | tab columns | esc back | ? ─╯",
  ];

  #[test]
  fn o_opens_the_page_in_place_of_the_list_and_esc_q_o_go_back() {
    let file = TempConfig::new("o_opens_the_page_in_place_of_the_list");
    let mut app = with_procs(saving_app(&file), varied_procs());
    let screen = render_to_string(&mut app, 80, 24);
    let buf = render_buffer(&mut app, 80, 24);
    let metrics: Vec<String> = (0..10).map(|y| row(&buf, y)).collect();

    for close in [KeyCode::Esc, KeyCode::Char('q'), KeyCode::Char('o')] {
      assert!(app.handle_key(key('o')).is_continue());
      let (buf, top, rows) = page(&mut app, 80, 24);
      assert_eq!((top, rows), (10, DEFAULT.map(String::from).to_vec()));
      let above: Vec<String> = (0..10).map(|y| row(&buf, y)).collect();
      assert_eq!(above, metrics, "the metrics box stays whole above the page");
      assert!(press(&mut app, close).is_continue() && app.options.is_none(), "{close:?}");
      assert_eq!(render_to_string(&mut app, 80, 24), screen);
    }

    // it takes every key but those of the settings, `m` and `?`: no sort, filter or files
    assert!(app.handle_key(key('o')).is_continue() && press(&mut app, KeyCode::Down).is_continue());
    for c in ['s', '/', 'i', 'd', 'x'] {
      assert!(app.handle_key(key(c)).is_continue(), "{c}");
    }

    assert_eq!((app.cfg.proc_sort, app.proc_view.typing()), (ProcSort::Cpu, false));
    assert!(!app.help && !app.system && app.info.is_none() && !app.kill.is_open());
    assert!(!file.path().exists(), "nothing saved");

    // `?` opens the help of the page, Esc closes only the help
    assert!(app.handle_key(key('?')).is_continue() && app.help);
    assert!(render_to_string(&mut app, 80, 24).contains("╭─ options ─"));
    assert!(press(&mut app, KeyCode::Esc).is_continue() && !app.help && app.options.is_some());

    // `m` goes to the Mac page, and `o` from there back to the page
    assert!(app.handle_key(key('m')).is_continue() && app.system && app.options.is_none());
    assert!(app.handle_key(key('o')).is_continue() && !app.system && app.options.is_some());
  }

  #[test]
  fn with_the_list_hidden_the_page_takes_the_same_place_and_esc_gives_the_screen_back() {
    let mut app = with_procs(test_app(), varied_procs());
    assert!(app.handle_key(key('p')).is_continue());
    let screen = render_to_string(&mut app, 80, 24);
    assert!(app.handle_key(key('o')).is_continue());
    let (_, top, rows) = page(&mut app, 80, 24);
    let mut hidden = DEFAULT.map(String::from).to_vec();
    hidden[6] = hidden[6].replace("processes  shown ", "processes  hidden");
    assert_eq!((top, rows), (10, hidden));
    assert!(!app.procs_visible() && app.wants_mouse(), "no sampling, the mouse for the page");

    // `processes` changes only its word: the page stays where it is until Esc
    for _ in 0..3 {
      assert!(app.handle_key(key('j')).is_continue());
    }

    assert!(press(&mut app, KeyCode::Char(' ')).is_continue());
    let (_, top, rows) = page(&mut app, 80, 24);
    assert_eq!((top, &rows[..13]), (10, &DEFAULT.map(String::from)[..13]));
    assert!(press(&mut app, KeyCode::Char(' ')).is_continue());
    assert!(press(&mut app, KeyCode::Esc).is_continue());
    assert_eq!(render_to_string(&mut app, 80, 24), screen);

    // `p` goes to the list, shown again, as from every screen
    assert!(app.handle_key(key('o')).is_continue() && app.handle_key(key('p')).is_continue());
    assert!(app.options.is_none() && app.cfg.show_procs);
  }

  #[test]
  fn the_cursor_wraps_in_its_block_tab_crosses_and_its_bar_spans_the_block() {
    let mut app = with_procs(test_app(), varied_procs());
    assert!(app.handle_key(key('o')).is_continue());
    let at = |app: &App| app.options.as_ref().unwrap().at;
    let moves = [
      // in the settings
      (KeyCode::Up, 3),
      (KeyCode::Down, 0),
      (KeyCode::Char('k'), 3),
      (KeyCode::Char('j'), 0),
      (KeyCode::Char('G'), 3),
      (KeyCode::Char('g'), 0),
      (KeyCode::End, 3),
      (KeyCode::Home, 0),
      (KeyCode::PageDown, 3),
      (KeyCode::PageUp, 0),
      // Tab to where the cursor was in the other block, APP at first
      (KeyCode::Char('k'), 3),
      (KeyCode::Tab, 4),
      (KeyCode::Char('G'), 12),
      (KeyCode::Down, 4),
      (KeyCode::Up, 12),
      (KeyCode::BackTab, 3),
      (KeyCode::Tab, 12),
      (KeyCode::Char('g'), 4),
      (KeyCode::BackTab, 3),
      (KeyCode::Char('g'), 0),
    ];
    for (code, row) in moves {
      assert!(press(&mut app, code).is_continue());
      assert_eq!(at(&app), row, "{code:?}");
    }

    // on `view`: 25 cells over the settings; on the hidden APP after `processes`: 32 cells over the
    // columns, its text plain, neither faint nor bold
    let bar = |buf: &Buffer, y: u16| {
      let on = |x: u16| buf[(x, y)].modifier.contains(Modifier::REVERSED);
      let xs: Vec<u16> = (0..80).filter(|&x| on(x)).collect();
      (xs[0], xs.len())
    };
    let (buf, top, _) = page(&mut app, 80, 24);
    assert_eq!(bar(&buf, top + 3), (7, 25));
    assert!(press(&mut app, KeyCode::Tab).is_continue());
    let (buf, top, rows) = page(&mut app, 80, 24);
    assert_eq!(bar(&buf, top + 3), (40, 32));
    let app_x = x_of(&rows[3], "APP");
    assert_eq!(buf[(app_x, top + 3)].modifier, Modifier::REVERSED);
  }

  #[test]
  fn space_goes_round_the_values_and_the_arrows_stop_at_the_ends() {
    let file = TempConfig::new("space_goes_round_the_values");
    let mut app = with_procs(saving_app(&file), varied_procs());
    let line = |app: &mut App, i: usize| page(app, 80, 24).2[i].clone();
    assert!(app.handle_key(key('o')).is_continue());

    // view: only the value in use, plain after the faint name; the boxes above follow at once
    assert!(press(&mut app, KeyCode::Char(' ')).is_continue());
    assert_eq!(
      (app.cfg.view_type, file.saved()["view_type"].clone()),
      (ViewType::Gauge, "Gauge".into())
    );
    assert!(press(&mut app, KeyCode::Down).is_continue());
    let (buf, top, rows) = page(&mut app, 80, 24);
    assert!(rows[3].contains("view       gauge ") && !rows[3].contains("graph"));
    let style = |word| buf[(x_of(&rows[3], word), top + 3)].modifier;
    assert_eq!((style("view"), style("gauge")), (Modifier::DIM, Modifier::empty()));
    assert!(
      press(&mut app, KeyCode::Up).is_continue() && press(&mut app, KeyCode::Enter).is_continue()
    );
    assert_eq!(file.saved()["view_type"], "Sparkline");

    // usage: the arrows and `h` / `l` switch it either way, and nothing else on the page moves
    assert!(app.handle_key(key('j')).is_continue());
    let before = page(&mut app, 80, 24).2;
    for (code, mode) in
      [(KeyCode::Right, "Active"), (KeyCode::Char('h'), "Scaled"), (KeyCode::Left, "Active")]
    {
      assert!(press(&mut app, code).is_continue());
      assert_eq!(file.saved()["ratio_mode"], mode, "{code:?}");
    }

    // the hint says what the arrows turn it into
    let after = page(&mut app, 80, 24).2;
    assert_eq!(after[4], before[4].replace("by frequency", "busy time   "));
    let hints = "─ ← → by frequency | tab columns | esc back | ? ─╯";
    assert!(after[13].ends_with(hints), "{}", after[13]);
    assert!(after.iter().zip(&before).enumerate().all(|(i, (a, b))| i == 4 || i == 13 || a == b));

    // interval: Space, Enter and a click go round the steps of `-` `+`; the arrows stop at the ends
    assert!(app.handle_key(key('j')).is_continue());
    let steps = [
      (KeyCode::Char(' '), 2000),
      (KeyCode::Enter, 5000),
      (KeyCode::Char(' '), 10000),
      (KeyCode::Right, 10000),
      (KeyCode::Char(' '), 100),
      (KeyCode::Left, 100),
      (KeyCode::Char('l'), 250),
      (KeyCode::Char('h'), 100),
    ];
    for (code, msec) in steps {
      assert!(press(&mut app, code).is_continue());
      assert_eq!(
        (app.cfg.interval(), file.saved()["interval"].clone()),
        (msec, msec.into()),
        "{code:?}"
      );
    }

    assert!(line(&mut app, 5).contains("interval   0.1s "));
    assert!(line(&mut app, 13).ends_with("─ ← → change | tab columns | esc back | ? ─╯"));

    // processes: only the word changes on the page
    assert!(
      app.handle_key(key('j')).is_continue() && press(&mut app, KeyCode::Char(' ')).is_continue()
    );
    assert_eq!(file.saved()["show_procs"], false);
    assert!(line(&mut app, 6).contains("processes  hidden "));
    assert!(line(&mut app, 13).ends_with("─ ← → show | tab columns | esc back | ? ─╯"));
    assert!(press(&mut app, KeyCode::Char(' ')).is_continue());
    assert_eq!(file.saved()["show_procs"], true);
  }

  #[test]
  fn the_keys_of_the_settings_work_on_the_page_as_on_the_main_screen() {
    let file = TempConfig::new("the_keys_of_the_settings_work_on_the_page");
    let mut app = with_procs(saving_app(&file), varied_procs());
    assert!(app.handle_key(key('o')).is_continue());
    for c in ['v', 'r', '+', '=', '-'] {
      assert!(app.handle_key(key(c)).is_continue(), "{c}");
    }

    let saved = file.saved();
    assert_eq!(
      (saved["view_type"].clone(), saved["ratio_mode"].clone()),
      ("Gauge".into(), "Active".into())
    );
    assert_eq!(
      (saved["interval"].clone(), saved["show_procs"].clone()),
      (2000.into(), true.into())
    );
    let rows = page(&mut app, 80, 24).2;
    assert!(rows[3].contains("gauge") && rows[4].contains("busy time"));
    assert!(rows[5].contains("2s") && rows[6].contains("shown"));
    assert_eq!(app.options.as_ref().unwrap().at, 0, "the cursor stays");
  }

  #[test]
  fn columns_show_and_hide_with_space_or_a_click_and_are_saved() {
    let file = TempConfig::new("columns_show_and_hide_with_space_or_a_click");
    let mut app = with_procs(saving_app(&file), varied_procs());
    assert!(app.handle_key(key('o')).is_continue() && press(&mut app, KeyCode::Tab).is_continue());

    // APP: `→` shows it, as Space does: checked, its name plain; at 80 columns the list has no room
    // for it
    assert!(press(&mut app, KeyCode::Right).is_continue());
    assert!(app.proc_view.columns.contains(&ProcSort::App));
    let (buf, top, rows) = page(&mut app, 80, 24);
    assert!(rows[3].contains("✓ APP    needs a wider window "), "{}", rows[3]);
    assert!(rows[13].ends_with("─ ← → hide | tab settings | esc back | ? ─╯"), "{}", rows[13]);
    let x = x_of(&rows[3], "✓ APP");
    assert_eq!(buf[(x + 2, top + 3)].modifier, Modifier::REVERSED);

    // a click on a row moves the cursor there and changes it as Space does: USER goes
    click(&mut app, x + 10, top + 4);
    assert_eq!(app.options.as_ref().unwrap().at, 5);
    assert!(!app.proc_view.columns.contains(&ProcSort::User));
    let saved = serde_json::json!(["App", "Time", "Cpu", "Mem", "Gpu", "Power", "Disk", "Net"]);
    assert_eq!(file.saved()["proc_columns"], saved);

    // hiding the sorted column sorts by CPU, as it always did
    app.proc_view.sort = ProcSort::Mem;
    click(&mut app, x + 10, top + 7);
    assert_eq!(
      (app.proc_view.sort, file.saved()["proc_sort"].clone()),
      (ProcSort::Cpu, "Cpu".into())
    );

    // a click on the border, a blank line, a heading or between the blocks does nothing, the
    // wheel neither
    for (x, y) in
      [(0, top + 4), (x + 10, top + 1), (x + 4, top + 2), (x - 4, top + 4), (x + 10, top)]
    {
      click(&mut app, x, y);
    }

    app.handle_mouse(mouse(MouseEventKind::ScrollDown, x + 10, top + 6));
    assert_eq!(
      file.saved()["proc_columns"],
      serde_json::json!(["App", "Time", "Cpu", "Gpu", "Power", "Disk", "Net"])
    );

    // a click on the metrics box goes back, and the list doesn't get it
    assert!(app.options.is_some());
    click(&mut app, 2, 5);
    assert!(app.options.is_none() && app.proc_view.selected_pid().is_none());
  }

  #[test]
  fn a_shown_column_the_list_has_no_room_for_asks_for_a_wider_window_in_yellow() {
    let mut app = with_procs(test_app(), varied_procs());
    assert!(app.handle_key(key('o')).is_continue());
    let missing = |app: &mut App, width| {
      let rows = page(app, width, 24).2;
      let named = ["TIME", "DISK", "NET"].into_iter();
      named
        .filter(|name| rows.iter().any(|r| r.contains(&format!("✓ {name:<7}needs a wider window"))))
        .collect::<Vec<_>>()
    };
    assert_eq!(missing(&mut app, 120), [] as [&str; 0]);
    assert_eq!(missing(&mut app, 80), ["DISK", "NET"]);
    assert_eq!(missing(&mut app, 66), ["TIME", "DISK", "NET"]);
    let (buf, top, rows) = page(&mut app, 80, 24);
    let y = rows.iter().position(|r| r.contains("DISK")).unwrap();
    assert_eq!(buf[(x_of(&rows[y], "needs"), top + y as u16)].fg, Color::Yellow);

    // without USER the list has room for TIME again; a hidden column reads what it shows
    assert!(press(&mut app, KeyCode::Tab).is_continue() && app.handle_key(key('j')).is_continue());
    assert!(press(&mut app, KeyCode::Char(' ')).is_continue());
    assert_eq!(missing(&mut app, 66), ["DISK", "NET"]);
    assert!(page(&mut app, 66, 20).2.iter().any(|r| r.contains("  USER   owner of the process")));
  }

  #[test]
  fn a_click_reaches_the_sampler_as_a_key_does() {
    let msec = RwLock::new(1000);
    let mut app = with_procs(test_app(), varied_procs());
    assert!(app.handle_event(Event::Key(key('o')), &msec).is_continue());
    let (_, top, rows) = page(&mut app, 80, 24);
    let down = mouse(MouseEventKind::Down(MouseButton::Left), x_of(&rows[5], "interval"), top + 5);
    assert!(app.handle_event(Event::Mouse(down), &msec).is_continue());
    assert_eq!(*msec.read().unwrap(), 2000);
  }

  #[test]
  fn the_page_fits_66x20_scrolls_when_lower_and_takes_the_screen_without_room_for_the_list() {
    // 66x20: under the 8 rows of the metrics box, every row on the page, the blocks 5 cells apart
    for list in [true, false] {
      let mut app = with_procs(test_app(), varied_procs());
      if !list {
        assert!(app.handle_key(key('p')).is_continue());
      }

      assert!(app.handle_key(key('o')).is_continue());
      let (_, top, rows) = page(&mut app, 66, 20);
      assert_eq!((top, rows.len()), (8, 12), "list {list}");
      assert!(rows[1].starts_with("│  settings                      columns "), "{}", rows[1]);
      assert!(rows[2].starts_with("│  view       graph                APP    app it belongs to "));
      assert!(
        rows[10].starts_with("│                                ✓ NET    needs a wider window ")
      );
      assert!(rows[11].ends_with("─ ← → gauge | tab columns | esc back | ? ─╯"));
    }

    // 80x16: the list's 8 rows, 5 under the headings; at the last column only the columns
    // scroll, a scrollbar beside them on the right border
    let mut app = with_procs(test_app(), varied_procs());
    let at = |app: &App| app.options.as_ref().unwrap().at;
    assert!(app.handle_key(key('o')).is_continue());
    let (_, top, rows) = page(&mut app, 80, 16);
    assert_eq!(top, 8);
    assert!(rows[2].contains("view") && rows[2].ends_with('↑') && rows[6].ends_with('↓'));
    assert!(press(&mut app, KeyCode::Tab).is_continue() && app.handle_key(key('G')).is_continue());
    let rows = page(&mut app, 80, 16).2;
    assert!(rows[2].contains("view") && rows[2].contains("MEM"), "{rows:#?}");
    assert!(rows[5].contains("processes") && rows[6].contains("NET"), "{rows:#?}");

    // Tab and back: the cursor where it was in each block, the columns still scrolled
    for row in [0, 12] {
      assert!(press(&mut app, KeyCode::Tab).is_continue() && at(&app) == row, "{row}");
      let rows = page(&mut app, 80, 16).2;
      assert!(rows[2].contains("MEM") && rows[6].contains("NET"), "{rows:#?}");
    }

    assert!(app.handle_key(key('g')).is_continue() && at(&app) == 4);
    assert!(page(&mut app, 80, 16).2[2].contains("APP"));

    // 80x12, no room for the list: the page takes the screen, and `processes` can't change
    let (_, top, rows) = page(&mut app, 80, 12);
    assert!(top == 0 && rows[5].contains("processes  no room"), "{rows:#?}");
    let buf = page(&mut app, 80, 12).0;
    assert_eq!(buf[(x_of(&rows[5], "no room"), 5)].fg, Color::Yellow);
    assert!(press(&mut app, KeyCode::Tab).is_continue());
    for _ in 0..3 {
      assert!(app.handle_key(key('j')).is_continue());
    }

    assert!(press(&mut app, KeyCode::Char(' ')).is_continue() && app.cfg.show_procs);

    // narrower than 66: what a column shows is cut with `…` a cell from the border
    let rows = page(&mut app, 50, 20).2;
    assert!(rows[2].ends_with("APP    app it belo… │"), "{rows:#?}");

    // any window, even without rows or columns
    for (width, height) in [(0, 0), (5, 0), (0, 5), (1, 1), (3, 2), (20, 3), (80, 1), (80, 4)] {
      render_buffer(&mut app, width, height); // must not panic
    }
  }
}
