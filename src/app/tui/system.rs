//! Page 2 (`2`): what the Mac is, its battery and the readings that have no box of their own.

use std::ffi::CStr;
use std::ptr::null_mut;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use super::App;
use super::boxes::{cells, draw_box, render_bottom_border};
use super::proc_view::format_mem;
use super::theme::{dim, faint, heading, text};

/// Cells of the label column, the gap after it included.
const LABEL_WIDTH: usize = 12;

/// Blank cells between the two columns.
const GAP: usize = 8;

/// A label and its value, None without a reading.
type Row = (String, Option<String>);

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

/// `a of b`, or `a` alone without `b`.
fn of(a: String, b: Option<String>) -> String {
  b.map_or(a.clone(), |b| format!("{a} of {b}"))
}

/// The highest of `freqs` (MHz): `up to 4.6 GHz`.
fn up_to(freqs: &[u32]) -> Option<String> {
  freqs.iter().max().map(|&x| format!("up to {:.1} GHz", f64::from(x) / 1000.0))
}

/// The section name bold, a row per reading with its label faint, and a blank line; nothing when
/// there is no reading.
fn section(name: &'static str, rows: Vec<Row>) -> Vec<Line<'static>> {
  let row = |(label, value): Row| {
    Some(Line::from(vec![faint(format!("  {label:<LABEL_WIDTH$}")), text(value?)]))
  };
  let rows: Vec<Line<'static>> = rows.into_iter().filter_map(row).collect();
  if rows.is_empty() {
    return rows;
  }

  [vec![Line::from(heading(name))], rows, vec![Line::default()]].concat()
}

/// The lines of the sections, without the blank line after the last one.
fn column(sections: Vec<Vec<Line<'static>>>) -> Vec<Line<'static>> {
  let mut lines = sections.concat();
  lines.pop();
  lines
}

impl App {
  /// `disk 6M/s read 1M/s write ─ net 825K/s in 10K/s out` for the bottom border of the metrics
  /// box, from the latest sample; a part without its readings is left out.
  pub(super) fn io_text(&self) -> Vec<Span<'static>> {
    let m = &self.latest;
    let rate = |x: u64, what| [text(format!(" {}/s", format_mem(x))), faint(format!(" {what}"))];
    let part = |name, (a, a_name), (b, b_name)| {
      Some([vec![heading(name)], rate(a?, a_name).to_vec(), rate(b?, b_name).to_vec()].concat())
    };
    let disk = part("disk", (m.disk_read, "read"), (m.disk_write, "write"));
    let net = part("net", (m.net_in, "in"), (m.net_out, "out"));
    let mut spans = vec![];
    for part in [disk, net].into_iter().flatten() {
      if !spans.is_empty() {
        spans.push(dim(" ─ "));
      }

      spans.extend(part);
    }

    spans
  }

  /// Left: System, Chip, Memory; right: Battery, Power.
  fn system_columns(&self) -> [Vec<Line<'static>>; 2] {
    let (soc, m) = (&self.soc, &self.latest);
    let r = |label: &str, value| (label.to_string(), value);
    let tier = |t: &macmon::CpuTierInfo| match t.label.as_str() {
      "_" => r("CPU", up_to(&t.freqs)),
      label => r(&format!("{label} cores"), up_to(&t.freqs)),
    };
    let state = match (m.battery_charging, m.battery_plugged) {
      (Some(true), _) => "charging",
      (_, Some(true)) => "on adapter",
      _ => "on battery",
    };

    let adapter = match (m.dc_in_power, m.adapter_watts) {
      (Some(w), rating) if rating.is_some() || w > 0.05 => {
        Some(of(format!("{w:.1}W"), rating.map(|x| format!("{x}W"))))
      }
      _ => None,
    };

    let design = |x: Option<u32>| x.map(|x| x.to_string());
    let disk = m.disk_free.zip(m.disk_total);
    let system = vec![
      r("macOS", (!self.os.is_empty()).then(|| self.os.clone())),
      r("Uptime", m.uptime.map(format_uptime)),
      r(
        "Disk",
        disk.map(|(free, all)| format!("{} free of {}", format_mem(free), format_mem(all))),
      ),
    ];
    let mut chip: Vec<Row> = soc.cpu_tiers.iter().map(tier).collect();
    chip.push(r("GPU", up_to(&soc.gpu_freqs)));
    let memory = vec![
      r("Wired", m.memory.ram_wired.map(format_mem)),
      r("Compressed", m.memory.ram_compressed.map(format_mem)),
      r("GPU", m.gpu_mem_alloc.map(|x| format!("{} allocated", format_mem(x)))),
    ];
    let battery = vec![
      r("Charge", m.battery_percent.map(|x| format!("{x}% · {state}"))),
      r("Cycles", m.battery_cycles.map(|x| of(x.to_string(), design(m.battery_design_cycles)))),
      r(
        "Capacity",
        m.battery_capacity_mah
          .map(|x| of(x.to_string(), design(m.battery_design_capacity_mah)) + " mAh"),
      ),
    ];
    let power = vec![
      r("Adapter", adapter),
      r("Memory", (m.ram_power > 0.0).then(|| format!("{:.2}W", m.ram_power))),
      r("Display", m.display_power.map(|x| format!("{x:.2}W"))),
    ];

    [
      column(vec![section("System", system), section("Chip", chip), section("Memory", memory)]),
      column(vec![section("Battery", battery), section("Power", power)]),
    ]
  }

  /// Page 2 in `area`: the box of the metrics with its titles and key hints, the name of the Mac
  /// and the two columns centered in it, one under the other when they don't fit side by side.
  pub(super) fn render_system(&self, f: &mut Frame, area: Rect) {
    if area.is_empty() {
      return; // a window resized to zero rows or columns
    }

    let inner = draw_box(f, area, self.metrics_titles());
    render_bottom_border(f, area, self.footer_hints(), |_| vec![]);
    let soc = &self.soc;
    let header = match soc.mac_name.is_empty() {
      true => Line::from(heading(soc.mac_model.clone())),
      false => Line::from(vec![heading(soc.mac_name.clone()), dim(format!(" {}", soc.mac_model))]),
    };

    let [left, right] = self.system_columns();
    let width = |lines: &[Line]| lines.iter().map(Line::width).max().unwrap_or(0);
    let (lw, rw) = (width(&left), width(&right));
    let side = lw + GAP + rw <= usize::from(inner.width);
    let (w, h) = match side {
      true => (lw + GAP + rw, left.len().max(right.len())),
      false => (lw.max(rw), left.len() + 1 + right.len()),
    };

    let (w, h) = (cells(w.max(header.width())), cells(h + 2));
    let x = inner.x + inner.width.saturating_sub(w) / 2;
    let y = inner.y + inner.height.saturating_sub(h) / 2;
    let right_at = match side {
      true => (x + cells(lw + GAP), y + 2),
      false => (x, y + 2 + cells(left.len() + 1)),
    };

    let buf = f.buffer_mut();
    let mut draw = |lines: &[Line], (x, y): (u16, u16)| {
      for (line, y) in lines.iter().zip(y..inner.bottom()) {
        buf.set_line(x, y, line, inner.right().saturating_sub(x));
      }
    };
    draw(&[header], (x, y));
    draw(&left, (x, y + 2));
    draw(&right, right_at);
  }
}
