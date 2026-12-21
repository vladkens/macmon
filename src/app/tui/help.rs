//! Help overlay (`?`): the keys of the screen it opens on, then those of the screen under it.

use std::num::NonZeroU16;

use ratatui::Frame;
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::{Constraint, Margin, Rect};
use ratatui::text::Line;
use ratatui::widgets::Clear;

use super::boxes::{Titles, cells, draw_box, hint, render_bottom_border};
use super::theme::{self, heading, link, text};

/// A key and what it does.
type Key = (&'static str, &'static str);

/// The screen the help opens on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Screen {
  /// The metrics without the process list.
  Metrics,
  /// The metrics and the process list.
  Procs,
  /// The Mac page.
  System,
  /// The open files of a process (`i`).
  Files,
  /// The options page (`o`).
  Options,
}

const PROCS: &[Key] = &[
  ("/", "filter: node mem:>1g !user:root"),
  ("f", "turn the saved filter off / on"),
  ("j k g G", "down, up, the first row, the last"),
  ("enter i", "open files and sockets"),
  ("e", "show in Finder"),
  ("c", "copy the path"),
  ("d", "kill"),
  ("space", "pause / resume the list"),
  ("s S", "sort by the next column, reverse"),
  ("esc", "deselect, then clear the filter"),
];

const METRICS: &[Key] = &[
  ("p", "show / hide the processes"),
  ("m", "the Mac: chip, disk, battery"),
  ("o", "options"),
  ("v", "graph / gauge"),
  ("r", "usage by frequency or busy time"),
  ("- +", "update interval"),
];

const EVERY: &[Key] = &[("q", "quit, or esc while there is something to close")];

const FILES: &[Key] = &[
  ("/", "filter"),
  ("f", "turn the saved filter off / on"),
  ("e", "show in Finder"),
  ("c", "copy"),
  ("space", "pause / resume the lists"),
  ("j k g G", "down, up, the first row, the last"),
];

const BACK: &[Key] = &[("esc i", "back to the processes")];

const MAC: &[Key] = &[("esc m", "back to the metrics")];

const OPTIONS: &[Key] = &[
  ("j k g G", "down, up, the first row, the last"),
  ("tab", "between the settings and the columns"),
  ("← →", "the previous or the next value"),
  ("space", "the next value, show / hide a column"),
  ("v r p", "as on the metrics"),
  ("- +", "update interval"),
  ("esc o", "back"),
];

/// Last line of the help, centered after a blank one: `SUPPORT_TEXT` links to `SUPPORT_URL`.
const SUPPORT_PREFIX: &str = "Like macmon? Support it: ";
const SUPPORT_TEXT: &str = "buymeacoffee.com/vladkens";
const SUPPORT_URL: &str = "https://buymeacoffee.com/vladkens";

impl Screen {
  fn title(self) -> &'static str {
    match self {
      Self::Metrics | Self::System => "macmon",
      Self::Procs => "processes",
      Self::Files => "open files",
      Self::Options => "options",
    }
  }

  /// Keys of this screen first, then of the one under it, a blank line after each group.
  fn keys(self) -> &'static [&'static [&'static [Key]]] {
    match self {
      Self::Metrics => &[&[METRICS, EVERY]],
      Self::Procs => &[&[PROCS], &[METRICS, EVERY]],
      Self::System => &[&[MAC]],
      Self::Files => &[&[FILES], &[BACK]],
      Self::Options => &[&[OPTIONS]],
    }
  }
}

/// The help text: keys in `theme::key`, what they do plain, then the support line.
fn lines(screen: Screen) -> Vec<Line<'static>> {
  let row = |&(k, what): &Key| Line::from(vec![theme::key(format!("{k:<8}")), text(what)]);
  let mut lines = vec![];
  for group in screen.keys() {
    lines.extend(group.iter().copied().flatten().map(row));
    lines.push(Line::default());
  }

  lines.push(Line::from(vec![text(SUPPORT_PREFIX), link(SUPPORT_TEXT)]));
  lines
}

/// Turns the `width` cells from `(x, y)` into one OSC 8 hyperlink to `url`, which terminals that
/// support it open on Cmd-click (others show the plain text). The first cell writes the whole text
/// inside the link and takes all `width` cells; the others keep their text, so the buffer still
/// matches the screen.
fn hyperlink(buf: &mut Buffer, x: u16, y: u16, width: u16, url: &str) {
  let Some(forced) = NonZeroU16::new(width) else {
    return;
  };
  let text: String = (x..x + width).map(|x| buf[(x, y)].symbol()).collect();
  buf[(x, y)]
    .set_symbol(&format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\"))
    .set_diff_option(CellDiffOption::ForcedWidth(forced));
}

/// Draws the help of `screen` in a box centered over `area`, `esc close` on its bottom border; a
/// window too low for all of it cuts it at the bottom.
pub(super) fn render(f: &mut Frame, area: Rect, screen: Screen) {
  let lines = lines(screen);
  // two blank columns and a border on both sides, a blank row and a border above and below
  let width = cells(lines.iter().map(Line::width).max().unwrap_or(0) + 6);
  let height = cells(lines.len() + 4);
  let rect = area.centered(Constraint::Length(width), Constraint::Length(height));
  if rect.is_empty() {
    return; // nothing to draw on (a window resized to zero rows or columns)
  }

  f.render_widget(Clear, rect);
  let inner = draw_box(f, rect, Titles::new(heading(screen.title())));
  render_bottom_border(f, rect, vec![hint("esc", "close")], |_| vec![]);
  let gap = u16::from(inner.height >= cells(lines.len()) + 2);
  let inner = inner.inner(Margin::new(2, gap));
  let buf = f.buffer_mut();
  // the support line is the last one, centered; the rest start at the left
  let support = lines.len() - 1;
  let support_x = inner.x + inner.width.saturating_sub(cells(lines[support].width())) / 2;
  for (i, y) in (0..lines.len()).zip(inner.y..inner.bottom()) {
    let x = if i == support { support_x } else { inner.x };
    buf.set_line(x, y, &lines[i], inner.width);
  }

  // linked only when on screen and not cut
  let (prefix, link_width) = (cells(SUPPORT_PREFIX.len()), cells(SUPPORT_TEXT.len()));
  if cells(support) < inner.height && prefix + link_width <= inner.width {
    let y = inner.y + cells(support);
    hyperlink(buf, support_x + prefix, y, link_width, SUPPORT_URL);
  }
}

#[cfg(test)]
mod tests {
  use ratatui::Terminal;
  use ratatui::backend::TestBackend;
  use ratatui::style::Modifier;

  use super::{Screen, render};
  use crate::tui::theme;

  /// The help of `screen` in a `width` x `height` window, a string a row.
  fn rows(screen: Screen, width: u16, height: u16) -> Vec<String> {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|f| render(f, f.area(), screen)).unwrap();
    let buf = term.backend().buffer();
    (0..height).map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect()).collect()
  }

  #[test]
  fn the_keys_of_the_screen_come_first_then_those_under_it() {
    let text = |screen| rows(screen, 80, 30).join("\n");
    let procs = text(Screen::Procs);
    assert!(procs.contains("╭─ processes ─") && procs.contains("─ esc close ─╯"), "{procs}");
    let (filter, quit) =
      (procs.find("/       filter").unwrap(), procs.find("q       quit").unwrap());
    assert!(filter < quit);

    let metrics = text(Screen::Metrics);
    assert!(metrics.contains("╭─ macmon ─") && metrics.contains("q       quit"));
    assert!(metrics.contains("o       options") && !metrics.contains("filter"));
    assert!(!procs.contains("columns"));

    let files = text(Screen::Files);
    assert!(files.contains("╭─ open files ─") && files.contains("esc i   back to the processes"));
    assert!(!files.contains("p       show / hide"));
  }

  #[test]
  fn keys_are_cyan_and_what_they_do_plain() {
    let mut term = Terminal::new(TestBackend::new(80, 30)).unwrap();
    term.draw(|f| render(f, f.area(), Screen::Procs)).unwrap();
    let buf = term.backend().buffer();
    let rows: Vec<String> =
      (0..30).map(|y| (0..80).map(|x| buf[(x, y)].symbol()).collect()).collect();
    // `(fg, modifier)` of each cell of `text` on the row that says `what`
    let style = |what: &str, text: &str| {
      let y = rows.iter().position(|row| row.contains(what)).unwrap();
      let x = rows[y][..rows[y].find(text).unwrap()].chars().count() as u16;
      let cells = x..x + text.chars().count() as u16;
      cells.map(|x| (buf[(x, y as u16)].fg, buf[(x, y as u16)].modifier)).collect::<Vec<_>>()
    };
    let (key, plain) = ((theme::KEY, Modifier::empty()), (theme::TEXT, Modifier::empty()));

    assert_eq!(style("quit", "q"), [key]);
    assert_eq!(style("update interval", "- +"), [key; 3]);
    assert_eq!(style("deselect", "esc"), [key; 3]);
    assert_eq!(style("the first row", "j k g G"), [key; 7]);
    assert_eq!(style("update interval", "update"), [plain; 6]);
  }

  #[test]
  fn the_main_screen_help_fits_an_80_by_24_window() {
    let rows = rows(Screen::Procs, 80, 24);
    let top = rows.iter().position(|row| row.contains("╭─ processes")).unwrap();
    let bottom = rows.iter().position(|row| row.contains("esc close")).unwrap();
    assert!(rows[top + 1].trim_matches([' ', '│']).is_empty(), "a blank row under the title");
    assert!(rows[bottom - 2].contains("Like macmon? Support it"), "{}", rows[bottom - 2]);
  }
}
