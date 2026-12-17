//! Diagnostic report used by the `macmon debug` command.

use std::collections::BTreeMap;
use std::time::Duration;

use core_foundation::base::{CFRelease, CFShow};

use crate::fallback::is_pmp_cpu_channel;
use crate::shared::{
  ioreport_channels_filter, is_clpc_energy_channel, is_pmp_ane_channel, is_pmp_mem_channel,
};
use crate::sources::{
  HwInfo, IOHIDSensors, IOReport, IOServiceIterator, SMC, battery, cfdict_data, cfdict_keys,
  cfio_get_props, cfio_get_residencies, cfio_integer_value, cfio_watts, cpu_cluster_types,
  disk_bytes, disk_space, get_dvfs_mhz, gpu_memory, hw_from_profiler_report, hw_native,
  is_pmgr_node, libc_swap, mac_name, memory_pressure_level, memory_pressure_percent,
  memory_pressure_raw, memory_status_raw, net_bytes, profiler_report, ram, sysctl_str, sysctl_u32,
  uptime_secs,
};

type WithError<T> = Result<T, Box<dyn std::error::Error>>;

fn debug_channels(group: &str, subgroup: &str, channel: &str, unit: &str) -> bool {
  group == "Energy Model"
    || group == "Energy Counters"
    || group == "CPU Stats"
    || group == "GPU Stats"
    || is_pmp_ane_channel(group, subgroup, channel, unit)
    || is_pmp_mem_channel(group, subgroup, channel, unit)
    || is_clpc_energy_channel(group, subgroup, channel, unit)
    || is_pmp_cpu_channel(group, subgroup, channel)
}

fn print_divider(msg: &str) {
  if msg.is_empty() {
    println!("{}", "-".repeat(80));
    return;
  }

  let len = 80 - msg.len() - 2 - 3;
  println!("\n--- {} {}", msg, "-".repeat(len));
}

// Native and Profiler side by side; `-` in the column of the one that failed.
fn print_hw(native: Option<&HwInfo>, profiler: Option<&HwInfo>) {
  println!("{:<8} {:<24} Profiler (deprecated)", "", "Native");
  let row = |name: &str, value: fn(&HwInfo) -> String| {
    let cell = |hw: Option<&HwInfo>| hw.map_or("-".into(), value);
    println!("{name:<8} {:<24} {}", cell(native), cell(profiler));
  };
  row("Chip", |x| x.chip_name.clone());
  row("Model", |x| x.mac_model.clone());
  row("Memory", |x| format!("{} GB", x.memory_gb));
  row("CPU", |x| {
    x.cpu_tiers.iter().map(|(n, label)| format!("{n}{label}")).collect::<Vec<_>>().join(" + ")
  });
  row("GPU", |x| format!("{} cores", x.gpu_cores));
}

// `E x6, M x4, P x2` for the cluster-type of each CPU core.
fn cluster_type_counts(types: &[String]) -> String {
  let mut counts = BTreeMap::<&str, usize>::new();
  for x in types {
    *counts.entry(x).or_default() += 1;
  }
  if counts.is_empty() {
    return "-".into();
  }
  counts.iter().map(|(x, n)| format!("{x} x{n}")).collect::<Vec<_>>().join(", ")
}

// CPU clusters of `acc-clusters` (M5+) with their voltage-states tables, as (table, cluster type)
// and as raw 8-byte entries.
fn acc_clusters_text(data: &[u8]) -> (String, String) {
  let chunks = data.as_chunks::<8>().0;
  let clusters = chunks.iter().map(|x| format!("voltage-states{}-sram type {}", x[0], x[1]));
  let raw = chunks.iter().map(|x| x.map(|b| format!("{b:02x}")).concat());
  (clusters.collect::<Vec<_>>().join(", "), raw.collect::<Vec<_>>().join(" "))
}

// `level=0 (sysctl 1)` for the sysctl value `raw` of the memory pressure, read with `value`.
fn pressure_text(name: &str, raw: Option<u32>, value: fn(u32) -> Option<u8>) -> String {
  let Some(raw) = raw else { return format!("{name} not found") };
  match value(raw) {
    Some(x) => format!("{name}={x} (sysctl {raw})"),
    None => format!("{name} unknown (sysctl {raw})"),
  }
}

pub fn print_debug() -> WithError<()> {
  let os_ver = sysctl_str("kern.osproductversion").unwrap_or("Unknown".into());
  let os_build = sysctl_str("kern.osversion").unwrap_or("Unknown".into());
  println!("macmon {} | OS: macOS {os_ver} ({os_build})", env!("CARGO_PKG_VERSION"));

  print_divider("Hardware");
  let report = profiler_report();
  let profiler = report.as_ref().map(hw_from_profiler_report);
  let native = hw_native();
  print_hw(native.as_ref().ok(), profiler.as_ref().ok());
  if let Err(err) = &native {
    println!("Native: error={err}");
  }
  if let Err(err) = &profiler {
    println!("Profiler: error={err}");
  }

  // Inputs of the CPU rows (perflevels for Native, number_processors for Profiler), and the
  // IORegistry core types as an independent reference
  print_divider("CPU topology");
  let nperflevels = sysctl_u32("hw.nperflevels");
  println!("{:<18} {}", "hw.nperflevels", nperflevels.map_or("-".into(), |x| x.to_string()));
  for i in 0..nperflevels.unwrap_or(0) {
    let name = sysctl_str(&format!("hw.perflevel{i}.name")).unwrap_or("-".into());
    let cores = sysctl_u32(&format!("hw.perflevel{i}.physicalcpu"));
    let cores = cores.map_or("-".into(), |x| x.to_string());
    println!("{:<18} {name} x{cores}", format!("hw.perflevel{i}"));
  }
  match cpu_cluster_types() {
    Ok(types) => println!("{:<18} {}", "cluster-type", cluster_type_counts(&types)),
    Err(err) => println!("{:<18} error={err}", "cluster-type"),
  }
  // "proc 8:0:4:4", or a VM's core count
  let procs = report.as_ref().ok().map(|x| &x["SPHardwareDataType"][0]["number_processors"]);
  let procs =
    procs.filter(|x| !x.is_null()).map(|x| x.as_str().map_or(x.to_string(), String::from));
  println!("{:<18} {}", "number_processors", procs.as_deref().unwrap_or("-"));

  print_divider("Memory");
  match ram() {
    Ok([used, total, wired, compressed]) => {
      println!("RAM  used={used} bytes total={total} bytes");
      println!("RAM  wired={wired} bytes compressed={compressed} bytes");
    }
    Err(err) => println!("RAM  error={err}"),
  }
  match libc_swap() {
    Ok((used, total)) => println!("Swap used={used} bytes total={total} bytes"),
    Err(err) => println!("Swap error={err}"),
  }
  println!("Pressure {}", pressure_text("level", memory_pressure_raw(), memory_pressure_level));
  let percent = pressure_text("percent", memory_status_raw(), memory_pressure_percent);
  println!("Pressure {percent}");

  print_divider("System");
  println!("Network bytes in, out: {:?}", net_bytes());
  println!("Disk bytes read, written: {:?}", disk_bytes());
  println!("Disk bytes available, total: {:?}", disk_space());
  println!("Mac name: {:?}", mac_name());
  println!("Uptime seconds: {:?}", uptime_secs());
  println!("Battery: {:?}", battery());
  println!("GPU memory bytes allocated, in use: {:?}", gpu_memory());

  print_divider("AppleARMIODevice");
  print_section(print_pmgr());
  print_divider("IOReport");
  print_section(print_ioreport());
  print_section(print_smc());
  print_divider("IOHID");
  print_section(print_hid());
  Ok(())
}

/// The error of a section that failed; the report goes on with the next one.
fn print_section(result: WithError<()>) {
  if let Err(err) = result {
    println!("error={err}");
  }
}

fn print_pmgr() -> WithError<()> {
  let mut found = false;
  for (entry, name) in IOServiceIterator::new("AppleARMIODevice")? {
    if is_pmgr_node(&name) {
      found = true;
      println!("[{name}]");
      let item = cfio_get_props(entry, name)?;
      let mut keys = cfdict_keys(item);
      keys.sort();

      for key in keys {
        if !key.contains("voltage-states") {
          continue;
        }

        let Some((volts, freqs)) = get_dvfs_mhz(item, &key) else {
          println!("{:>32}: (not found)", key);
          continue;
        };
        let volts = volts.iter().map(|x| x.to_string()).collect::<Vec<String>>().join(" ");
        let freqs = freqs.iter().map(|x| x.to_string()).collect::<Vec<String>>().join(" ");
        println!("{:>32}: (v) {}", key, volts);
        println!("{:>32}: (f) {}", key, freqs);
      }

      if let Some(data) = cfdict_data(item, "acc-clusters") {
        let (clusters, raw) = acc_clusters_text(&data);
        println!("{:>32}: {clusters}", "acc-clusters");
        println!("{:>32}: (raw) {raw}", "acc-clusters");
      }

      unsafe { CFRelease(item as _) }
    }
  }
  if !found {
    println!("no pmgr node");
  }
  Ok(())
}

fn print_ioreport() -> WithError<()> {
  let dur = 100;
  let ior = IOReport::with_filter(Some(debug_channels))?.ok_or("no channels")?;
  for x in ior.get_sample(dur) {
    let subscribed = ioreport_channels_filter(&x.group, &x.subgroup, &x.channel, &x.unit);
    let msg = format!(
      "{} :: {} :: {} ({}{}) =",
      x.group,
      x.subgroup,
      x.channel,
      x.unit,
      if subscribed { ", subscribed" } else { "" }
    );
    match x.unit.as_str() {
      // CPU power histograms count "events" in each power bin
      u if u == "24Mticks" || is_pmp_cpu_channel(&x.group, &x.subgroup, &x.channel) => {
        println!("{msg} {:?}", cfio_get_residencies(x.item))
      }
      "mJ" | "uJ" | "nJ" => {
        println!("{msg} {:.2}W", cfio_watts(x.item, &x.unit, Duration::from_millis(dur))?)
      }
      "events" | "B" | "KiB" | "MiB" | "ns" | "us" | "ms" | "s" | "" => {
        println!("{msg} {} {}", cfio_integer_value(x.item), x.unit)
      }
      _ => {
        println!("{msg} {:?}", x.item);
        unsafe { CFShow(x.item as _) };
      }
    }
  }
  Ok(())
}

fn print_smc() -> WithError<()> {
  print_divider("SMC system sensors");
  let mut smc = SMC::new()?;
  let keys = smc.read_all_keys().unwrap_or(vec![]);
  // system total, power adapter input, power supply, display backlight, DRAM per die
  let dram = keys.iter().filter(|x| x.starts_with("PZD")).map(String::as_str);
  for key in ["PSTR", "PDTR", "PD0R", "PBwo", "PDBR"].into_iter().chain(dram) {
    match smc.read_float_val(key) {
      Ok(watts) => println!("{key}={watts:.2}W"),
      Err(err) => println!("{key} error={err}"),
    }
  }

  print_divider("SMC temp sensors");
  for key in &keys {
    if !key.starts_with("T") {
      continue;
    }

    let Ok(val) = smc.read_float_val(key) else { continue };
    // if val < 20.0 || val > 99.0 {
    //   continue;
    // }

    print!("{}={:04.1}  ", key, val);
  }

  println!(); // close previous line

  print_divider("SMC fan sensors");
  for key in &keys {
    let is_fan_key = key.len() == 4 && key.starts_with('F');
    let is_fan_id_key = key.len() == 4
      && key.starts_with('F')
      && key.as_bytes()[1].is_ascii_digit()
      && key.ends_with("ID");
    if !(is_fan_key || is_fan_id_key) {
      continue;
    }

    let ki = smc.read_key_info(key)?;
    let val = smc.read_val(key);
    if val.is_err() {
      continue;
    }

    let val = val.unwrap();
    println!("{} type={} size={} bytes={:?}", key, val.unit, ki.data_size, val.data);
  }
  Ok(())
}

fn print_hid() -> WithError<()> {
  let hid = IOHIDSensors::new()?;
  for (key, val) in hid.get_metrics() {
    println!("{:>32}: {:6.2}", key, val);
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::{acc_clusters_text, cluster_type_counts, pressure_text};
  use crate::sources::{memory_pressure_level, memory_pressure_percent};

  #[test]
  fn shows_acc_clusters() {
    // acc-clusters of an M5 Max (issue #47)
    let data = [0x16, 0, 0, 0, 0, 0, 0, 0, 0x17, 1, 0, 0, 0, 0, 0, 0, 0x05, 2, 0, 0, 0, 0, 0, 0];
    let (clusters, raw) = acc_clusters_text(&data);
    let expected =
      "voltage-states22-sram type 0, voltage-states23-sram type 1, voltage-states5-sram type 2";
    assert_eq!(clusters, expected);
    assert_eq!(raw, "1600000000000000 1701000000000000 0502000000000000");
  }

  #[test]
  fn shows_memory_pressure() {
    let level = |raw| pressure_text("level", raw, memory_pressure_level);
    assert_eq!(level(Some(4)), "level=2 (sysctl 4)");
    assert_eq!(level(Some(3)), "level unknown (sysctl 3)");
    assert_eq!(level(None), "level not found");

    let percent = |raw| pressure_text("percent", raw, memory_pressure_percent);
    assert_eq!(percent(Some(75)), "percent=25 (sysctl 75)");
    assert_eq!(percent(Some(101)), "percent unknown (sysctl 101)");
    assert_eq!(percent(None), "percent not found");
  }

  #[test]
  fn counts_cluster_types() {
    let types = |x: &str| x.chars().map(String::from).collect::<Vec<_>>();
    // cpu0-7 of this M2, and cpu0-11 of an M6 (exelban/stats#3668)
    assert_eq!(cluster_type_counts(&types("EEEEPPPP")), "E x4, P x4");
    assert_eq!(cluster_type_counts(&types("EEEEEEPPMMMM")), "E x6, M x4, P x2");
    assert_eq!(cluster_type_counts(&types("EE-")), "- x1, E x2");
    assert_eq!(cluster_type_counts(&[]), "-");
  }
}
