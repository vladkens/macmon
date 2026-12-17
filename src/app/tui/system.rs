//! Page 2 (`2`): what the Mac is, its battery and the readings that have no box of their own, as a
//! fetch tool shows them.

use std::ffi::CStr;
use std::ptr::null_mut;

use macmon::CpuTierInfo;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use super::App;
use super::boxes::{cells, draw_box, render_bottom_border};
use super::proc_view::format_mem;
use super::theme::{self, accent, dim, faint, gradient, heading, text};

/// Cells of a label, the blank after it included.
const LABEL_WIDTH: usize = 11;

/// Cells of a bar.
const BAR_WIDTH: usize = 6;

/// Blank cells between the columns side by side: at most and at least.
const GAP: [usize; 2] = [8, 3];

/// A label and its value, None without a reading.
type Row = (&'static str, Option<Vec<Span<'static>>>);

/// The value of sysctl `name`, empty when it can't be read.
fn sysctl(name: &CStr) -> String {
  let mut buf = [0u8; 64];
  let mut size = buf.len();
  // a failed call leaves the buffer empty
  unsafe { libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut size, null_mut(), 0) };
  let text = CStr::from_bytes_until_nul(&buf).ok().and_then(|x| x.to_str().ok());
  text.unwrap_or_default().to_string()
}

/// macOS version and build, such as `27.2.1 (26B131)`, empty when unknown.
pub(super) fn os_version() -> String {
  let (version, build) = (sysctl(c"kern.osproductversion"), sysctl(c"kern.osversion"));
  if version.is_empty() || build.is_empty() { version } else { format!("{version} ({build})") }
}

/// Time since boot: `3d 4h 12m`, the days and hours only when there are any.
fn format_uptime(secs: u64) -> String {
  let (days, hours, mins) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60);
  match (days, hours) {
    (0, 0) => format!("{mins}m"),
    (0, _) => format!("{hours}h {mins}m"),
    _ => format!("{days}d {hours}h {mins}m"),
  }
}

fn plain(value: String) -> Option<Vec<Span<'static>>> {
  Some(vec![text(value)])
}

/// `a of b`, or `a` alone without `b`.
fn of(a: u32, b: Option<u32>) -> String {
  b.map_or(a.to_string(), |b| format!("{a} of {b}"))
}

/// A bar filled to `full` (0–1) in the load color of `load`, then `value`.
fn bar(full: f64, load: f64, value: String) -> Vec<Span<'static>> {
  let filled = (full.clamp(0.0, 1.0) * BAR_WIDTH as f64).round() as usize;
  let fill = Span::styled("━".repeat(filled), gradient(load));
  vec![fill, dim("─".repeat(BAR_WIDTH - filled)), text(format!(" {value}"))]
}

/// A line per reading: the label faint after `indent`, then the value.
fn rows(indent: &str, rows: Vec<Row>) -> Vec<Line<'static>> {
  let row = |(label, value): Row| {
    Some(Line::from([vec![faint(format!("{indent}{label:<LABEL_WIDTH$}"))], value?].concat()))
  };
  rows.into_iter().filter_map(row).collect()
}

/// The section name, then its rows indented; nothing without a reading.
fn section(name: &'static str, list: Vec<Row>) -> Vec<Line<'static>> {
  let lines = rows("  ", list);
  if lines.is_empty() { lines } else { [vec![Line::from(accent(name))], lines].concat() }
}

/// The sections one under another, a blank line between them when `blank`.
fn column(sections: [Vec<Line<'static>>; 2], blank: bool) -> Vec<Line<'static>> {
  let sections: Vec<_> = sections.into_iter().filter(|x| !x.is_empty()).collect();
  let gap = if blank { vec![Line::default()] } else { vec![] };
  sections.join(&gap[..])
}

/// A chip with `name` on it.
fn chip(name: &str) -> Vec<Line<'static>> {
  let inner = (name.chars().count() + 4).max(8);
  let body = |x: String| Span::styled(x, theme::ACCENT);
  let edge = |pin: &str, l, r| Line::from(body(format!(" {l}{}{r}", pin.repeat(inner))));
  let side = |x| Line::from(vec![body("─┤".into()), x, body("├─".into())]);
  let blank = || side(text(" ".repeat(inner)));
  vec![
    edge("┴", '┌', '┐'),
    blank(),
    side(heading(format!("{name:^inner$}"))),
    blank(),
    edge("┬", '└', '┘'),
  ]
}

fn widest(lines: &[Line]) -> usize {
  lines.iter().map(Line::width).max().unwrap_or(0)
}

/// Lines with the cells they start at from the top left of the block, and its size.
#[derive(Default)]
struct Block {
  lines: Vec<(u16, u16, Line<'static>)>,
  size: (u16, u16),
}

impl Block {
  /// `lines` one under another from `(x, y)`.
  fn put(&mut self, (x, y): (u16, u16), lines: Vec<Line<'static>>) {
    for (line, y) in lines.into_iter().zip(y..) {
      self.size = (self.size.0.max(x + cells(line.width())), self.size.1.max(y + 1));
      self.lines.push((x, y, line));
    }
  }
}

impl App {
  /// `disk   6M/s read   1M/s write ─ net 825K/s in  10K/s out` for the bottom border of the
  /// metrics box, from the latest sample; the rates take 4 cells, so the line holds still. A part
  /// without its readings is left out.
  pub(super) fn io_text(&self) -> Vec<Span<'static>> {
    let m = &self.latest;
    let rate = |x: u64, what| [text(format!(" {:>4}/s", format_mem(x))), faint(format!(" {what}"))];
    let part = |name, (a, a_name), (b, b_name)| {
      Some([vec![heading(name)], rate(a?, a_name).to_vec(), rate(b?, b_name).to_vec()].concat())
    };
    let disk = part("disk", (m.disk_read, "read"), (m.disk_write, "write"));
    let net = part("net", (m.net_in, "in"), (m.net_out, "out"));
    let parts: Vec<_> = [disk, net].into_iter().flatten().collect();
    parts.join(&dim(" ─ "))
  }

  /// The name of the Mac, then macOS, the uptime and the disk.
  fn identity(&self) -> Vec<Line<'static>> {
    let (soc, m) = (&self.soc, &self.latest);
    let header = match soc.mac_name.is_empty() {
      true => Line::from(heading(soc.mac_model.clone())),
      false => Line::from(vec![heading(soc.mac_name.clone()), dim(format!(" {}", soc.mac_model))]),
    };

    let disk = m.disk_free.zip(m.disk_total).filter(|&(_, all)| all > 0).map(|(free, all)| {
      let used = 1.0 - free as f64 / all as f64;
      bar(used, used, format!("{} free of {}", format_mem(free), format_mem(all)))
    });

    let list = vec![
      ("macOS", (!self.os.is_empty()).then(|| self.os.clone()).and_then(plain)),
      ("Uptime", m.uptime.and_then(|x| plain(format_uptime(x)))),
      ("Disk", disk),
    ];
    [vec![header], rows("", list)].concat()
  }

  /// Chip and Memory, then Battery and Power.
  fn sections(&self) -> [[Vec<Line<'static>>; 2]; 2] {
    let (soc, m) = (&self.soc, &self.latest);
    let cores = |n: u8, freqs: &[u32]| {
      let top = freqs.iter().max().map(|&x| format!(" × {:.1} GHz", f64::from(x) / 1000.0));
      plain(format!("{n}{}", top.unwrap_or_default())).filter(|_| n > 0)
    };
    let tier = |t: &CpuTierInfo| {
      let label = match t.label.as_str() {
        "E" => "E cores",
        "P" => "P cores",
        "S" => "S cores",
        _ => "CPU cores",
      };

      (label, cores(t.cores, &t.freqs))
    };
    let mut chip: Vec<Row> = soc.cpu_tiers.iter().map(tier).collect();
    chip.push(("GPU cores", cores(soc.gpu_cores, &soc.gpu_freqs)));

    let size = |x: Option<u64>| x.and_then(|x| plain(format_mem(x)));
    let memory = vec![
      ("Total", plain(format!("{}G", soc.memory_gb)).filter(|_| soc.memory_gb > 0)),
      ("Wired", size(m.memory.ram_wired)),
      ("Compressed", size(m.memory.ram_compressed)),
      ("GPU", size(m.gpu_mem_alloc)),
    ];

    // charge and health are levels: green full, red empty
    let level = |x: f64, more: &str| bar(x, 1.0 - x, format!("{:.0}%{more}", x * 100.0));
    let charging = if m.battery_charging == Some(true) { " charging" } else { "" };
    let (now, new) = (m.battery_capacity_mah, m.battery_design_capacity_mah);
    let health = now.zip(new).filter(|&(_, new)| new > 0).map(|(a, b)| f64::from(a) / f64::from(b));
    let battery = vec![
      ("Charge", m.battery_percent.map(|x| level(f64::from(x) / 100.0, charging))),
      ("Health", health.map(|x| level(x, ""))),
      ("Capacity", now.and_then(|x| plain(of(x, new) + " mAh"))),
      ("Cycles", m.battery_cycles.and_then(|x| plain(of(x, m.battery_design_cycles)))),
    ];

    let adapter = match (m.dc_in_power, m.adapter_watts) {
      (Some(w), Some(rating)) => plain(format!("{w:.1}W of {rating}W")),
      (Some(w), None) if w > 0.05 => plain(format!("{w:.1}W")),
      _ => None,
    };

    let power = vec![
      ("Adapter", adapter),
      ("RAM", plain(format!("{:.2}W", m.ram_power)).filter(|_| m.ram_power > 0.0)),
      ("Display", m.display_power.and_then(|x| plain(format!("{x:.2}W")))),
    ];

    [
      [section("Chip", chip), section("Memory", memory)],
      [section("Battery", battery), section("Power", power)],
    ]
  }

  /// The chip (when `logo`) with the name of the Mac beside it on top, and under them the columns
  /// side by side in `width` cells or one under the other; a blank line between sections when
  /// `blank`.
  fn arrange(&self, width: u16, logo: bool, blank: bool) -> Block {
    let mut block = Block::default();
    let name = self.soc.chip_name.strip_prefix("Apple ").unwrap_or(&self.soc.chip_name);
    let logo = if logo && !name.is_empty() { chip(name) } else { vec![] };
    let x = if logo.is_empty() { 0 } else { cells(widest(&logo) + 3) };
    block.put((x, 0), self.identity());
    block.put((0, 0), logo);

    let top = block.size.1 + 1;
    let [[mut chip, memory], [mut battery, power]] = self.sections();
    let (lw, rw) =
      (widest(&[&chip[..], &memory].concat()), widest(&[&battery[..], &power].concat()));
    let room = usize::from(width).saturating_sub(lw + rw);
    // side by side, Memory and Power start on the same line
    if room >= GAP[1] && !chip.is_empty() && !battery.is_empty() {
      let first = chip.len().max(battery.len());
      chip.resize(first, Line::default());
      battery.resize(first, Line::default());
    }

    let (left, right) = (column([chip, memory], blank), column([battery, power], blank));
    let at = match room >= GAP[1] {
      true => (cells(lw + room.min(GAP[0])), top),
      false => (0, top + cells(left.len()) + u16::from(blank)),
    };

    block.put((0, top), left);
    block.put(at, right);
    block
  }

  /// Page 2 in `area`: the box of the metrics with its titles and the help key, and in it,
  /// centered, the first layout that fits a cell off the border: the chip and blank lines between
  /// sections, then without the blank lines, then without the chip.
  pub(super) fn render_system(&self, f: &mut Frame, area: Rect) {
    if area.is_empty() {
      return; // a window resized to zero rows or columns
    }

    let inner = draw_box(f, area, self.metrics_titles());
    render_bottom_border(f, area, self.footer_hints(), |_| vec![]);
    let tries = [(true, true), (true, false), (false, true), (false, false)];
    let tries = tries.map(|(logo, blank)| self.arrange(inner.width.saturating_sub(2), logo, blank));
    // a blank cell from the border on each side
    let fits = |x: &&Block| x.size.0 + 2 <= inner.width && x.size.1 + 2 <= inner.height;
    let block = tries.iter().find(fits).unwrap_or(&tries[3]);

    let x = inner.x + inner.width.saturating_sub(block.size.0) / 2;
    let y = inner.y + inner.height.saturating_sub(block.size.1) / 2;
    for (dx, dy, line) in &block.lines {
      let (x, y) = (x + dx, y + dy);
      if x < inner.right() && y < inner.bottom() {
        f.buffer_mut().set_line(x, y, line, inner.right() - x);
      }
    }
  }
}
