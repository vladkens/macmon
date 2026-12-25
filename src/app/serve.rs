//! HTTP serving and launchd support.

use std::ffi::{CStr, CString};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::Duration;

use macmon::sources::WithError;
use macmon::{Metrics, SocInfo};

use crate::procs::ProcInfo;
use crate::{DEFAULT_INTERVAL, metrics_to_json_value};

/// The last sample: the metrics and the processes of `--processes`, together so that one scrape
/// never mixes two samples.
pub type SharedMetrics = Arc<RwLock<Option<(Metrics, Vec<ProcInfo>)>>>;

const DAEMON_PATH: &str = "/Library/LaunchDaemons/com.macmon.plist";
const DAEMON_TARGET: &str = "system/com.macmon";

fn escape_label_value(value: &str) -> String {
  value.replace('\\', r"\\").replace('\n', r"\n").replace('"', r#"\""#)
}

#[rustfmt::skip]
#[allow(deprecated)] // keeps exporting macmon_ecpu_* / macmon_pcpu_*
fn to_prometheus(m: &Metrics, soc: &SocInfo) -> String {
  let chip = escape_label_value(&soc.chip_name);
  let l = format!(r#"chip="{chip}""#);

  macro_rules! metric_name {
    ($name:literal) => {
      concat!("macmon_", $name)
    };
  }

  macro_rules! gauge_head {
    ($out:expr, $name:literal, $help:literal) => {
      let name = metric_name!($name);
      $out.push_str(&format!("# HELP {} {}\n# TYPE {} gauge\n", name, $help, name));
    };
  }

  // `gauge_any!`: a gauge every Mac and VM has; `?` before the value leaves it out without a value.
  macro_rules! gauge_any {
    // This `?` isn't Rust's `?` operator but this macro's own marker for an `Option` value: the
    // gauge is left out when it is `None`.
    ($out:expr, $name:literal, $help:literal, ?$value:expr) => {
      if let Some(value) = $value {
        gauge_any!($out, $name, $help, value);
      }
    };
    ($out:expr, $name:literal, $help:literal, $value:expr) => {
      gauge_head!($out, $name, $help);
      let name = metric_name!($name);
      $out.push_str(&format!("{}{{{l}}} {}\n\n", name, $value));
    };
  }

  // `tiers_any!`: a per-tier gauge (`tier="E"` etc.) every Mac and VM has; none without tiers.
  macro_rules! tiers_any {
    ($out:expr, $name:literal, $help:literal, $field:ident) => {
      if !m.cpu_tiers.is_empty() {
        gauge_head!($out, $name, $help);
        let name = metric_name!($name);
        for tier in &m.cpu_tiers {
          let tier_label = escape_label_value(&tier.label);
          $out.push_str(&format!("{name}{{{l},tier=\"{tier_label}\"}} {}\n", tier.$field));
        }
        $out.push('\n');
      }
    };
  }

  // `gauge_mac!`: a gauge only a real Mac has (power counters, frequency tables); left out in a VM.
  macro_rules! gauge_mac {
    ($($args:tt)*) => {
      if !soc.vm {
        gauge_any!($($args)*);
      }
    };
  }
  // `tiers_mac!`: a per-tier gauge only a real Mac has (frequency tables); left out in a VM.
  macro_rules! tiers_mac {
    ($($args:tt)*) => {
      if !soc.vm {
        tiers_any!($($args)*);
      }
    };
  }

  let mut out = String::new();

  gauge_any!(out, "cpu_temp_celsius", "Average CPU temperature in Celsius", ?m.temp.cpu_temp_avg);
  gauge_any!(out, "gpu_temp_celsius", "Average GPU temperature in Celsius", ?m.temp.gpu_temp_avg);

  gauge_any!(out, "memory_ram_total_bytes", "Total RAM in bytes", m.memory.ram_total);
  gauge_any!(out, "memory_ram_used_bytes", "Used RAM in bytes", m.memory.ram_usage);
  gauge_any!(out, "memory_swap_total_bytes", "Total swap in bytes", m.memory.swap_total);
  gauge_any!(out, "memory_swap_used_bytes", "Used swap in bytes", m.memory.swap_usage);
  gauge_any!(out, "memory_pressure_level", "Memory pressure: 0 normal, 1 warning, 2 critical", ?m.memory.pressure_level);
  gauge_any!(out, "memory_pressure_percent", "Memory pressure in percent, as in Activity Monitor", ?m.memory.pressure_percent);
  gauge_any!(out, "memory_ram_wired_bytes", "Wired RAM in bytes", ?m.memory.ram_wired);
  gauge_any!(out, "memory_ram_compressed_bytes", "Compressed RAM in bytes", ?m.memory.ram_compressed);

  gauge_any!(out, "net_in_bytes_per_second", "Bytes per second received by the Ethernet and Wi-Fi interfaces", ?m.net_in);
  gauge_any!(out, "net_out_bytes_per_second", "Bytes per second sent by the Ethernet and Wi-Fi interfaces", ?m.net_out);
  gauge_any!(out, "disk_read_bytes_per_second", "Bytes per second read from the disks", ?m.disk_read);
  gauge_any!(out, "disk_write_bytes_per_second", "Bytes per second written to the disks", ?m.disk_write);
  gauge_any!(out, "disk_free_bytes", "Bytes available on the startup disk, purgeable space included", ?m.disk_free);
  gauge_any!(out, "disk_total_bytes", "Bytes in all of the startup disk", ?m.disk_total);

  gauge_any!(out, "uptime_seconds", "Seconds since boot", ?m.uptime);
  gauge_any!(out, "battery_percent", "Battery charge in percent", ?m.battery_percent);
  gauge_any!(out, "battery_charging", "1 while the battery is charging, 0 otherwise", ?m.battery_charging.map(u8::from));
  gauge_any!(out, "battery_plugged", "1 while external power is connected, 0 on battery", ?m.battery_plugged.map(u8::from));
  gauge_any!(out, "battery_cycles", "Battery charge cycles", ?m.battery_cycles);
  gauge_any!(out, "battery_capacity_mah", "Battery capacity at full charge in mAh", ?m.battery_capacity_mah);
  gauge_any!(out, "battery_design_capacity_mah", "Battery capacity when new in mAh", ?m.battery_design_capacity_mah);
  gauge_any!(out, "battery_design_cycles", "Charge cycles the battery is rated for", ?m.battery_design_cycles);
  gauge_any!(out, "adapter_watts", "Rated power of the connected power adapter in Watts", ?m.adapter_watts);

  gauge_any!(out, "cpu_scaled_ratio", "Combined frequency-scaled CPU ratio (0–1), weighted by core count", m.cpu_scaled_ratio);
  gauge_any!(out, "cpu_usage_ratio", "DEPRECATED: use macmon_cpu_scaled_ratio", m.cpu_scaled_ratio);
  gauge_any!(out, "cpu_active_ratio", "Combined CPU active residency ratio (not frequency-scaled, 0–1), weighted by core count", m.cpu_active_ratio);
  gauge_mac!(out, "ecpu_freq_mhz", "DEPRECATED: use macmon_cpu_tier_freq_mhz. Lowest CPU tier frequency in MHz", m.ecpu_freq_mhz);
  gauge_any!(out, "ecpu_scaled_ratio", "DEPRECATED: use macmon_cpu_tier_scaled_ratio. Lowest CPU tier frequency-scaled ratio (0–1)", m.ecpu_scaled_ratio);
  gauge_any!(out, "ecpu_usage_ratio", "DEPRECATED: use macmon_cpu_tier_scaled_ratio", m.ecpu_scaled_ratio);
  gauge_any!(out, "ecpu_active_ratio", "DEPRECATED: use macmon_cpu_tier_active_ratio. Lowest CPU tier active residency ratio (not frequency-scaled, 0–1)", m.ecpu_active_ratio);
  gauge_mac!(out, "pcpu_freq_mhz", "DEPRECATED: use macmon_cpu_tier_freq_mhz. Highest CPU tier frequency in MHz", m.pcpu_freq_mhz);
  gauge_any!(out, "pcpu_scaled_ratio", "DEPRECATED: use macmon_cpu_tier_scaled_ratio. Highest CPU tier frequency-scaled ratio (0–1)", m.pcpu_scaled_ratio);
  gauge_any!(out, "pcpu_usage_ratio", "DEPRECATED: use macmon_cpu_tier_scaled_ratio", m.pcpu_scaled_ratio);
  gauge_any!(out, "pcpu_active_ratio", "DEPRECATED: use macmon_cpu_tier_active_ratio. Highest CPU tier active residency ratio (not frequency-scaled, 0–1)", m.pcpu_active_ratio);

  tiers_mac!(out, "cpu_tier_freq_mhz", "CPU tier frequency in MHz", freq_mhz);
  tiers_any!(out, "cpu_tier_scaled_ratio", "CPU tier frequency-scaled ratio (0–1)", scaled_ratio);
  tiers_any!(out, "cpu_tier_active_ratio", "CPU tier active residency ratio (not frequency-scaled, 0–1)", active_ratio);

  gauge_mac!(out, "gpu_freq_mhz", "GPU frequency in MHz", m.gpu_freq_mhz);
  gauge_any!(out, "gpu_scaled_ratio", "GPU frequency-scaled ratio (0–1)", m.gpu_scaled_ratio);
  gauge_any!(out, "gpu_usage_ratio", "DEPRECATED: use macmon_gpu_scaled_ratio", m.gpu_scaled_ratio);
  gauge_any!(out, "gpu_active_ratio", "GPU active residency ratio (not frequency-scaled, 0–1)", m.gpu_active_ratio);

  gauge_mac!(out, "cpu_power_watts", "CPU power consumption in Watts", m.cpu_power);
  gauge_mac!(out, "gpu_power_watts", "GPU power consumption in Watts", m.gpu_power);
  gauge_mac!(out, "ane_power_watts", "Apple Neural Engine power consumption in Watts", m.ane_power);
  gauge_mac!(out, "chip_power_watts", "Chip power consumption in Watts", m.chip_power);
  gauge_mac!(out, "all_power_watts", "DEPRECATED: use macmon_chip_power_watts", m.all_power);
  gauge_mac!(out, "sys_power_watts", "Total system power consumption in Watts", m.sys_power);
  gauge_mac!(out, "ram_power_watts", "RAM power consumption in Watts", m.ram_power);
  gauge_mac!(out, "dcs_power_watts", "DCS power consumption in Watts", ?m.dcs_power);
  gauge_mac!(out, "media_power_watts", "Video encoder and image processor power consumption in Watts", ?m.media_power);
  gauge_mac!(out, "gpu_ram_power_watts", "DEPRECATED: GPU RAM power consumption in Watts", m.gpu_ram_power);
  gauge_mac!(out, "dc_in_power_watts", "Power adapter input in Watts", ?m.dc_in_power);
  gauge_mac!(out, "display_power_watts", "Built-in display backlight power in Watts", ?m.display_power);

  gauge_any!(out, "gpu_memory_alloc_bytes", "System memory allocated by the GPU in bytes", ?m.gpu_mem_alloc);
  gauge_any!(out, "gpu_memory_in_use_bytes", "System memory in use by the GPU in bytes", ?m.gpu_mem_in_use);

  if !m.fans.is_empty() {
    gauge_head!(out, "fan_speed_rpm", "Fan speed in revolutions per minute");
    let fan_speed_rpm = metric_name!("fan_speed_rpm");
    for fan in &m.fans {
      let fan_name = escape_label_value(&fan.name);
      out.push_str(&format!("{fan_speed_rpm}{{{l},fan=\"{fan_name}\"}} {}\n", fan.rpm));
    }
    out.push('\n');
  }
  out
}

/// Process metrics of `--processes`: a series per process with its `pid` and `name`, as the TUI
/// columns show them; POWER in two parts, CPU power only for processes with an energy counter.
/// Power is left out in a VM, as the power gauges of the chip are.
fn procs_to_prometheus(procs: &[ProcInfo], soc: &SocInfo) -> String {
  type Read = fn(&ProcInfo) -> Option<String>;
  #[rustfmt::skip]
  let metrics: [(&str, &str, &str, Read); 6] = [
    ("cpu_percent", "gauge", "Process CPU usage in percent, 100 is one busy core", |p| Some(p.cpu_pct.to_string())),
    ("cpu_seconds_total", "counter", "Process user and system CPU time in seconds", |p| Some((p.cpu_time_ns as f64 / 1e9).to_string())),
    ("memory_bytes", "gauge", "Process memory in bytes: physical footprint of own processes, resident size of others", |p| Some(p.mem_bytes.to_string())),
    ("gpu_percent", "gauge", "Share of the interval the GPU spent on the process in percent", |p| Some(p.gpu_pct.to_string())),
    ("power_watts", "gauge", "Process CPU power in Watts, own processes only", |p| p.cpu_power_w.map(|x| x.to_string())),
    ("gpu_power_watts", "gauge", "Process share of the GPU power in Watts, split by GPU time", |p| Some(p.gpu_power_w.to_string())),
  ];

  let chip = escape_label_value(&soc.chip_name);
  let mut out = String::new();
  for (name, kind, help, read) in metrics {
    let rows: Vec<_> = procs.iter().filter_map(|p| read(p).map(|x| (p, x))).collect();
    if rows.is_empty() || (soc.vm && name.ends_with("_watts")) {
      continue;
    }

    let name = format!("macmon_process_{name}");
    out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} {kind}\n"));
    for (p, x) in rows {
      let proc_name = escape_label_value(&p.name);
      out.push_str(&format!(
        "{name}{{chip=\"{chip}\",pid=\"{}\",name=\"{proc_name}\"}} {x}\n",
        p.pid
      ));
    }
    out.push('\n');
  }
  out
}

fn to_json(m: &Metrics, soc: &SocInfo) -> String {
  let mut doc = metrics_to_json_value(m).unwrap_or_default();
  doc["soc"] = serde_json::to_value(soc).unwrap_or_default();
  doc["timestamp"] = serde_json::to_value(chrono::Utc::now().to_rfc3339()).unwrap_or_default();
  serde_json::to_string(&doc).unwrap_or_default()
}

fn read_path(stream: &mut TcpStream) -> Option<String> {
  let mut buf = [0u8; 2048];
  let n = stream.read(&mut buf).ok()?;
  let text = std::str::from_utf8(&buf[..n]).ok()?;
  let path = text.lines().next()?.split_whitespace().nth(1)?;
  Some(path.split('?').next().unwrap_or(path).to_string())
}

fn write_response(stream: &mut TcpStream, status: u16, content_type: &str, body: String) {
  let status_text = match status {
    200 => "OK",
    404 => "Not Found",
    503 => "Service Unavailable",
    _ => "OK",
  };
  let _ = stream.write_all(
    format!(
      "HTTP/1.1 {status} {status_text}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
      body.len()
    )
    .as_bytes(),
  );
}

fn serve_url(host: &str, port: u16) -> String {
  let host = if host.contains(':') && !host.starts_with('[') {
    format!("[{host}]")
  } else {
    host.to_string()
  };

  format!("http://{host}:{port}")
}

fn escape_xml(value: &str) -> String {
  value
    .replace('&', "&amp;")
    .replace('<', "&lt;")
    .replace('>', "&gt;")
    .replace('"', "&quot;")
    .replace('\'', "&apos;")
}

fn handle_conn(mut stream: TcpStream, shared: SharedMetrics, soc: Arc<SocInfo>) {
  let path = match read_path(&mut stream) {
    Some(p) => p,
    None => return,
  };

  if path == "/" {
    write_response(&mut stream, 200, "application/json", r#"{}"#.to_string());
    return;
  }

  let lock = shared.read().unwrap();

  let Some((m, procs)) = lock.as_ref() else {
    drop(lock);
    write_response(&mut stream, 503, "application/json", r#"{"error":"no data yet"}"#.to_string());
    return;
  };

  match path.as_str() {
    "/json" => {
      let body = to_json(m, &soc);
      drop(lock);
      write_response(&mut stream, 200, "application/json", body);
    }
    "/metrics" => {
      let body = to_prometheus(m, &soc) + &procs_to_prometheus(procs, &soc);
      drop(lock);
      write_response(&mut stream, 200, "text/plain; version=0.0.4; charset=utf-8", body);
    }
    _ => {
      drop(lock);
      write_response(&mut stream, 404, "application/json", r#"{"error":"not found"}"#.to_string());
    }
  }
}

const MAX_CONNECTIONS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Releases admission on normal completion, setup failure, or worker creation failure.
struct ConnectionPermit(Arc<AtomicUsize>);

impl Drop for ConnectionPermit {
  fn drop(&mut self) {
    self.0.fetch_sub(1, Ordering::Relaxed);
  }
}

fn spawn_connection(
  stream: TcpStream,
  shared: SharedMetrics,
  soc: Arc<SocInfo>,
  active: &Arc<AtomicUsize>,
  timeout: Duration,
) -> std::io::Result<bool> {
  if active
    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| (n < MAX_CONNECTIONS).then_some(n + 1))
    .is_err()
  {
    return Ok(false); // drop the socket before allocating another worker
  }
  let permit = ConnectionPermit(Arc::clone(active));
  stream.set_read_timeout(Some(timeout))?;
  stream.set_write_timeout(Some(timeout))?;
  thread::Builder::new().spawn(move || {
    let _permit = permit;
    handle_conn(stream, shared, soc);
  })?;
  Ok(true)
}

pub fn run(host: &str, port: u16, shared: SharedMetrics, soc: Arc<SocInfo>) -> WithError<()> {
  let listener = TcpListener::bind((host, port))?;
  eprintln!("macmon serving on http://{}", listener.local_addr()?);
  eprintln!("  GET /json    → JSON metrics");
  eprintln!("  GET /metrics → Prometheus format");

  let active = Arc::new(AtomicUsize::new(0));
  for stream in listener.incoming() {
    let stream = match stream {
      Ok(stream) => stream,
      Err(e) => {
        eprintln!("HTTP accept error: {e}");
        thread::sleep(Duration::from_millis(100));
        continue;
      }
    };
    if let Err(e) =
      spawn_connection(stream, Arc::clone(&shared), Arc::clone(&soc), &active, IO_TIMEOUT)
    {
      eprintln!("HTTP worker error: {e}");
      thread::sleep(Duration::from_millis(100));
    }
  }

  Ok(())
}

// MARK: launchd

/// `--interval` goes in only when it isn't the default, so a default install writes the same plist
/// as before.
fn plist_text(
  bin: &str,
  host: &str,
  port: u16,
  interval: u32,
  procs: Option<&str>,
  user: Option<&str>,
) -> String {
  let bin = escape_xml(bin);
  let host_xml = escape_xml(host);
  let interval = (interval != DEFAULT_INTERVAL)
    .then(|| format!("    <string>--interval</string>\n    <string>{interval}</string>\n"));
  let interval = interval.unwrap_or_default();
  let procs = procs.map(escape_xml);
  let procs =
    procs.map(|x| format!("    <string>--processes</string>\n    <string>{x}</string>\n"));
  let procs = procs.unwrap_or_default();
  let user = user.map(escape_xml);
  let user = user.map(|x| format!("  <key>UserName</key>\n  <string>{x}</string>\n"));
  let user = user.unwrap_or_default();

  format!(
    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.macmon</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>serve</string>
    <string>--host</string>
    <string>{host_xml}</string>
    <string>--port</string>
    <string>{port}</string>
{interval}{procs}  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
{user}</dict>
</plist>
"#
  )
}

fn agent_path(home: &str) -> String {
  format!("{home}/Library/LaunchAgents/com.macmon.plist")
}

fn is_root() -> bool {
  unsafe { libc::geteuid() == 0 }
}

/// A plain root shell has no SUDO_USER, or has root in it: a daemon must never run as root.
fn daemon_user(sudo_user: Option<String>) -> Option<String> {
  sudo_user.filter(|x| !x.is_empty() && x != "root")
}

/// HOME can't tell: sudo may keep the caller's or set root's.
fn user_info(user: &str) -> Option<(u32, String)> {
  let name = CString::new(user).ok()?;

  let pw = unsafe { libc::getpwnam(name.as_ptr()) };
  if pw.is_null() {
    return None;
  }

  let dir = unsafe { CStr::from_ptr((*pw).pw_dir) };
  Some((unsafe { (*pw).pw_uid }, dir.to_string_lossy().into_owned()))
}

/// Bootout fails when it isn't loaded, which is fine; loaded over SSH it sits in user/<uid>.
fn remove_agent(uid: u32, home: &str) -> std::io::Result<bool> {
  for domain in ["gui", "user"] {
    let target = format!("{domain}/{uid}/com.macmon");
    let _ = Command::new("launchctl").args(["bootout", &target]).output();
  }

  let path = agent_path(home);
  let found = Path::new(&path).exists();
  if found {
    std::fs::remove_file(&path)?;
  }

  Ok(found)
}

pub fn install_agent(host: &str, port: u16, interval: u32, procs: Option<&str>) -> WithError<()> {
  if is_root() {
    return Err("the macmon agent belongs to your user, run without sudo".into());
  }

  if Path::new(DAEMON_PATH).exists() {
    return Err(
      "only one macmon service at a time, first run: sudo macmon serve --uninstall".into(),
    );
  }

  let home = std::env::var("HOME")?;
  let path = agent_path(&home);

  let bin = std::env::current_exe()?;
  let plist = plist_text(&bin.to_string_lossy(), host, port, interval, procs, None);

  std::fs::create_dir_all(format!("{home}/Library/LaunchAgents"))?;
  remove_agent(unsafe { libc::getuid() }, &home)?;

  std::fs::write(&path, plist)?;
  Command::new("launchctl").args(["load", &path]).status()?;
  eprintln!("macmon service installed: {path}");
  eprintln!("configured to serve on {}", serve_url(host, port));

  Ok(())
}

pub fn install_daemon(host: &str, port: u16, interval: u32, procs: Option<&str>) -> WithError<()> {
  if !is_root() {
    return Err("installing needs sudo, or --agent to start at login without it".into());
  }

  let Some(user) = daemon_user(std::env::var("SUDO_USER").ok()) else {
    return Err("the macmon daemon must not run as root, use sudo from your account".into());
  };

  let bin = std::env::current_exe()?;
  let plist = plist_text(&bin.to_string_lossy(), host, port, interval, procs, Some(&user));
  std::fs::write(DAEMON_PATH, plist)?;

  let _ = Command::new("launchctl").args(["bootout", DAEMON_TARGET]).output();

  // right after bootout launchd may still be removing the old service
  let mut cmd = Command::new("launchctl");
  cmd.args(["bootstrap", "system", DAEMON_PATH]);

  let mut up = false;
  for _ in 0..6 {
    up = cmd.output()?.status.success();
    if up {
      break;
    }

    thread::sleep(Duration::from_millis(500));
  }

  if !up && !cmd.status()?.success() {
    return Err(format!("launchctl bootstrap failed, {DAEMON_PATH} stays for next boot").into());
  }

  eprintln!("macmon service installed: {DAEMON_PATH}, runs as {user}");
  eprintln!("configured to serve on {}", serve_url(host, port));

  // after the daemon is up, so a failed install keeps the agent; launchd retries the port meanwhile
  match user_info(&user).map(|(uid, home)| remove_agent(uid, &home)) {
    Some(Ok(true)) => eprintln!("macmon agent of {user} removed"),
    Some(Err(e)) => eprintln!("macmon agent of {user} not removed: {e}"),
    _ => {}
  }

  Ok(())
}

pub fn uninstall() -> WithError<()> {
  let daemon = Path::new(DAEMON_PATH).exists();

  if daemon && is_root() {
    let _ = Command::new("launchctl").args(["bootout", DAEMON_TARGET]).output();
    std::fs::remove_file(DAEMON_PATH)?;
  }

  let owner = match is_root() {
    true => daemon_user(std::env::var("SUDO_USER").ok()).and_then(|x| user_info(&x)),
    false => Some((unsafe { libc::getuid() }, std::env::var("HOME")?)),
  };

  let agent = owner.map(|(uid, home)| remove_agent(uid, &home)).transpose()?.unwrap_or(false);

  if daemon && !is_root() {
    return Err("the macmon daemon needs root, run: sudo macmon serve --uninstall".into());
  }

  if !daemon && !agent {
    return Err("the macmon service is not installed".into());
  }

  eprintln!("macmon service uninstalled");

  Ok(())
}

#[cfg(test)]
mod tests {
  use macmon::{CpuTierMetrics, Metrics, SocInfo};

  use super::{
    daemon_user, escape_label_value, escape_xml, plist_text, procs_to_prometheus, serve_url,
    to_json, to_prometheus,
  };
  use crate::procs::ProcInfo;

  #[test]
  fn rejects_connections_above_the_worker_limit() {
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, RwLock};
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let active = Arc::new(AtomicUsize::new(0));
    let shared = Arc::new(RwLock::new(Some((Metrics::default(), vec![]))));
    let soc = Arc::new(SocInfo::default());
    let mut clients = Vec::new();
    // Keep all admitted clients connected until the excess connection is closed.
    for _ in 0..super::MAX_CONNECTIONS {
      let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
      let (stream, _) = listener.accept().unwrap();
      assert!(
        super::spawn_connection(
          stream,
          Arc::clone(&shared),
          Arc::clone(&soc),
          &active,
          Duration::from_secs(30),
        )
        .unwrap()
      );
      clients.push(client);
    }
    assert_eq!(active.load(Ordering::Relaxed), super::MAX_CONNECTIONS);
    let mut excess = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (stream, _) = listener.accept().unwrap();
    assert!(
      !super::spawn_connection(
        stream,
        Arc::clone(&shared),
        Arc::clone(&soc),
        &active,
        Duration::from_secs(30),
      )
      .unwrap()
    );
    excess.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    assert_eq!(excess.read(&mut [0u8; 1]).unwrap(), 0);
  }

  const AGENT_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.macmon</string>
  <key>ProgramArguments</key>
  <array>
    <string>/opt/homebrew/bin/macmon</string>
    <string>serve</string>
    <string>--host</string>
    <string>0.0.0.0</string>
    <string>--port</string>
    <string>9090</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
</dict>
</plist>
"#;

  #[test]
  fn optional_power_is_null_without_a_source() {
    let metrics = Metrics { dcs_power: Some(0.25), dc_in_power: Some(10.0), ..Default::default() };
    let json = to_json(&metrics, &SocInfo::default());
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!((&json["dcs_power"], &json["media_power"]), (&0.25.into(), &().into()));
    assert_eq!((&json["dc_in_power"], &json["display_power"]), (&10.0.into(), &().into()));
    let output = to_prometheus(&metrics, &SocInfo::default());
    assert!(output.contains("macmon_dcs_power_watts{chip=\"\"} 0.25\n"));
    assert!(output.contains("macmon_dc_in_power_watts{chip=\"\"} 10\n"));
    assert!(!output.contains("macmon_media_") && !output.contains("macmon_display_"));
  }

  #[test]
  fn unavailable_temperature_has_no_prometheus_gauge() {
    let mut metrics = Metrics::default();
    metrics.temp.cpu_temp_avg = Some(45.0);
    let output = to_prometheus(&metrics, &SocInfo::default());
    assert!(output.contains("macmon_cpu_temp_celsius{chip=\"\"} 45"));
    assert!(!output.contains("macmon_gpu_temp_celsius"));
    assert!(output.contains("macmon_gpu_freq_mhz"));
  }

  #[test]
  fn memory_pressure_gauge_only_with_a_value() {
    let mut metrics = Metrics::default();
    let output = to_prometheus(&metrics, &SocInfo::default());
    assert!(!output.contains("macmon_memory_pressure_"));

    metrics.memory.pressure_level = Some(1);
    metrics.memory.pressure_percent = Some(25);
    let output = to_prometheus(&metrics, &SocInfo::default());
    assert!(output.contains("# TYPE macmon_memory_pressure_level gauge\n"));
    assert!(output.contains("macmon_memory_pressure_level{chip=\"\"} 1\n"));
    assert!(output.contains("# TYPE macmon_memory_pressure_percent gauge\n"));
    assert!(output.contains("macmon_memory_pressure_percent{chip=\"\"} 25\n"));
  }

  #[test]
  fn memory_split_only_with_a_value() {
    let json = |metrics: &Metrics| -> serde_json::Value {
      serde_json::from_str(&to_json(metrics, &SocInfo::default())).unwrap()
    };
    let mut metrics = Metrics::default();
    let output = to_prometheus(&metrics, &SocInfo::default());
    assert!(!output.contains("_wired_") && !output.contains("_compressed_"));
    assert_eq!(json(&metrics)["memory"]["ram_wired"], serde_json::Value::Null);

    (metrics.memory.ram_wired, metrics.memory.ram_compressed) = (Some(3 << 30), Some(1 << 30));
    let output = to_prometheus(&metrics, &SocInfo::default());
    assert!(output.contains("macmon_memory_ram_wired_bytes{chip=\"\"} 3221225472\n"));
    assert!(output.contains("macmon_memory_ram_compressed_bytes{chip=\"\"} 1073741824\n"));
    assert_eq!(json(&metrics)["memory"]["ram_compressed"], serde_json::json!(1 << 30));
  }

  #[test]
  fn net_and_disk_gauges_only_with_a_value() {
    let mut metrics = Metrics::default();
    let output = to_prometheus(&metrics, &SocInfo::default());
    assert!(!output.contains("macmon_net_") && !output.contains("macmon_disk_"));

    metrics.net_in = Some(1000);
    metrics.disk_write = Some(2000);
    metrics.disk_free = Some(3000);
    let output = to_prometheus(&metrics, &SocInfo::default());
    assert!(output.contains("macmon_net_in_bytes_per_second{chip=\"\"} 1000\n"));
    assert!(output.contains("macmon_disk_write_bytes_per_second{chip=\"\"} 2000\n"));
    assert!(output.contains("macmon_disk_free_bytes{chip=\"\"} 3000\n"));
    assert!(!output.contains("macmon_disk_total"));
    assert!(!output.contains("macmon_net_out") && !output.contains("macmon_disk_read"));
  }

  #[test]
  fn net_and_disk_in_json_are_numbers_or_null() {
    let metrics = Metrics { net_out: Some(1000), ..Default::default() };
    let json = to_json(&metrics, &SocInfo::default());
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(json.get("net_in"), Some(&serde_json::Value::Null));
    assert_eq!(json.get("net_out"), Some(&serde_json::json!(1000)));
    assert_eq!(json.get("disk_read"), Some(&serde_json::Value::Null));
  }

  #[test]
  fn uptime_and_battery_gauges_only_with_a_value() {
    let mut metrics = Metrics::default();
    let output = to_prometheus(&metrics, &SocInfo::default());
    for name in ["uptime", "battery"] {
      assert!(!output.contains(&format!("macmon_{name}")), "{name}");
    }

    metrics.uptime = Some(3600);
    (metrics.battery_percent, metrics.battery_charging) = (Some(87), Some(true));
    metrics.battery_plugged = Some(false);
    (metrics.battery_cycles, metrics.battery_capacity_mah) = (Some(678), Some(3943));
    metrics.battery_design_capacity_mah = Some(5103);
    (metrics.battery_design_cycles, metrics.adapter_watts) = (Some(1000), Some(58));
    let output = to_prometheus(&metrics, &SocInfo::default());
    for line in [
      "macmon_uptime_seconds{chip=\"\"} 3600\n",
      "macmon_battery_percent{chip=\"\"} 87\n",
      "macmon_battery_charging{chip=\"\"} 1\n",
      "macmon_battery_plugged{chip=\"\"} 0\n",
      "macmon_battery_cycles{chip=\"\"} 678\n",
      "macmon_battery_capacity_mah{chip=\"\"} 3943\n",
      "macmon_battery_design_capacity_mah{chip=\"\"} 5103\n",
      "macmon_battery_design_cycles{chip=\"\"} 1000\n",
      "macmon_adapter_watts{chip=\"\"} 58\n",
    ] {
      assert!(output.contains(line), "{line}");
    }
  }

  #[test]
  fn uptime_and_battery_in_json_are_values_or_null() {
    let null = Some(serde_json::Value::Null);
    let fields = |metrics: &Metrics| {
      let json = to_json(metrics, &SocInfo::default());
      let json: serde_json::Value = serde_json::from_str(&json).unwrap();
      ["uptime", "battery_percent", "battery_charging", "battery_plugged"]
        .map(|x| json.get(x).cloned())
    };
    assert_eq!(fields(&Metrics::default()), [null.clone(), null.clone(), null.clone(), null]);

    let metrics = Metrics {
      uptime: Some(3600),
      battery_percent: Some(87),
      battery_charging: Some(false),
      battery_plugged: Some(true),
      ..Default::default()
    };
    let values = [
      serde_json::json!(3600),
      serde_json::json!(87),
      serde_json::json!(false),
      serde_json::json!(true),
    ];
    assert_eq!(fields(&metrics), values.map(Some));
  }

  #[test]
  fn memory_pressure_in_json_is_a_number_or_null() {
    let mut metrics = Metrics::default();
    let fields = |metrics: &Metrics| {
      let json = to_json(metrics, &SocInfo::default());
      let json: serde_json::Value = serde_json::from_str(&json).unwrap();
      ["pressure_level", "pressure_percent"].map(|x| json["memory"].get(x).cloned())
    };
    assert_eq!(fields(&metrics), [Some(serde_json::Value::Null), Some(serde_json::Value::Null)]);

    metrics.memory.pressure_level = Some(2);
    metrics.memory.pressure_percent = Some(59);
    assert_eq!(fields(&metrics), [Some(serde_json::json!(2)), Some(serde_json::json!(59))]);
  }

  #[test]
  fn a_vm_has_no_power_and_frequency_gauges() {
    let tier = CpuTierMetrics { label: "_".into(), ..Default::default() };
    let metrics = Metrics { cpu_tiers: vec![tier], ..Default::default() };
    let types = |vm| {
      let soc = SocInfo { vm, ..Default::default() };
      let output = to_prometheus(&metrics, &soc);
      let types = output.lines().filter_map(|x| x.strip_prefix("# TYPE macmon_"));
      types.map(|x| x.trim_end_matches(" gauge").to_string()).collect::<Vec<_>>()
    };

    // a Mac: every gauge, in the same order
    let power = ["cpu", "gpu", "ane", "chip", "all", "sys", "ram", "gpu_ram"]
      .map(|x| format!("{x}_power_watts"));
    let freqs = ["ecpu_freq_mhz", "pcpu_freq_mhz", "cpu_tier_freq_mhz", "gpu_freq_mhz"];
    let mac = types(false);
    assert_eq!(mac.len(), 30, "{mac:?}"); // no temperature and fan gauges without readings
    assert!(power.iter().chain(&freqs.map(String::from)).all(|x| mac.contains(x)), "{mac:?}");

    // a VM: the same without the power and frequency gauges
    let expected = mac.iter().filter(|x| !power.contains(x) && !freqs.contains(&x.as_str()));
    assert_eq!(types(true), expected.cloned().collect::<Vec<_>>());
  }

  #[test]
  fn gpu_memory_gauges_only_with_a_value() {
    let mut metrics = Metrics::default();
    assert!(!to_prometheus(&metrics, &SocInfo::default()).contains("macmon_gpu_memory_"));

    (metrics.gpu_mem_alloc, metrics.gpu_mem_in_use) = (Some(2000), Some(1000));
    let output = to_prometheus(&metrics, &SocInfo::default());
    assert!(output.contains("macmon_gpu_memory_alloc_bytes{chip=\"\"} 2000\n"));
    assert!(output.contains("macmon_gpu_memory_in_use_bytes{chip=\"\"} 1000\n"));
  }

  #[test]
  fn cpu_tier_gauges_have_a_series_per_tier() {
    let tier = |label: &str, freq_mhz| CpuTierMetrics {
      label: label.into(),
      freq_mhz,
      ..Default::default()
    };
    let metrics =
      Metrics { cpu_tiers: vec![tier("E", 1800), tier("P", 3200)], ..Default::default() };
    let output = to_prometheus(&metrics, &SocInfo::default());
    assert!(output.contains("macmon_cpu_tier_freq_mhz{chip=\"\",tier=\"E\"} 1800\n"));
    assert!(output.contains("macmon_cpu_tier_freq_mhz{chip=\"\",tier=\"P\"} 3200\n"));
    assert_eq!(output.matches("# TYPE macmon_cpu_tier_active_ratio gauge").count(), 1);

    let output = to_prometheus(&Metrics::default(), &SocInfo::default());
    assert!(!output.contains("# TYPE macmon_cpu_tier_"));
  }

  #[test]
  fn agent_plist_stays_the_same() {
    let plist = plist_text("/opt/homebrew/bin/macmon", "0.0.0.0", 9090, 1000, None, None);
    assert_eq!(plist, AGENT_PLIST);
  }

  #[test]
  fn daemon_plist_names_its_user() {
    let user = "  <key>UserName</key>\n  <string>a&amp;b</string>\n";
    let expected = AGENT_PLIST.replace("</dict>", &format!("{user}</dict>"));
    assert_eq!(
      plist_text("/opt/homebrew/bin/macmon", "0.0.0.0", 9090, 1000, None, Some("a&b")),
      expected
    );
  }

  #[test]
  fn plist_keeps_the_process_query() {
    let procs = "    <string>--processes</string>\n    <string>gpu:&gt;0</string>\n";
    let expected = AGENT_PLIST.replace("  </array>", &format!("{procs}  </array>"));
    let plist = plist_text("/opt/homebrew/bin/macmon", "0.0.0.0", 9090, 1000, Some("gpu:>0"), None);
    assert_eq!(plist, expected);
  }

  #[test]
  fn plist_keeps_the_interval() {
    let interval = "    <string>--interval</string>\n    <string>5000</string>\n";
    let procs = "    <string>--processes</string>\n    <string>llama</string>\n";
    let expected = AGENT_PLIST.replace("  </array>", &format!("{interval}{procs}  </array>"));
    let plist = plist_text("/opt/homebrew/bin/macmon", "0.0.0.0", 9090, 5000, Some("llama"), None);
    assert_eq!(plist, expected);
  }

  #[test]
  fn process_series_per_process_with_power_only_when_known() {
    let proc = |pid, name: &str, cpu_power_w| ProcInfo {
      pid,
      name: name.into(),
      path: String::new(),
      app: None,
      user: String::new(),
      cpu_pct: 12.5,
      cpu_time_ns: 1_500_000_000,
      mem_bytes: 2048,
      cpu_power_w,
      gpu_power_w: 0.5,
      gpu_pct: 50.0,
      disk_bps: Some(4096),
      net_bps: Some(1024),
      started: None,
    };
    let procs = [proc(42, "llama-server", Some(1.25)), proc(7, "a\"b", None)];
    let output = procs_to_prometheus(&procs, &SocInfo::default());
    assert!(output.contains("# TYPE macmon_process_cpu_seconds_total counter\n"));
    assert!(
      output
        .contains("macmon_process_cpu_percent{chip=\"\",pid=\"42\",name=\"llama-server\"} 12.5\n")
    );
    assert!(output.contains(
      "macmon_process_cpu_seconds_total{chip=\"\",pid=\"42\",name=\"llama-server\"} 1.5\n"
    ));
    assert!(
      output.contains("macmon_process_memory_bytes{chip=\"\",pid=\"7\",name=\"a\\\"b\"} 2048\n")
    );
    assert!(
      output.contains("macmon_process_gpu_percent{chip=\"\",pid=\"7\",name=\"a\\\"b\"} 50\n")
    );
    assert!(
      output
        .contains("macmon_process_power_watts{chip=\"\",pid=\"42\",name=\"llama-server\"} 1.25\n")
    );
    assert!(!output.contains("macmon_process_power_watts{chip=\"\",pid=\"7\""));
    assert!(
      output.contains("macmon_process_gpu_power_watts{chip=\"\",pid=\"7\",name=\"a\\\"b\"} 0.5\n")
    );
    // the DISK and NET columns of the TUI aren't exported
    assert_eq!(output.matches("# TYPE").count(), 6, "{output}");

    // no power in a VM, as for the chip
    let vm = procs_to_prometheus(&procs, &SocInfo { vm: true, ..SocInfo::default() });
    assert!(vm.contains("macmon_process_cpu_percent") && !vm.contains("_watts"), "{vm}");

    assert_eq!(procs_to_prometheus(&[], &SocInfo::default()), "");
  }

  #[test]
  fn daemon_needs_a_non_root_sudo_user() {
    assert_eq!(daemon_user(Some("user".into())), Some("user".into()));

    for value in [None, Some(String::new()), Some("root".into())] {
      assert_eq!(daemon_user(value), None);
    }
  }

  #[test]
  fn formats_serving_urls() {
    assert_eq!(serve_url("127.0.0.1", 9090), "http://127.0.0.1:9090");
    assert_eq!(serve_url("0.0.0.0", 9090), "http://0.0.0.0:9090");
    assert_eq!(serve_url("::", 9090), "http://[::]:9090");
    assert_eq!(serve_url("::1", 9090), "http://[::1]:9090");
  }

  #[test]
  fn escapes_xml_values() {
    assert_eq!(escape_xml(r#"<host>&"'host"#), "&lt;host&gt;&amp;&quot;&apos;host");
  }

  #[test]
  fn escapes_prometheus_label_values() {
    assert_eq!(escape_label_value("Mac\\Book\n\"Pro\""), r#"Mac\\Book\n\"Pro\""#);
  }

  #[test]
  fn includes_usage_fields_in_json() {
    let json: serde_json::Value =
      serde_json::from_str(&to_json(&Metrics::default(), &SocInfo::default())).unwrap();

    for field in ["cpu_tiers", "cpu_usage_pct", "ecpu_usage", "pcpu_usage", "gpu_usage"] {
      assert!(json.get(field).is_some(), "missing {field}");
    }
  }
}
