//! The Mac page (`m`): what the Mac is, its disk and battery, as a fetch tool shows them.

use std::ffi::{CStr, c_void};
use std::ptr::null_mut;

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFRelease, CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::string::{CFString, CFStringRef};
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

/// Cells of a bar, and its glyph: filled in a load color, the rest dim.
const BAR_WIDTH: usize = 6;
const BAR: &str = "■";

/// Blank cells between the columns side by side: at most and at least.
const GAP: [usize; 2] = [8, 3];

/// A value and its unit, `""` for none: the units of a block line up after the values.
type Value = (Vec<Span<'static>>, &'static str);

/// A label and its value, None without a reading.
type Row = (&'static str, Option<Value>);

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
  static kCGDisplayShowDuplicateLowResolutionModes: CFStringRef;
  fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
  fn CGGetActiveDisplayList(max: u32, ids: *mut u32, count: *mut u32) -> i32;
  fn CGDisplayIsBuiltin(id: u32) -> u32;
  fn CGDisplayCopyDisplayMode(id: u32) -> *const c_void;
  fn CGDisplayCopyAllDisplayModes(id: u32, options: CFDictionaryRef) -> CFArrayRef;
  fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
  fn CGDisplayModeGetPixelHeight(mode: *const c_void) -> usize;
  fn CGDisplayModeGetRefreshRate(mode: *const c_void) -> f64;
  fn CGDisplayModeGetIOFlags(mode: *const c_void) -> u32;
  fn CGDisplayModeRelease(mode: *const c_void);
}

/// `kDisplayModeNativeFlag` of IOGraphicsTypes.h: the native resolution of the panel.
const NATIVE_MODE: u32 = 0x0200_0000;

/// An active display: built-in or not, its native resolution in pixels and its refresh rate in
/// Hz, 0 when it varies.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct Display {
  pub(super) builtin: bool,
  pub(super) pixels: [usize; 2],
  pub(super) hz: f64,
}

/// The active displays, built-in first; none outside a login session (over ssh) and in tests.
pub(super) fn displays() -> Vec<Display> {
  if cfg!(test) {
    return vec![];
  }

  let session = unsafe { CGSessionCopyCurrentDictionary() };
  if session.is_null() {
    return vec![];
  }

  unsafe { CFRelease(session.cast()) };
  let (mut ids, mut count) = ([0u32; 8], 0);
  if unsafe { CGGetActiveDisplayList(8, ids.as_mut_ptr(), &mut count) } != 0 {
    return vec![];
  }

  let key = unsafe { CFString::wrap_under_get_rule(kCGDisplayShowDuplicateLowResolutionModes) };
  let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
  let pixels = |x| unsafe { [CGDisplayModeGetPixelWidth(x), CGDisplayModeGetPixelHeight(x)] };
  let display = |id: u32| {
    let mode = unsafe { CGDisplayCopyDisplayMode(id) };
    if mode.is_null() {
      return None;
    }

    let (current, hz) = (pixels(mode), unsafe { CGDisplayModeGetRefreshRate(mode) });
    unsafe { CGDisplayModeRelease(mode) };
    let modes = unsafe { CGDisplayCopyAllDisplayModes(id, options.as_concrete_TypeRef()) };
    let modes =
      (!modes.is_null()).then(|| unsafe { CFArray::<CFType>::wrap_under_create_rule(modes) });
    let mut modes = modes.iter().flat_map(|x| x.iter()).map(|x| x.as_CFTypeRef());
    let native = modes.find(|&x| unsafe { CGDisplayModeGetIOFlags(x) } & NATIVE_MODE != 0);

    let builtin = unsafe { CGDisplayIsBuiltin(id) } != 0;
    Some(Display { builtin, pixels: native.map_or(current, pixels), hz })
  };

  let ids = &ids[..(count as usize).min(ids.len())];
  let mut list: Vec<_> = ids.iter().filter_map(|&id| display(id)).collect();
  list.sort_by_key(|x| !x.builtin);
  list
}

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

/// Time since boot: `3d 04h 12m`, the days and hours only when there are any; two digits after
/// the first number, so the width changes only with it.
fn format_uptime(secs: u64) -> String {
  let (days, hours, mins) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60);
  match (days, hours) {
    (0, 0) => format!("{mins}m"),
    (0, _) => format!("{hours}h {mins:02}m"),
    _ => format!("{days}d {hours:02}h {mins:02}m"),
  }
}

/// Disk space in decimal units, as macOS counts it: `229 GB`, `1.8 TB`.
fn gb(bytes: u64) -> String {
  match bytes as f64 / 1e9 {
    x if x >= 1000.0 => format!("{:.1} TB", x / 1000.0),
    x => format!("{x:.0} GB"),
  }
}

/// `value` with `unit`.
fn unit(value: String, unit: &'static str) -> Option<Value> {
  Some((vec![text(value)], unit))
}

fn plain(value: String) -> Option<Value> {
  unit(value, "")
}

/// `a of b`, or `a` alone without `b`.
fn of(a: u32, b: Option<u32>) -> String {
  b.map_or(a.to_string(), |b| format!("{a} of {b}"))
}

/// A bar filled to `full` (0–1) in the load color of `load`, the rest dim, then `value`.
fn bar(full: f64, load: f64, value: String) -> Value {
  let filled = (full.clamp(0.0, 1.0) * BAR_WIDTH as f64).round() as usize;
  let fill = Span::styled(BAR.repeat(filled), gradient(load));
  (vec![fill, dim(BAR.repeat(BAR_WIDTH - filled)), text(format!(" {value}"))], "")
}

fn spans_width(spans: &[Span]) -> usize {
  spans.iter().map(Span::width).sum()
}

/// A line per reading: the label faint after `indent`, then the value right-aligned and its unit
/// left-aligned, so the numbers line up.
fn rows(indent: &str, rows: Vec<Row>) -> Vec<Line<'static>> {
  let rows: Vec<_> = rows.into_iter().filter_map(|(label, value)| Some((label, value?))).collect();
  let width = rows.iter().map(|(_, (value, _))| spans_width(value)).max().unwrap_or(0);
  let units = rows.iter().map(|(_, (_, unit))| unit.len()).max().unwrap_or(0);
  let row = |(label, (value, unit)): (&str, Value)| {
    let pad = width - spans_width(&value);
    let label = faint(format!("{indent}{label:<LABEL_WIDTH$}{:pad$}", ""));
    let unit = if units == 0 { String::new() } else { format!(" {unit:<units$}") };
    Line::from([vec![label], value, vec![text(unit)]].concat())
  };
  rows.into_iter().map(row).collect()
}

/// The section name with a faint `note` after it, then its rows indented; nothing without a
/// reading.
fn section(name: &'static str, note: &'static str, list: Vec<Row>) -> Vec<Line<'static>> {
  let lines = rows("  ", list);
  let head = Line::from(vec![accent(name), faint(note)]);
  if lines.is_empty() { lines } else { [vec![head], lines].concat() }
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
  /// metrics box, from the latest sample, in `room` cells: the rates take 4 cells, so the line
  /// holds still, and a part that doesn't fit or has no readings is left out whole.
  pub(super) fn io_text(&self, room: usize) -> Vec<Span<'static>> {
    let m = &self.latest;
    let rate = |x: u64, what| [text(format!(" {:>4}/s", format_mem(x))), faint(format!(" {what}"))];
    let part = |name, (a, a_name), (b, b_name)| {
      Some([vec![heading(name)], rate(a?, a_name).to_vec(), rate(b?, b_name).to_vec()].concat())
    };
    let disk = part("disk", (m.disk_read, "read"), (m.disk_write, "write"));
    let net = part("net", (m.net_in, "in"), (m.net_out, "out"));
    let mut parts: Vec<_> = [disk, net].into_iter().flatten().collect();
    let sep = dim(" ─ ");
    while spans_width(&parts.join(&sep)) > room {
      parts.pop();
    }

    parts.join(&sep)
  }

  /// The name of the Mac, then its model, macOS, the disk and the uptime.
  fn identity(&self) -> Vec<Line<'static>> {
    let (soc, m) = (&self.soc, &self.latest);
    let named = !soc.mac_name.is_empty();
    let header = heading(if named { soc.mac_name.clone() } else { soc.mac_model.clone() });
    let disk = m.disk_free.zip(m.disk_total).filter(|&(_, all)| all > 0).map(|(free, all)| {
      let used = 1.0 - free as f64 / all as f64;
      bar(used, used, format!("{} free of {}", gb(free), gb(all)))
    });

    let list = vec![
      ("Model", plain(soc.mac_model.clone()).filter(|_| named && !soc.mac_model.is_empty())),
      ("macOS", plain(self.os.clone()).filter(|_| !self.os.is_empty())),
      ("Disk", disk),
      ("Uptime", m.uptime.and_then(|x| plain(format_uptime(x)))),
    ];
    [vec![Line::from(header)], rows("", list)].concat()
  }

  /// Chip and Display on the left, Battery (its wear) and Power (charge, adapter) on the right; a
  /// blank line between sections when `blank`.
  fn sections(&self, blank: bool) -> [Vec<Line<'static>>; 2] {
    let (soc, m) = (&self.soc, &self.latest);
    let cores = |n: u8, freqs: &[u32]| match freqs.iter().max() {
      _ if n == 0 => None,
      Some(&top) => unit(format!("{n} × {:.1}", f64::from(top) / 1000.0), "GHz"),
      None => plain(n.to_string()),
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
    chip.push(("Memory", unit(soc.memory_gb.to_string(), "GB").filter(|_| soc.memory_gb > 0)));

    let display = |x: &Display| {
      let [w, h] = x.pixels;
      let value = match x.hz > 0.0 {
        true => unit(format!("{w}×{h} {:.0}", x.hz), "Hz"),
        false => plain(format!("{w}×{h}")),
      };

      (if x.builtin { "Built-in" } else { "External" }, value)
    };
    let displays = self.displays.iter().map(display).collect();

    // charge and health are levels: green full, red empty
    let level = |x: f64| bar(x, 1.0 - x, format!("{:>3.0}%", x * 100.0));
    let (now, new) = (m.battery_capacity_mah, m.battery_design_capacity_mah);
    let health = now.zip(new).filter(|&(_, new)| new > 0).map(|(a, b)| f64::from(a) / f64::from(b));
    let battery = vec![
      ("Health", health.map(level)),
      ("Capacity", now.and_then(|x| unit(of(x, new), "mAh"))),
      ("Cycles", m.battery_cycles.and_then(|x| plain(of(x, m.battery_design_cycles)))),
    ];

    // the power in 4 cells, so the row holds still
    let adapter = match (m.dc_in_power, m.adapter_watts) {
      (Some(w), Some(rating)) => plain(format!("{w:>4.1}W of {rating}W")),
      (Some(w), None) if w > 0.05 => plain(format!("{w:>4.1}W")),
      _ => None,
    };

    let charging = if m.battery_charging == Some(true) { " charging" } else { "" };
    let power = vec![
      ("Charge", m.battery_percent.map(|x| level(f64::from(x) / 100.0))),
      ("Adapter", adapter),
    ];

    let gap = if blank { vec![Line::default()] } else { vec![] };
    let column = |sections: [Vec<Line<'static>>; 2]| {
      let sections: Vec<_> = sections.into_iter().filter(|x| !x.is_empty()).collect();
      sections.join(&gap[..])
    };
    [
      column([section("Chip", "", chip), section("Display", "", displays)]),
      column([section("Battery", "", battery), section("Power", charging, power)]),
    ]
  }

  /// The chip (when `logo`) with the name of the Mac beside it on top, and under them the two
  /// columns of sections side by side in `width` cells or one under the other, a blank line
  /// between sections when `blank`.
  fn arrange(&self, width: u16, logo: bool, blank: bool) -> Block {
    let mut block = Block::default();
    let name = self.soc.chip_name.strip_prefix("Apple ").unwrap_or(&self.soc.chip_name);
    let logo = if logo && !name.is_empty() { chip(name) } else { vec![] };
    let x = if logo.is_empty() { 0 } else { cells(widest(&logo) + 3) };
    block.put((x, 0), self.identity());
    block.put((0, 0), logo);

    let top = block.size.1 + 1;
    let [left, right] = self.sections(blank);
    let room = usize::from(width).saturating_sub(widest(&left) + widest(&right));
    let at = match room >= GAP[1] {
      true => (cells(widest(&left) + room.min(GAP[0])), top),
      false => (0, top + cells(left.len()) + u16::from(blank)),
    };

    block.put((0, top), left);
    block.put(at, right);
    block
  }

  /// The Mac page in `area`: the box of the metrics with its titles and the help key, and in it,
  /// centered, the first layout that fits a cell off the border: with the chip and a blank line
  /// between the sections, then without the blank line, then without the chip.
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
