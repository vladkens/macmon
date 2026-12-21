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

// Only what can't be guessed: no arrows, Esc or `q`, and none of the keys of the settings,
// which the options show
const PROCS: &[Key] = &[
  ("/", "filter: node mem:>1g !user:root"),
  ("f", "turn the saved filter off / on"),
  ("enter i", "open files and sockets"),
  ("e", "show in Finder"),
  ("c", "copy the path"),
  ("d", "kill"),
  ("s S", "sort by the next column, reverse"),
  ("space", "pause / resume the list"),
];

const METRICS: &[Key] =
  &[("o", "options: view, interval, processes, columns"), ("m", "the Mac: chip, disk, battery")];

const FILES: &[Key] = &[
  ("/", "filter"),
  ("f", "turn the saved filter off / on"),
  ("e", "show in Finder"),
  ("c", "copy the path"),
  ("space", "pause / resume the lists"),
];

const MAC: &[Key] = &[("m", "back to the metrics")];

const OPTIONS: &[Key] = &[("← →", "change the value"), ("tab", "settings / columns")];

/// Last line of the help, centered after a blank one: its parts, each plain or linked to its URL.
const SUPPORT: [(&str, &str); 4] = [
  ("Like macmon? ", ""),
  ("Star it on GitHub", "https://github.com/vladkens/macmon"),
  (" or ", ""),
  ("buy me a coffee", "https://buymeacoffee.com/vladkens"),
];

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
      Self::Metrics => &[&[METRICS]],
      Self::Procs => &[&[PROCS], &[METRICS]],
      Self::System => &[&[MAC]],
      Self::Files => &[&[FILES]],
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

  let part =
    |&(part, url): &(&'static str, &str)| if url.is_empty() { text(part) } else { link(part) };
  lines.push(Line::from(SUPPORT.iter().map(part).collect::<Vec<_>>()));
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
  if cells(support) < inner.height && cells(lines[support].width()) <= inner.width {
    let (mut x, y) = (support_x, inner.y + cells(support));
    for (part, url) in SUPPORT {
      if !url.is_empty() {
        hyperlink(buf, x, y, cells(part.len()), url);
      }

      x += cells(part.len());
    }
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
    let (filter, options) =
      (procs.find("/       filter").unwrap(), procs.find("o       options:").unwrap());
    assert!(filter < options);

    let metrics = text(Screen::Metrics);
    assert!(metrics.contains("╭─ macmon ─") && metrics.contains("m       the Mac"));
    assert!(metrics.contains("o       options: view") && !metrics.contains("filter"));

    // nothing that can be guessed or that the options show
    for what in ["deselect", "quit", "j k", "update interval", "gauge", "show / hide"] {
      assert!(!procs.contains(what), "{what}");
    }

    let files = text(Screen::Files);
    assert!(files.contains("╭─ open files ─") && files.contains("c       copy the path"));
    assert!(!files.contains("options"));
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

    assert_eq!(style("kill", "d"), [key]);
    assert_eq!(style("sort by", "s S"), [key; 3]);
    assert_eq!(style("open files", "enter i"), [key; 7]);
    assert_eq!(style("sort by", "sort"), [plain; 4]);
  }

  #[test]
  fn the_main_screen_help_fits_an_80_by_24_window() {
    let rows = rows(Screen::Procs, 80, 24);
    let top = rows.iter().position(|row| row.contains("╭─ processes")).unwrap();
    let bottom = rows.iter().position(|row| row.contains("esc close")).unwrap();
    assert!(rows[top + 1].trim_matches([' ', '│']).is_empty(), "a blank row under the title");
    assert!(rows[bottom - 2].contains("Like macmon? "), "{}", rows[bottom - 2]);
  }
}
