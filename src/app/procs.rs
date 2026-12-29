//! Per-process resource usage (CPU, memory, energy, disk).
//!
//! libproc reads the current user's processes. Other users' processes come from `/bin/ps`, which
//! has CPU time and RSS but no energy counter and costs more than the rest, so it runs less often
//! than the samples. GPU time of every process comes from the GPU's user clients in the IORegistry.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use core_foundation::array::CFArray;
use core_foundation::base::{CFAllocatorRef, CFType, CFTypeRef, TCFType, kCFAllocatorDefault};
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};

const RUSAGE_INFO_V4: c_int = 4;
const RUSAGE_INFO_V6: c_int = 6;

/// `ps` output columns; the command goes last as it may contain spaces. `ucomm`, as `comm` makes
/// `ps` read every process' arguments, a third of its CPU; the name comes from the executable path.
const PS_COLUMNS: &str = "pid=,uid=,rss=,time=,ucomm=";
/// Least time between `ps` runs, the largest cost of the list: it runs on the first tick after
/// this, and its rows are reused in between. It prints CPU time in 10 ms steps, 1 % of a second:
/// over this time idle processes don't jump by a whole 1 %.
const PS_PERIOD: Duration = Duration::from_secs(3);
/// Wait for the second `ps` run, sooner as its rows have no CPU % before it.
const PS_WARM_UP: Duration = Duration::from_secs(1);

/// `struct rusage_info_v6` from the macOS SDK `sys/resource.h`. `rusage_info_v4` is a prefix of
/// it, so the same buffer serves both flavors.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
#[allow(dead_code)] // FFI layout, most fields are unused
struct rusage_info_v6 {
  ri_uuid: [u8; 16],
  ri_user_time: u64,
  ri_system_time: u64,
  ri_pkg_idle_wkups: u64,
  ri_interrupt_wkups: u64,
  ri_pageins: u64,
  ri_wired_size: u64,
  ri_resident_size: u64,
  ri_phys_footprint: u64,
  ri_proc_start_abstime: u64,
  ri_proc_exit_abstime: u64,
  ri_child_user_time: u64,
  ri_child_system_time: u64,
  ri_child_pkg_idle_wkups: u64,
  ri_child_interrupt_wkups: u64,
  ri_child_pageins: u64,
  ri_child_elapsed_abstime: u64,
  ri_diskio_bytesread: u64,
  ri_diskio_byteswritten: u64,
  ri_cpu_time_qos_default: u64,
  ri_cpu_time_qos_maintenance: u64,
  ri_cpu_time_qos_background: u64,
  ri_cpu_time_qos_utility: u64,
  ri_cpu_time_qos_legacy: u64,
  ri_cpu_time_qos_user_initiated: u64,
  ri_cpu_time_qos_user_interactive: u64,
  ri_billed_system_time: u64,
  ri_serviced_system_time: u64,
  ri_logical_writes: u64,
  ri_lifetime_max_phys_footprint: u64,
  ri_instructions: u64,
  ri_cycles: u64,
  ri_billed_energy: u64,
  ri_serviced_energy: u64,
  ri_interval_max_phys_footprint: u64,
  ri_runnable_time: u64,
  ri_flags: u64,
  ri_user_ptime: u64,
  ri_system_ptime: u64,
  ri_pinstructions: u64,
  ri_pcycles: u64,
  ri_energy_nj: u64,
  ri_penergy_nj: u64,
  ri_secure_time_in_system: u64,
  ri_secure_ptime_in_system: u64,
  ri_neural_footprint: u64,
  ri_lifetime_max_neural_footprint: u64,
  ri_interval_max_neural_footprint: u64,
  ri_conclave_footprint: u64,
  ri_page_wait_time_mach: u64,
  ri_page_cache_hits: u64,
  ri_reserved: [u64; 6],
}

#[repr(C)]
#[derive(Default)]
struct MachTimebaseInfo {
  numer: u32,
  denom: u32,
}

unsafe extern "C" {
  fn mach_timebase_info(info: *mut MachTimebaseInfo) -> c_int;
}

unsafe extern "C" {
  /// The process macOS holds responsible for `pid`, such as Safari for its WebKit services, which
  /// are children of `launchd`. libSystem, undocumented.
  fn responsibility_get_pid_responsible_for_pid(pid: c_int) -> c_int;
}

/// Name of the app an executable runs from: the outermost `.app` in its path, as a helper has its
/// own bundle inside the app's.
pub(crate) fn app_name(path: &str) -> Option<&str> {
  path.split('/').find_map(|part| part.strip_suffix(".app"))
}

/// App of `pid`: the one its responsible process runs from, which macOS tells only for the current
/// user's processes, else the one its own executable at `path` is in.
fn responsible_app(pid: i32, uid: u32, path: &str) -> Option<String> {
  let own = uid == unsafe { libc::getuid() };
  let responsible = own.then(|| unsafe { responsibility_get_pid_responsible_for_pid(pid) });
  let responsible = responsible.and_then(exe_path);
  responsible.as_deref().and_then(app_name).or_else(|| app_name(path)).map(str::to_string)
}

#[link(name = "IOKit", kind = "framework")]
#[rustfmt::skip]
unsafe extern "C" {
  fn IOServiceMatching(name: *const c_char) -> CFDictionaryRef;
  fn IOServiceGetMatchingServices(main_port: u32, matching: CFDictionaryRef, existing: *mut u32) -> c_int;
  fn IORegistryEntryGetChildIterator(entry: u32, plane: *const c_char, iterator: *mut u32) -> c_int;
  fn IORegistryEntryGetRegistryEntryID(entry: u32, id: *mut u64) -> c_int;
  fn IORegistryEntryCreateCFProperty(entry: u32, key: CFStringRef, allocator: CFAllocatorRef, options: u32) -> CFTypeRef;
  fn IOIteratorNext(iterator: u32) -> u32;
  fn IOIteratorIsValid(iterator: u32) -> c_int;
  fn IOObjectRelease(object: u32) -> u32;
}

/// One row of the process list.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcInfo {
  pub pid: i32,
  pub name: String,
  /// Executable path; empty when it isn't readable.
  pub path: String,
  /// Name of the app the responsible process runs from, else of the one the executable is in.
  pub app: Option<String>,
  pub user: String,
  /// 100% = one fully busy core, as in Activity Monitor.
  pub cpu_pct: f32,
  /// User + system CPU time since the process started; in 10 ms steps for other users' processes.
  pub cpu_time_ns: u64,
  /// Physical footprint (Activity Monitor's "Memory") of the current user's processes. Other
  /// users' processes come from `ps`, which has only the resident size: it counts shared pages and
  /// leaves out compressed memory, so the two compare only roughly.
  pub mem_bytes: u64,
  /// CPU power from the energy counter; `None` when it isn't readable: other users' processes,
  /// and every process before macOS 13 (no `rusage_info_v6`).
  pub cpu_power_w: Option<f32>,
  /// Share of the GPU power: the GPU power of the interval split between processes by GPU time.
  pub gpu_power_w: f32,
  /// Share of the interval the GPU spent on the process, 0..=100.
  pub gpu_pct: f32,
  /// Bytes read from and written to disk per second; `None` when it isn't readable: other users'
  /// processes.
  pub disk_bps: Option<u64>,
  /// Bytes received and sent over the network per second; `None` without a reading: only the TUI
  /// reads it, from `nettop`.
  pub net_bps: Option<u64>,
  /// Start time in seconds and microseconds, tells the process from a later one with the same
  /// pid; `None` for other users' processes (`ps` has no exact start time).
  pub started: Option<(u64, u64)>,
}

impl ProcInfo {
  /// Power of the POWER column: CPU power and the GPU share. `None` without CPU power, as the GPU
  /// share alone would read as the whole power.
  pub fn power_w(&self) -> Option<f32> {
    self.cpu_power_w.map(|w| w + self.gpu_power_w)
  }
}

/// Cumulative counters of one process; rates come from two snapshots.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Counters {
  /// Process start time, tells a reused pid apart.
  start: u64,
  /// UUID of the executable, changes on exec; zero in `ps` rows and for executables without one.
  uuid: [u8; 16],
  /// User + system CPU time.
  cpu_ns: u64,
  /// Lifetime energy, None when unavailable.
  energy_nj: Option<u64>,
  /// GPU time of the process' GPU clients, None without clients.
  gpu_ns: Option<u64>,
  /// Bytes read from and written to disk, None in `ps` rows.
  disk_bytes: Option<u64>,
}

/// Process state read from libproc or `ps`, before rates are computed.
#[derive(Debug, Clone, PartialEq)]
struct Raw {
  pid: i32,
  uid: u32,
  mem_bytes: u64,
  counters: Counters,
  /// Changes on exec; with the start time tells a reused pid apart. libproc cuts it to 15 bytes,
  /// so an exec between executables named alike keeps it, as it keeps the start time.
  comm: String,
  /// Executable path, `None` when it isn't readable; changes on exec, also where `comm` doesn't.
  path: Option<String>,
  /// Name shown when the executable path isn't readable.
  fallback: String,
  /// Read from `ps`: CPU time in 10 ms steps.
  ps: bool,
  /// Start time in seconds and microseconds of `proc_bsdinfo`; `None` from `ps`.
  started: Option<(u64, u64)>,
}

// MARK: Rates

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Usage {
  cpu_pct: f32,
  power_w: Option<f32>,
  gpu_pct: f32,
  /// GPU time in the interval.
  gpu_ns: u64,
  disk_bps: Option<u64>,
}

/// GPU time between two snapshots. Missing time on either side (no GPU clients, unreadable
/// IORegistry) and time going backwards (a client closed) read as idle.
fn gpu_ns(prev: Option<u64>, cur: Option<u64>) -> u64 {
  match (prev, cur) {
    (Some(prev), Some(cur)) => cur.saturating_sub(prev),
    _ => 0,
  }
}

/// GPU share of `gpu_ns` GPU time in `elapsed_ns`.
fn gpu_pct(gpu_ns: u64, elapsed_ns: u64) -> f32 {
  match elapsed_ns {
    0 => 0.0,
    _ => (gpu_ns as f64 / elapsed_ns as f64 * 100.0).min(100.0) as f32,
  }
}

/// Share of `gpu_w`, the GPU power of the interval, for `gpu_ns` of the `total_ns` GPU time of
/// all processes. Clients busy at once add up to more than the interval, so shares of the time,
/// not GPU%, never bill more than the GPU drew.
fn gpu_share(gpu_w: f32, gpu_ns: u64, total_ns: u64) -> f32 {
  match total_ns {
    0 => 0.0,
    _ => (gpu_w as f64 * gpu_ns as f64 / total_ns as f64) as f32,
  }
}

/// Rates between two snapshots taken `elapsed_ns` apart. A first sample, a reused pid (different
/// start time) or a counter going backwards reads as idle instead of a spike.
fn usage(prev: Option<&Counters>, cur: &Counters, elapsed_ns: u64) -> Usage {
  let disk_bps = cur.disk_bytes.map(|_| 0);
  let idle =
    Usage { cpu_pct: 0.0, power_w: cur.energy_nj.map(|_| 0.0), gpu_pct: 0.0, gpu_ns: 0, disk_bps };
  let Some(prev) = prev else { return idle };
  if elapsed_ns == 0 || prev.start != cur.start || cur.cpu_ns < prev.cpu_ns {
    return idle;
  }

  let energy_nj = match (prev.energy_nj, cur.energy_nj) {
    (Some(prev), Some(cur)) if cur < prev => return idle,
    (Some(prev), Some(cur)) => Some(cur - prev),
    (None, Some(_)) => Some(0),
    (_, None) => None,
  };

  let gpu_ns = gpu_ns(prev.gpu_ns, cur.gpu_ns);
  let gpu_pct = gpu_pct(gpu_ns, elapsed_ns);
  let elapsed_ns = elapsed_ns as f64;
  // a counter going backwards reads as idle
  let disk = cur.disk_bytes.map(|cur| cur.saturating_sub(prev.disk_bytes.unwrap_or(cur)));
  Usage {
    cpu_pct: ((cur.cpu_ns - prev.cpu_ns) as f64 / elapsed_ns * 100.0) as f32,
    power_w: energy_nj.map(|nj| (nj as f64 / elapsed_ns) as f32), // nJ per ns = W
    gpu_pct,
    gpu_ns,
    disk_bps: disk.map(|bytes| (bytes as f64 * 1e9 / elapsed_ns) as u64),
  }
}

// MARK: libproc

/// Converts mach absolute time units to nanoseconds.
fn ticks_to_ns(ticks: u64, numer: u32, denom: u32) -> u64 {
  (ticks as u128 * numer as u128 / denom.max(1) as u128) as u64
}

/// String from a fixed-size C buffer that may lack the trailing NUL.
pub(crate) fn c_chars_to_string(chars: &[c_char]) -> String {
  let bytes: Vec<u8> = chars.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
  String::from_utf8_lossy(&bytes).into_owned()
}

pub(crate) fn basename(path: &str) -> Option<&str> {
  path.rsplit('/').next().filter(|name| !name.is_empty())
}

fn list_pids(pids: &mut Vec<i32>) {
  pids.clear();
  // With a NULL buffer it returns the number of pids; reserve extra for processes spawned between
  // the two calls.
  let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
  if count <= 0 {
    return;
  }

  pids.resize(count as usize + 64, 0);
  let size = (pids.len() * mem::size_of::<i32>()) as c_int;
  let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr() as *mut c_void, size) };
  pids.truncate(count.max(0) as usize);
}

/// `PROC_PIDTBSDINFO` of `pid`; `None` for other users' processes and gone ones.
pub(crate) fn bsd_info(pid: i32) -> Option<libc::proc_bsdinfo> {
  let mut info: libc::proc_bsdinfo = unsafe { mem::zeroed() };
  let size = mem::size_of::<libc::proc_bsdinfo>() as c_int;
  let ptr = &mut info as *mut libc::proc_bsdinfo as *mut c_void;
  let read = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, ptr, size) };
  (read == size).then_some(info)
}

/// `PROC_PIDTASKALLINFO` of `pid`: `bsd_info` with the task's counters.
pub(crate) fn task_info(pid: i32) -> Option<libc::proc_taskallinfo> {
  let mut info: libc::proc_taskallinfo = unsafe { mem::zeroed() };
  let size = mem::size_of::<libc::proc_taskallinfo>() as c_int;
  let ptr = &mut info as *mut libc::proc_taskallinfo as *mut c_void;
  let read = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKALLINFO, 0, ptr, size) };
  (read == size).then_some(info)
}

fn rusage(pid: i32, flavor: c_int) -> Option<rusage_info_v6> {
  let mut info = rusage_info_v6::default();
  let ptr = &mut info as *mut rusage_info_v6 as *mut libc::rusage_info_t;
  let ret = unsafe { libc::proc_pid_rusage(pid, flavor, ptr) };
  (ret == 0).then_some(info)
}

/// Executable path; readable for processes of any user.
pub(crate) fn exe_path(pid: i32) -> Option<String> {
  let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
  let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
  if len <= 0 {
    return None;
  }

  Some(String::from_utf8_lossy(&buf[..len as usize]).into_owned())
}

/// Command line as `ps` shows it: the arguments joined by spaces.
pub(crate) fn cmd_line(pid: i32) -> Option<String> {
  Some(args(pid)?.join(" "))
}

/// Arguments of a process from `argv[0]`, without the environment that follows them. `None` for
/// other users' processes (`EINVAL` without root) and gone ones.
pub(crate) fn args(pid: i32) -> Option<Vec<String>> {
  let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
  let mut call = |buf: *mut u8, size: &mut usize| unsafe {
    libc::sysctl(mib.as_mut_ptr(), 3, buf.cast(), size, std::ptr::null_mut(), 0) == 0
  };

  // With a NULL buffer it gives the size.
  let mut size = 0;
  call(std::ptr::null_mut(), &mut size).then_some(())?;
  let mut buf = vec![0u8; size];
  call(buf.as_mut_ptr(), &mut size).then_some(())?;
  buf.truncate(size);
  parse_args(&buf)
}

/// The arguments of a `KERN_PROCARGS2` buffer: `argc`, the executable path, then the arguments and
/// the environment. XNU's `exec_extract_strings` pads the path with NULs to 8 bytes; `argv[0]` may
/// be empty, so skipping NULs instead would take the first variable of the environment for an
/// argument. `None` when the padding isn't there.
fn parse_args(buf: &[u8]) -> Option<Vec<String>> {
  let (argc, rest) = buf.split_first_chunk()?;
  let path = rest.iter().position(|&b| b == 0)?;
  let start = (path + 1).next_multiple_of(8);
  rest.get(path..start)?.iter().all(|&b| b == 0).then_some(())?;

  let args = rest[start..].split(|&b| b == 0).take(i32::from_ne_bytes(*argc) as usize);
  Some(args.map(|arg| String::from_utf8_lossy(arg).into_owned()).collect())
}

/// Reads a process through libproc; fails for other users' processes. Only the counters of a
/// `known` process, unless it exec'd an executable with another UUID since: the rest takes two more
/// calls per process.
fn read_libproc(
  pid: i32,
  flavor: c_int,
  (numer, denom): (u32, u32),
  known: Option<&Known>,
) -> Option<Raw> {
  let ru = rusage(pid, flavor)?;
  let counters = Counters {
    start: ru.ri_proc_start_abstime,
    uuid: ru.ri_uuid,
    cpu_ns: ticks_to_ns(ru.ri_user_time + ru.ri_system_time, numer, denom),
    energy_nj: (flavor == RUSAGE_INFO_V6).then_some(ru.ri_energy_nj),
    gpu_ns: None,
    disk_bytes: Some(ru.ri_diskio_bytesread.saturating_add(ru.ri_diskio_byteswritten)),
  };
  let raw = |uid, comm, fallback, path, started| Raw {
    pid,
    uid,
    mem_bytes: ru.ri_phys_footprint,
    counters,
    comm,
    path,
    fallback,
    ps: false,
    started,
  };

  if let Some(known) = known.filter(|known| {
    (known.counters.start, known.counters.uuid) == (counters.start, counters.uuid)
      && counters.uuid != [0; 16]
      && !known.path.is_empty()
  }) {
    return Some(raw(known.uid, known.comm.clone(), String::new(), None, known.started));
  }

  let info = bsd_info(pid)?;
  let comm = c_chars_to_string(&info.pbi_comm);
  let name = c_chars_to_string(&info.pbi_name);
  let fallback = if name.is_empty() { comm.clone() } else { name };
  let started = Some((info.pbi_start_tvsec, info.pbi_start_tvusec));
  Some(raw(info.pbi_uid, comm, fallback, exe_path(pid), started))
}

// MARK: ps

/// Number made of ASCII digits only (`str::parse` also accepts a leading `+`).
fn digits(s: &str) -> Option<u64> {
  if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
    return None;
  }
  s.parse().ok()
}

/// CPU time from macOS `ps -o time` in nanoseconds: `mm:ss.ss`, the minutes growing past 59.
fn parse_ps_time(s: &str) -> Option<u64> {
  let (mins, secs) = s.split_once(':')?;
  let (secs, frac_ns) = match secs.split_once('.') {
    Some((secs, frac)) if frac.len() <= 9 => {
      (secs, digits(frac)? * 10u64.pow(9 - frac.len() as u32))
    }
    Some(_) => return None,
    None => (secs, 0),
  };

  let (mins, secs) = (digits(mins)?, digits(secs)?);
  if secs >= 60 {
    return None;
  }

  let total = mins.checked_mul(60)?.checked_add(secs)?;
  total.checked_mul(1_000_000_000)?.checked_add(frac_ns)
}

/// A uid as `ps` prints it: signed, so `nobody` (4294967294) reads `-2`.
fn parse_uid(s: &str) -> Option<u32> {
  s.parse::<i32>().map(|uid| uid as u32).or_else(|_| s.parse()).ok()
}

/// One line of `ps -o pid=,uid=,rss=,time=,ucomm=`; the command is the rest of the line.
fn parse_ps_line(line: &str) -> Option<Raw> {
  let mut rest = line.trim();
  let mut field = || {
    let (field, tail) = rest.split_once(char::is_whitespace)?;
    rest = tail.trim_start();
    Some(field)
  };

  let pid = field()?.parse().ok()?;
  let uid = parse_uid(field()?)?;
  let rss_kib = digits(field()?)?;
  let cpu_ns = parse_ps_time(field()?)?;
  let comm = rest.to_string();

  Some(Raw {
    pid,
    uid,
    mem_bytes: rss_kib.saturating_mul(1024),
    // ps has no start time, a reused pid is told apart by its command.
    counters: Counters { cpu_ns, ..Counters::default() },
    fallback: comm.clone(),
    comm,
    path: None,
    ps: true,
    started: None,
  })
}

fn parse_ps(out: &str) -> Vec<Raw> {
  out.lines().filter_map(parse_ps_line).collect()
}

/// Real user id of a process; readable for processes of any user.
fn real_uid(pid: i32) -> Option<u32> {
  let mut info: libc::proc_bsdshortinfo = unsafe { mem::zeroed() };
  let size = mem::size_of::<libc::proc_bsdshortinfo>() as c_int;
  let ptr = &mut info as *mut libc::proc_bsdshortinfo as *mut c_void;
  let read = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDT_SHORTBSDINFO, 0, ptr, size) };
  (read == size).then_some(info.pbsi_ruid)
}

/// `ps` options selecting the processes `(pid, real uid)` libproc can't read. Most go by the name
/// of their real user (`-U`): `ps` then reads only the processes of these users, for a third of
/// the CPU of `ps -A`. The rest go by pid (`-p`, which costs more per process): those of the real
/// user `own` (the setuid `login` of each terminal tab), whose other processes libproc reads, and
/// those of a user without a name (`name` gives the uid then), as `-U` takes only known users.
fn ps_selection(
  procs: &[(i32, u32)],
  own: u32,
  mut name: impl FnMut(u32) -> String,
) -> Vec<String> {
  let (mut users, mut pids) = (BTreeSet::new(), Vec::new());
  for &(pid, ruid) in procs {
    let user = name(ruid);
    if ruid == own || user.bytes().all(|b| b.is_ascii_digit()) || user.contains(',') {
      pids.push(pid.to_string());
    } else {
      users.insert(user);
    }
  }

  let mut select = Vec::new();
  if !users.is_empty() {
    select.extend(["-U".to_string(), Vec::from_iter(users).join(",")]);
  }
  if !pids.is_empty() {
    select.extend(["-p".to_string(), pids.join(",")]);
  }
  select
}

/// Processes `select`ed from `/bin/ps`, without the `ps` process itself.
fn run_ps(select: &[String]) -> Vec<Raw> {
  ps_rows(Command::new("/bin/ps").args(select).args(["-o", PS_COLUMNS]))
}

/// Rows `cmd` prints in the `ps` format, without its own process; none when it can't run.
fn ps_rows(cmd: &mut Command) -> Vec<Raw> {
  let child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
  let Ok(child) = child else { return Vec::new() };

  let ps_pid = child.id() as i32;
  let Ok(out) = child.wait_with_output() else { return Vec::new() };
  let mut rows = parse_ps(&String::from_utf8_lossy(&out.stdout));
  rows.retain(|raw| raw.pid != ps_pid);
  rows
}

/// Adds `ps` rows for processes libproc couldn't read; libproc rows win as they carry more data.
fn merge(mut rows: Vec<Raw>, ps: Vec<Raw>) -> Vec<Raw> {
  let seen: HashSet<i32> = rows.iter().map(|raw| raw.pid).collect();
  rows.extend(ps.into_iter().filter(|raw| !seen.contains(&raw.pid)));
  rows
}

// MARK: Users

/// User name of a uid, or the uid itself when it has no passwd entry.
fn user_name(uid: u32) -> String {
  user_name_with(uid, 1024)
}

/// `user_name` starting with a `buf_len` byte buffer, grown as `getpwuid_r` asks for it.
fn user_name_with(uid: u32, buf_len: usize) -> String {
  let mut buf: Vec<c_char> = vec![0; buf_len.max(1)];
  loop {
    let mut pwd: libc::passwd = unsafe { mem::zeroed() };
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    let ret = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut found) };
    if ret == libc::ERANGE && buf.len() < 1 << 20 {
      buf.resize(buf.len() * 2, 0);
      continue;
    }

    if ret == 0 && !found.is_null() && !pwd.pw_name.is_null() {
      let name = unsafe { CStr::from_ptr(pwd.pw_name) }.to_string_lossy();
      if !name.is_empty() {
        return name.into_owned();
      }
    }
    return uid.to_string();
  }
}

// MARK: GPU

/// IOKit object handle, released on drop.
struct IoObject(u32);

impl Drop for IoObject {
  fn drop(&mut self) {
    if self.0 != 0 {
      unsafe { IOObjectRelease(self.0) };
    }
  }
}

impl IoObject {
  /// Copy of a registry entry property, None when it's missing.
  fn property(&self, key: &CFString) -> Option<CFType> {
    let key = key.as_concrete_TypeRef();
    let value = unsafe { IORegistryEntryCreateCFProperty(self.0, key, kCFAllocatorDefault, 0) };
    (!value.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(value) })
  }

  /// Registry entry ID, unique for the entry's lifetime.
  fn id(&self) -> Option<u64> {
    let mut id = 0;
    (unsafe { IORegistryEntryGetRegistryEntryID(self.0, &mut id) } == 0).then_some(id)
  }
}

/// IOKit iterator yielding owned objects.
struct IoIter(IoObject);

impl IoIter {
  /// False when the registry changed during iteration and objects may have been skipped.
  fn is_valid(&self) -> bool {
    unsafe { IOIteratorIsValid(self.0.0) != 0 }
  }
}

impl Iterator for IoIter {
  type Item = IoObject;

  fn next(&mut self) -> Option<IoObject> {
    let next = unsafe { IOIteratorNext(self.0.0) };
    (next != 0).then_some(IoObject(next))
  }
}

/// Services of an IOKit class, its subclasses included.
fn matching_services(class: &CStr) -> Option<IoIter> {
  let matching = unsafe { IOServiceMatching(class.as_ptr()) };
  if matching.is_null() {
    return None;
  }

  let mut iter = 0;
  // Takes ownership of `matching`.
  let ret = unsafe { IOServiceGetMatchingServices(0, matching, &mut iter) };
  (ret == 0).then_some(IoIter(IoObject(iter)))
}

/// Children of a registry entry in the service plane.
fn children(entry: &IoObject) -> Option<IoIter> {
  let mut iter = 0;
  let ret = unsafe { IORegistryEntryGetChildIterator(entry.0, c"IOService".as_ptr(), &mut iter) };
  (ret == 0).then_some(IoIter(IoObject(iter)))
}

/// Pid from a user client's `IOUserClientCreator`: `"pid 631, WindowServer"`.
fn parse_creator(creator: &str) -> Option<i32> {
  let rest = creator.strip_prefix("pid ")?;
  let pid = rest.split_once(',').map_or(rest, |(pid, _)| pid);
  digits(pid).and_then(|pid| i32::try_from(pid).ok())
}

/// Total `accumulatedGPUTime` (ns) of a client's `AppUsage`, an array with one dict per command
/// queue. Entries without a non-negative number are skipped.
fn app_usage_ns(usage: &CFType) -> u64 {
  let Some(entries) = usage.downcast::<CFArray>() else { return 0 };
  let key = CFString::from_static_string("accumulatedGPUTime");

  let entry_ns = |entry: *const c_void| {
    let entry = (!entry.is_null()).then(|| unsafe { CFType::wrap_under_get_rule(entry) })?;
    let entry = entry.downcast_into::<CFDictionary>()?;
    let value = *entry.find(key.as_CFTypeRef())?;
    let value = (!value.is_null()).then(|| unsafe { CFType::wrap_under_get_rule(value) })?;
    u64::try_from(value.downcast_into::<CFNumber>()?.to_i64()?).ok()
  };
  entries.iter().filter_map(|entry| entry_ns(*entry)).fold(0, u64::saturating_add)
}

/// `(entry ID, pid, GPU time in ns)` of every GPU user client. The clients are unregistered
/// children of the `IOAccelerator` services, so they're only found by walking the service plane.
fn read_gpu_clients() -> Option<Vec<(u64, i32, u64)>> {
  let creator_key = CFString::from_static_string("IOUserClientCreator");
  let usage_key = CFString::from_static_string("AppUsage");
  let mut clients = Vec::new();

  for gpu in matching_services(c"IOAccelerator")? {
    // Clients come and go; a registry change mid-walk invalidates the iterator, so walk again.
    walk_until_consistent(&mut clients, 3, |clients| {
      let mut iter = children(&gpu)?;
      for client in iter.by_ref() {
        let creator = client.property(&creator_key).and_then(|v| v.downcast_into::<CFString>());
        let Some(pid) = creator.and_then(|creator| parse_creator(&creator.to_string())) else {
          continue;
        };
        let Some(id) = client.id() else { continue };
        let gpu_ns = client.property(&usage_key).map_or(0, |usage| app_usage_ns(&usage));
        clients.push((id, pid, gpu_ns));
      }
      Some(iter.is_valid())
    })?;
  }

  Some(clients)
}

/// Runs `walk` (it adds items to `items` and returns whether the walk was consistent) up to
/// `attempts` times, until a walk is consistent; the items of an inconsistent walk are dropped,
/// except the last one's. `None` from `walk` stops it.
fn walk_until_consistent<T>(
  items: &mut Vec<T>,
  attempts: usize,
  mut walk: impl FnMut(&mut Vec<T>) -> Option<bool>,
) -> Option<()> {
  for attempt in 1..=attempts {
    let start = items.len();
    if walk(items)? || attempt == attempts {
      break;
    }
    items.truncate(start);
  }
  Some(())
}

/// GPU time per pid, grown by what each of its clients gained since the last read: a closed
/// client doesn't take its time back, and a client new to the read (also one the last walk
/// missed) starts from its current time instead of bringing all of it at once.
#[derive(Debug, Default)]
struct GpuTimes {
  /// The last read of each client by entry ID: its pid and GPU time.
  clients: HashMap<u64, (i32, u64)>,
  /// GPU time of the processes with clients.
  totals: HashMap<i32, u64>,
}

impl GpuTimes {
  /// Takes a read of `(entry ID, pid, GPU time)` per client; a process may own several.
  fn update(&mut self, clients: impl IntoIterator<Item = (u64, i32, u64)>) -> HashMap<i32, u64> {
    let mut seen = HashMap::new();
    let mut totals = HashMap::new();
    for (id, pid, gpu_ns) in clients {
      let gained = match self.clients.get(&id) {
        Some(&(last_pid, last_ns)) if last_pid == pid => gpu_ns.saturating_sub(last_ns),
        _ => 0,
      };
      let total = totals.entry(pid).or_insert_with(|| self.totals.get(&pid).copied().unwrap_or(0));
      *total = total.saturating_add(gained);
      seen.insert(id, (pid, gpu_ns));
    }

    self.clients = seen;
    self.totals = totals.clone();
    totals
  }
}

// MARK: Sampler

/// A process seen on the previous tick.
struct Known {
  /// Kept with `started` until an exec, see `read_libproc`: under `sudo macmon`, a `setuid()`
  /// without an exec keeps the old user.
  uid: u32,
  counters: Counters,
  /// Changes on exec (unless cut to the same 15 bytes), invalidates `name` and `path`.
  comm: String,
  name: String,
  /// Executable path, empty when it wasn't readable; a different one is a different process.
  path: String,
  /// App identity is resolved once for this process lifetime.
  app: Option<String>,
  /// Kept between `ps` runs.
  cpu_pct: f32,
  started: Option<(u64, u64)>,
}

/// Samples every process: libproc for those it can read, `ps` for the rest.
pub struct ProcSampler {
  timebase: (u32, u32),
  flavor: c_int,
  pids: Vec<i32>,
  known: HashMap<i32, Known>,
  users: HashMap<u32, String>,
  last: Option<Instant>,
  /// Rows of the last `ps` run, without executable paths.
  ps_rows: HashMap<i32, Raw>,
  ps_last: Option<Instant>,
  ps_next: Option<Instant>,
  gpu: GpuTimes,
}

impl ProcSampler {
  pub fn new() -> Self {
    let mut info = MachTimebaseInfo::default();
    let timebase = match unsafe { mach_timebase_info(&mut info) } {
      0 if info.numer != 0 && info.denom != 0 => (info.numer, info.denom),
      _ => (1, 1),
    };

    // rusage_info_v6 (with the energy counter) needs macOS 13+, older systems get v4.
    let own_pid = std::process::id() as i32;
    let flavor =
      if rusage(own_pid, RUSAGE_INFO_V6).is_some() { RUSAGE_INFO_V6 } else { RUSAGE_INFO_V4 };

    Self {
      timebase,
      flavor,
      pids: Vec::new(),
      known: HashMap::new(),
      users: HashMap::new(),
      last: None,
      ps_rows: HashMap::new(),
      ps_last: None,
      ps_next: None,
      gpu: GpuTimes::default(),
    }
  }

  /// CPU and power are rates since the previous call, other users' CPU the rate between two `ps`
  /// runs; the first call reports them as zero. `gpu_w` is the average GPU power since the
  /// previous call, shared between the processes by their GPU time.
  pub fn sample(&mut self, gpu_w: f32) -> Vec<ProcInfo> {
    let now = Instant::now();
    let elapsed_ns = self.last.map_or(0, |last| now.duration_since(last).as_nanos() as u64);
    self.last = Some(now);
    // Read next to `now`: the counters carry no timestamp of their own. Empty when the IORegistry
    // isn't readable.
    let gpu = read_gpu_clients().map(|clients| self.gpu.update(clients)).unwrap_or_default();
    let ps_due = self.ps_next.is_none_or(|next| now >= next);

    list_pids(&mut self.pids);
    let mut rows = Vec::with_capacity(self.pids.len());
    let mut unreadable = Vec::new();
    for &pid in &self.pids {
      if let (false, Some(raw)) = (ps_due, self.ps_rows.get(&pid)) {
        rows.push(raw.clone());
        continue;
      }

      match read_libproc(pid, self.flavor, self.timebase, self.known.get(&pid)) {
        Some(raw) => rows.push(raw),
        None if ps_due => unreadable.extend(real_uid(pid).map(|ruid| (pid, ruid))),
        None => {} // a new process of another user waits for the next `ps` run
      }
    }

    let mut ps_ns = None;
    if ps_due {
      ps_ns = Some(self.ps_last.map_or(0, |last| now.duration_since(last).as_nanos() as u64));
      self.ps_next = Some(now + if self.ps_last.is_some() { PS_PERIOD } else { PS_WARM_UP });
      self.ps_last = Some(now);

      if !unreadable.is_empty() {
        let users = &mut self.users;
        let name = |uid| users.entry(uid).or_insert_with(|| user_name(uid)).clone();
        rows = merge(rows, run_ps(&ps_selection(&unreadable, unsafe { libc::getuid() }, name)));
      }
      self.ps_rows = rows.iter().filter(|raw| raw.ps).map(|raw| (raw.pid, raw.clone())).collect();
    }

    for raw in &mut rows {
      raw.counters.gpu_ns = gpu.get(&raw.pid).copied();
      if ps_due && raw.ps {
        raw.path = exe_path(raw.pid); // the start time isn't known, `comm` may stay across an exec
      }
    }

    self.update(rows, elapsed_ns, ps_ns, gpu_w)
  }

  /// Rates against the previous tick; a process is the same while its pid, start time, command and
  /// executable path stay the same. A path that isn't readable on this tick keeps the last one.
  /// CPU of `ps` rows is the rate since the last `ps` run, `ps_ns` ago when this tick has one;
  /// other ticks keep it. `gpu_w` is shared by the GPU time of the tick.
  fn update(
    &mut self,
    rows: Vec<Raw>,
    elapsed_ns: u64,
    ps_ns: Option<u64>,
    gpu_w: f32,
  ) -> Vec<ProcInfo> {
    let mut procs = Vec::with_capacity(rows.len());
    let mut gpu_ns = Vec::with_capacity(rows.len());

    for raw in rows {
      let prev = self.known.remove(&raw.pid).filter(|prev| {
        prev.counters.start == raw.counters.start
          && prev.comm == raw.comm
          && raw.path.as_ref().is_none_or(|path| *path == prev.path)
      });
      let counters = prev.as_ref().map(|prev| &prev.counters);
      let mut rates = usage(counters, &raw.counters, elapsed_ns);
      if raw.ps {
        rates.cpu_pct = match (ps_ns, &prev) {
          (Some(ps_ns), _) => usage(counters, &raw.counters, ps_ns).cpu_pct,
          (None, Some(prev)) => prev.cpu_pct,
          (None, None) => 0.0,
        };
      }

      let (name, path, app) = match prev {
        Some(prev) => (prev.name, prev.path, prev.app),
        None => {
          let name = raw.path.as_deref().and_then(basename).map(str::to_string);
          let path = raw.path.unwrap_or_default();
          let app = responsible_app(raw.pid, raw.uid, &path);
          (name.unwrap_or(raw.fallback), path, app)
        }
      };
      let user = self.users.entry(raw.uid).or_insert_with(|| user_name(raw.uid)).clone();

      procs.push(ProcInfo {
        pid: raw.pid,
        name: name.clone(),
        path: path.clone(),
        app: app.clone(),
        user,
        cpu_pct: rates.cpu_pct,
        cpu_time_ns: raw.counters.cpu_ns,
        mem_bytes: raw.mem_bytes,
        cpu_power_w: rates.power_w,
        gpu_power_w: 0.0,
        gpu_pct: rates.gpu_pct,
        disk_bps: rates.disk_bps,
        net_bps: None,
        started: raw.started,
      });
      gpu_ns.push(rates.gpu_ns);
      let (uid, counters, comm, cpu_pct, started) =
        (raw.uid, raw.counters, raw.comm, rates.cpu_pct, raw.started);
      self.known.insert(raw.pid, Known { uid, counters, comm, name, path, app, cpu_pct, started });
    }

    if self.known.len() > procs.len() {
      let alive: HashSet<i32> = procs.iter().map(|proc| proc.pid).collect();
      self.known.retain(|pid, _| alive.contains(pid));
    }

    let total_ns = gpu_ns.iter().fold(0, |sum: u64, &ns| sum.saturating_add(ns));
    for (proc, gpu_ns) in procs.iter_mut().zip(gpu_ns) {
      proc.gpu_power_w = gpu_share(gpu_w, gpu_ns, total_ns);
    }

    procs
  }
}

#[cfg(test)]
mod tests {
  use std::hint::black_box;

  use super::*;

  const SEC: u64 = 1_000_000_000;
  /// Pids of made-up processes.
  const A: i32 = 1_000_001;
  const B: i32 = 1_000_002;
  const C: i32 = 1_000_003;

  fn counters(cpu_ns: u64, energy_nj: Option<u64>) -> Counters {
    Counters { start: 42, cpu_ns, energy_nj, ..Counters::default() }
  }

  #[test]
  fn rusage_layout_matches_sdk() {
    assert_eq!(mem::size_of::<rusage_info_v6>(), 464);
    assert_eq!(mem::offset_of!(rusage_info_v6, ri_flags), mem::size_of::<libc::rusage_info_v4>());
    assert_eq!(mem::offset_of!(rusage_info_v6, ri_energy_nj), 336);
  }

  #[test]
  fn app_of_another_user_is_the_one_its_executable_is_in() {
    // no responsible process without the same user: the outermost bundle of the path, or none
    let other = unsafe { libc::getuid() } + 1;
    let helper = "/Applications/Foo.app/Contents/Frameworks/Foo Helper.app/Foo Helper";
    assert_eq!(responsible_app(A, other, helper).as_deref(), Some("Foo"));
    assert_eq!(responsible_app(A, other, "/usr/sbin/bluetoothd"), None);
    // an own process that is gone has no responsible one either
    assert_eq!(responsible_app(A, other - 1, helper).as_deref(), Some("Foo"));
  }

  #[test]
  fn cpu_and_power_rates() {
    // one busy core is 100 %, as in Activity Monitor; nJ per ns is W
    let busy = usage(Some(&counters(5 * SEC, Some(SEC))), &counters(6 * SEC, Some(2 * SEC)), SEC);
    let expected =
      Usage { cpu_pct: 100.0, power_w: Some(1.0), gpu_pct: 0.0, gpu_ns: 0, disk_bps: None };
    assert_eq!(busy, expected);
    let two_cores = usage(Some(&counters(0, Some(0))), &counters(SEC, Some(SEC)), SEC / 2);
    assert_eq!((two_cores.cpu_pct, two_cores.power_w), (200.0, Some(2.0)));
    assert_eq!(usage(Some(&counters(0, None)), &counters(SEC, None), SEC).power_w, None);
    // an energy counter showing up reads zero
    assert_eq!(usage(Some(&counters(0, None)), &counters(SEC, Some(SEC)), SEC).power_w, Some(0.0));

    // a first sample, a reused pid (another start time), a counter going backwards or no time
    // passed: idle instead of a spike
    let idle = Usage { cpu_pct: 0.0, power_w: Some(0.0), gpu_pct: 0.0, gpu_ns: 0, disk_bps: None };
    let cur = counters(100 * SEC, Some(100 * SEC));
    assert_eq!(usage(None, &cur, SEC), idle);
    assert_eq!(usage(Some(&counters(0, Some(0))), &Counters { start: 43, ..cur }, SEC), idle);
    assert_eq!(usage(Some(&counters(200 * SEC, Some(0))), &cur, SEC), idle);
    assert_eq!(usage(Some(&counters(0, Some(200 * SEC))), &cur, SEC), idle);
    assert_eq!(usage(Some(&counters(0, Some(0))), &cur, 0), idle);
  }

  #[test]
  fn disk_rates() {
    let disk = |cpu_ns, bytes| Counters { disk_bytes: bytes, ..counters(cpu_ns, None) };
    let rate = |prev, cur, elapsed_ns| usage(Some(&prev), &cur, elapsed_ns).disk_bps;
    // read + written bytes per second over the interval
    assert_eq!(rate(disk(0, Some(1000)), disk(SEC, Some(5000)), SEC / 2), Some(8000));
    // no counter (a `ps` row): no reading; a counter showing up or going backwards reads zero
    assert_eq!(rate(disk(0, None), disk(SEC, None), SEC), None);
    assert_eq!(rate(disk(0, None), disk(SEC, Some(9000)), SEC), Some(0));
    assert_eq!(rate(disk(0, Some(9000)), disk(SEC, Some(10)), SEC), Some(0));
    // a first sample or a reused pid: idle, with a reading
    assert_eq!(usage(None, &disk(SEC, Some(9000)), SEC).disk_bps, Some(0));
    let reused = Counters { start: 43, ..disk(SEC, Some(9000)) };
    assert_eq!(rate(disk(0, Some(0)), reused, SEC), Some(0));
  }

  #[test]
  fn gpu_rates() {
    let gpu_pct = |prev, cur, elapsed_ns| gpu_pct(gpu_ns(prev, cur), elapsed_ns);
    assert_eq!(gpu_pct(Some(0), Some(SEC / 2), SEC), 50.0);
    assert_eq!(gpu_pct(Some(0), Some(3 * SEC), SEC), 100.0); // several queues busy at once
    assert_eq!(gpu_pct(Some(SEC), Some(0), SEC), 0.0); // a queue closed
    assert_eq!(gpu_pct(None, Some(SEC), SEC), 0.0); // first GPU client: no baseline
    assert_eq!(gpu_pct(Some(0), None, SEC), 0.0); // GPU clients gone
    assert_eq!(gpu_pct(Some(0), Some(SEC), 0), 0.0);

    let gpu = |cpu_ns: u64, gpu_ns: Option<u64>| Counters { gpu_ns, ..counters(cpu_ns, None) };
    let busy = usage(Some(&gpu(0, Some(0))), &gpu(SEC, Some(SEC / 4)), SEC);
    assert_eq!((busy.cpu_pct, busy.gpu_pct, busy.gpu_ns), (100.0, 25.0, SEC / 4));
    // GPU time going backwards doesn't affect the CPU rate
    let closed = usage(Some(&gpu(0, Some(SEC))), &gpu(SEC, Some(0)), SEC);
    assert_eq!((closed.cpu_pct, closed.gpu_pct), (100.0, 0.0));
    // a new process under the same pid: no spike from its GPU time
    let reused = Counters { start: 43, ..gpu(SEC, Some(SEC)) };
    assert_eq!(usage(Some(&gpu(0, Some(0))), &reused, SEC).gpu_pct, 0.0);
  }

  #[test]
  fn ps_times() {
    let ms = |ms: u64| Some(ms * 1_000_000);
    assert_eq!(parse_ps_time("0:00.07"), ms(70));
    // minutes grow past 59: macOS never prints hours or days
    assert_eq!(parse_ps_time("1234:56.78"), ms((1234 * 60 + 56) * 1000 + 780));
    assert_eq!(parse_ps_time("0:05"), ms(5000));
    assert_eq!(parse_ps_time("0:00.123456789"), Some(123_456_789));

    let bad = [
      "",
      "abc",
      "5",
      "1:",
      "1:60.00",                 // seconds out of range
      "1:02:03",                 // hours: procps, not macOS
      "2-03:04:05",              // days: procps, not macOS
      "+1:02",                   // sign
      "1:02.",                   // empty fraction
      "1:02.1234567890",         // fraction past nanoseconds
      "1: 02",                   // space
      "9999999999999999999:00",  // overflow
      "99999999999999999999:00", // doesn't fit u64
    ];
    for s in bad {
      assert_eq!(parse_ps_time(s), None, "{s:?}");
    }
  }

  #[test]
  fn ps_lines() {
    let helper = "Helium Helper (A";
    let raw = parse_ps_line(&format!(" 2301   501 182976   1:02.50 {helper}")).expect("valid");
    assert_eq!((raw.pid, raw.uid, raw.mem_bytes), (2301, 501, 182976 * 1024));
    let times = Counters { cpu_ns: 62_500_000_000, ..Counters::default() };
    assert_eq!(raw.counters, times);
    assert_eq!((raw.comm.as_str(), raw.fallback.as_str()), (helper, helper));
    assert!(raw.ps);
    let raw = parse_ps_line("574\t0 2624 0:00.03 endpointsecurity\n").expect("valid");
    assert_eq!((raw.pid, raw.uid, raw.fallback.as_str()), (574, 0, "endpointsecurity"));
    // `nobody` is printed signed; its uid has the name
    let raw = parse_ps_line("  343    -2    192   0:00.03 dhcp6d          ").expect("valid");
    assert_eq!((raw.pid, raw.uid, user_name(raw.uid).as_str()), (343, 4294967294, "nobody"));
    assert_eq!(parse_ps_line("1 4294967294 1 0:00.01 cmd").map(|raw| raw.uid), Some(4294967294));

    let bad = [
      "",
      "garbage",
      "1 0 100 0:00.01",             // no command
      "x 0 100 0:00.01 cmd",         // pid
      "1 x 100 0:00.01 cmd",         // uid
      "1 -2147483649 1 0:00.01 cmd", // uid out of range
      "1 0 -100 0:00.01 cmd",        // rss
      "1 0 100 0:61.00 cmd",         // time
      "1 0 100 cmd",                 // missing column
      "PID UID RSS TIME COMM",       // header
    ];
    for line in bad {
      assert_eq!(parse_ps_line(line), None, "{line:?}");
    }
    let out = "  1 0 10 0:01.00 /sbin/launchd\nbad line\n\n 88 88 20 0:02.00 /usr/sbin/a b\n";
    let pids: Vec<i32> = parse_ps(out).iter().map(|raw| raw.pid).collect();
    assert_eq!(pids, [1, 88]);
  }

  fn row(pid: i32, cpu_ns: u64, energy_nj: Option<u64>, comm: &str) -> Raw {
    Raw {
      pid,
      uid: 0,
      mem_bytes: 1024,
      counters: Counters { cpu_ns, energy_nj, ..Counters::default() },
      comm: comm.to_string(),
      path: None,
      fallback: comm.to_string(),
      ps: false,
      started: None,
    }
  }

  fn ps_row(pid: i32, cpu_ns: u64, comm: &str) -> Raw {
    Raw { ps: true, ..row(pid, cpu_ns, None, comm) }
  }

  #[test]
  fn ps_selects_other_users_by_name_and_the_rest_by_pid() {
    let names = HashMap::from([(0, "root"), (88, "_windowserver"), (501, "me"), (7, "a,b")]);
    let name = |uid: u32| names.get(&uid).map_or(uid.to_string(), |name| name.to_string());
    // 501 is the own real user: its setuid `login` is unreadable, its other processes aren't
    let procs = [(1, 0), (427, 88), (431, 0), (83402, 501), (600, 12345), (601, 7), (602, 88)];
    let select = ps_selection(&procs, 501, name);
    assert_eq!(select, ["-U", "_windowserver,root", "-p", "83402,600,601"]);

    assert_eq!(ps_selection(&[(1, 0)], 501, name), ["-U", "root"]);
    assert_eq!(ps_selection(&[(83402, 501)], 501, name), ["-p", "83402"]);
    assert!(ps_selection(&[], 501, name).is_empty());
  }

  #[test]
  fn merge_prefers_libproc() {
    let libproc = vec![row(10, SEC, Some(SEC), "libproc"), row(11, 0, Some(0), "own")];
    let ps = vec![row(1, 0, None, "launchd"), row(10, 5 * SEC, None, "ps"), row(12, 0, None, "x")];
    let merged = merge(libproc.clone(), ps);

    let pids: Vec<i32> = merged.iter().map(|raw| raw.pid).collect();
    assert_eq!(pids, [10, 11, 1, 12]);
    assert_eq!(merged[..2], libproc[..]);
  }

  #[test]
  fn update_rates_names_and_users() {
    // rows without a path take their name from the fallback.
    let mut sampler = ProcSampler::new();

    let first = sampler.update(vec![row(A, SEC, None, "a"), row(B, 0, Some(0), "b")], 0, None, 0.0);
    assert_eq!(first.len(), 2);
    assert_eq!((first[0].cpu_pct, first[0].cpu_power_w), (0.0, None));
    assert_eq!((first[1].cpu_pct, first[1].cpu_power_w), (0.0, Some(0.0)));
    assert_eq!((first[0].name.as_str(), first[0].path.as_str()), ("a", ""));
    assert_eq!(first[0].user, "root");

    let second =
      sampler.update(vec![row(A, 2 * SEC, None, "a"), row(B, SEC, Some(SEC), "b")], SEC, None, 0.0);
    assert_eq!((second[0].cpu_pct, second[0].cpu_power_w), (100.0, None)); // no energy counter
    assert_eq!((second[1].cpu_pct, second[1].cpu_power_w), (100.0, Some(1.0)));
    assert_eq!((second[0].cpu_time_ns, second[1].cpu_time_ns), (2 * SEC, SEC)); // the totals

    // A new command under the same pid is a new process: no spike, fresh name.
    let third = sampler.update(vec![row(A, 9 * SEC, None, "c")], SEC, None, 0.0);
    assert_eq!(third[0].cpu_pct, 0.0);
    assert_eq!(third[0].name, "c");
    assert_eq!(sampler.known.len(), 1); // gone processes are forgotten
  }

  #[test]
  fn gpu_power_is_shared_by_gpu_time() {
    let at = |pid, energy_nj, gpu_ns| {
      let raw = row(pid, 0, energy_nj, "x");
      Raw { counters: Counters { gpu_ns: Some(gpu_ns), ..raw.counters }, ..raw }
    };
    let power = |procs: &[ProcInfo]| -> Vec<_> {
      procs.iter().map(|p| (p.gpu_power_w, p.power_w())).collect()
    };
    let mut sampler = ProcSampler::new();

    // the first tick has no GPU time to share by
    let first = sampler.update(vec![at(A, Some(0), 0), at(B, None, 0)], 0, None, 8.0);
    assert_eq!(power(&first), [(0.0, Some(0.0)), (0.0, None)]);

    // A and B busy at once for 1.5 s and 0.5 s of a 1 s tick: 6 and 2 of the 8 W, where GPU%
    // (100 and 50) would bill 12 W; POWER adds the 1 W of A's CPU and leaves B, without an energy
    // counter, out
    let rows = vec![at(A, Some(SEC), 3 * SEC / 2), at(B, None, SEC / 2)];
    let second = sampler.update(rows, SEC, None, 8.0);
    assert_eq!(power(&second), [(6.0, Some(7.0)), (2.0, None)]);
    assert_eq!((second[0].gpu_pct, second[1].gpu_pct), (100.0, 50.0));

    // A without GPU clients now, a new process B under the same pid with GPU time from before,
    // C new: nobody has GPU time in the tick, nobody is billed
    let new_b = |gpu_ns| {
      let raw = at(B, None, gpu_ns);
      Raw { counters: Counters { start: 43, ..raw.counters }, ..raw }
    };
    let rows = vec![row(A, 0, Some(SEC), "x"), new_b(SEC), at(C, Some(0), 0)];
    let third = sampler.update(rows, SEC, None, 8.0);
    assert_eq!(power(&third), [(0.0, Some(0.0)), (0.0, None), (0.0, Some(0.0))]);
    let rows = vec![row(A, 0, Some(SEC), "x"), new_b(SEC), at(C, Some(0), SEC / 10)];
    let fourth = sampler.update(rows, SEC, None, 8.0);
    assert_eq!(power(&fourth), [(0.0, Some(0.0)), (0.0, None), (8.0, Some(8.0))]);
  }

  #[test]
  fn gpu_times_grow_by_client() {
    let mut gpu = GpuTimes::default();
    // the first read is a baseline
    assert_eq!(gpu.update([(1, A, 50), (2, A, 10), (3, B, 7)]), HashMap::from([(A, 0), (B, 0)]));
    assert_eq!(gpu.update([(1, A, 55), (2, A, 12), (3, B, 10)]), HashMap::from([(A, 7), (B, 3)]));
    // A closes client 1: its time stays; the walk misses client 3, B's new client 4 starts from
    // its current time
    assert_eq!(gpu.update([(2, A, 16), (4, B, 100)]), HashMap::from([(A, 11), (B, 3)]));
    // client 3 is back: from its current time, no spike of its whole time
    assert_eq!(gpu.update([(2, A, 16), (3, B, 90), (4, B, 101)]), HashMap::from([(A, 11), (B, 4)]));
    // a process without clients drops out
    assert_eq!(gpu.update([(2, A, 17)]), HashMap::from([(A, 12)]));
  }

  #[test]
  fn exec_with_the_same_cut_command_changes_the_path() {
    // libproc cuts the command to 15 bytes, and the start time stays across an exec: only the
    // path tells the two executables apart
    let helper = "/Apps/Google Chrome Helper";
    let gpu = "/Apps/Google Chrome Helper (GPU)";
    let at = |path: Option<&str>, cpu_ns: u64| Raw {
      path: path.map(str::to_string),
      ..row(A, cpu_ns, None, "Google Chrome H")
    };
    // name, path and CPU % of the one row
    let shown = |p: &[ProcInfo]| (p[0].name.clone(), p[0].path.clone(), p[0].cpu_pct);
    let mut sampler = ProcSampler::new();

    let first = sampler.update(vec![at(Some(helper), 0)], 0, None, 0.0);
    assert_eq!(shown(&first), ("Google Chrome Helper".into(), helper.into(), 0.0));
    let same = sampler.update(vec![at(Some(helper), SEC)], SEC, None, 0.0);
    assert_eq!(shown(&same), ("Google Chrome Helper".into(), helper.into(), 100.0));

    // the other executable: its own name and path, no spike from the CPU time before the exec
    let exec = sampler.update(vec![at(Some(gpu), 5 * SEC)], SEC, None, 0.0);
    assert_eq!(shown(&exec), ("Google Chrome Helper (GPU)".into(), gpu.into(), 0.0));

    // a path that isn't readable for a tick keeps the last one
    let unreadable = sampler.update(vec![at(None, 6 * SEC)], SEC, None, 0.0);
    assert_eq!(shown(&unreadable), ("Google Chrome Helper (GPU)".into(), gpu.into(), 100.0));
  }

  #[test]
  fn ps_rows_keep_cpu_between_ps_runs() {
    let mut sampler = ProcSampler::new();
    // (elapsed, CPU time of A from ps, ps run, CPU time of B from libproc), all in 10 ms
    let ms = |tens: u64| tens * 10_000_000;
    let ticks = [
      (0, 0, Some(0), 0),
      (100, 0, None, 1),
      (100, 0, None, 3),
      (100, 6, Some(300), 4),
      (100, 6, None, 5),
      (100, 6, Some(200), 6),
    ];
    let cpu: Vec<(f32, f32)> = ticks
      .iter()
      .map(|&(elapsed, a, ps, b)| {
        let rows = vec![ps_row(A, ms(a), "a"), row(B, ms(b), Some(0), "b")];
        let procs = sampler.update(rows, ms(elapsed), ps.map(ms), 0.0);
        (procs[0].cpu_pct, procs[1].cpu_pct)
      })
      .collect();

    // libproc: every interval on its own; ps: the rate between two runs, kept in between
    let expected = [(0.0, 0.0), (0.0, 1.0), (0.0, 2.0), (2.0, 1.0), (2.0, 1.0), (0.0, 1.0)];
    assert_eq!(cpu, expected);

    // a reused pid starts over and gets a rate on its second run, as a libproc row does
    let procs = sampler.update(vec![ps_row(A, ms(1), "other")], ms(100), Some(ms(100)), 0.0);
    assert_eq!(procs[0].cpu_pct, 0.0);
    let procs = sampler.update(vec![ps_row(A, ms(1), "other")], ms(100), None, 0.0);
    assert_eq!(procs[0].cpu_pct, 0.0);
    let procs = sampler.update(vec![ps_row(A, ms(3), "other")], ms(100), Some(ms(200)), 0.0);
    assert_eq!(procs[0].cpu_pct, 1.0);
  }

  #[test]
  fn args_start_after_the_padded_path_and_stop_before_the_environment() {
    let cases: &[(i32, &[u8], Option<&str>)] = &[
      (2, b"/bin/sleep\0\0\0\0\0\0sleep\0x\0KEY=1\0", Some("sleep x")),
      // the path and its NUL fill 8 bytes: no padding
      (2, b"/bin/ls\0ls\0-l\0KEY=1\0", Some("ls -l")),
      // an empty `argv[0]` isn't padding
      (2, b"/bin/sleep\0\0\0\0\0\0\0x\0KEY=1\0", Some(" x")),
      (3, b"/bin/ls\0\0\0-l\0KEY=1\0", Some("  -l")),
      (0, b"/bin/ls\0KEY=1\0", Some("")),
      // not the layout: no padding, or cut before the arguments
      (2, b"/bin/sleep\0sleep\0x\0KEY=1\0", None),
      (2, b"/bin/sleep\0\0", None),
      (2, b"/bin/sleep", None),
    ];

    for (argc, rest, args) in cases {
      let buf = [&argc.to_ne_bytes(), *rest].concat();
      let joined = parse_args(&buf).map(|args| args.join(" "));
      assert_eq!(joined.as_deref(), *args, "{}", rest.escape_ascii());
    }

    assert_eq!(parse_args(b"\0\0"), None);
  }

  #[test]
  fn known_processes_keep_what_only_an_exec_changes() {
    let pid = std::process::id() as i32;
    let sampler = ProcSampler::new();
    let read =
      |known: Option<&Known>| read_libproc(pid, sampler.flavor, sampler.timebase, known).unwrap();

    let raw = read(None);
    assert!(raw.path.is_some());
    assert_ne!(raw.counters.uuid, [0; 16]);

    let known = |start, uuid| Known {
      uid: 1,
      counters: Counters { start, uuid, ..raw.counters },
      comm: "known".into(),
      name: String::new(),
      path: "/known".into(),
      app: None,
      cpu_pct: 0.0,
      started: Some((7, 8)),
    };
    let (start, uuid) = (raw.counters.start, raw.counters.uuid);
    let same = read(Some(&known(start, uuid)));
    let kept = (same.uid, same.comm.as_str(), same.path, same.started);
    assert_eq!(kept, (1, "known", None, Some((7, 8))));

    // a path not read yet is tried again
    let unread = Known { path: String::new(), ..known(start, uuid) };
    assert!(read(Some(&unread)).path.is_some());

    for other in [known(start, [1; 16]), known(start + 1, uuid)] {
      let full = read(Some(&other));
      assert_eq!((full.comm.as_str(), full.path.is_some()), (raw.comm.as_str(), true));
      assert_eq!(full.started, raw.started);
    }
  }

  #[test]
  fn ps_rows_are_reused_until_the_next_run() {
    let launchd_mem = |procs: Vec<ProcInfo>| procs.iter().find(|p| p.pid == 1).unwrap().mem_bytes;
    let mut sampler = ProcSampler::new();

    sampler.sample(0.0);
    sampler.ps_rows.get_mut(&1).unwrap().mem_bytes = 1;
    assert_eq!(launchd_mem(sampler.sample(0.0)), 1);

    sampler.ps_next = Some(Instant::now());
    assert!(launchd_mem(sampler.sample(0.0)) > 1);
  }

  #[test]
  fn an_exec_shows_on_the_next_sample() {
    let (cmd, sleep) = ("read _; exec /bin/sleep 5", "/bin/sleep");
    let mut child =
      Command::new("/bin/sh").args(["-c", cmd]).stdin(Stdio::piped()).spawn().unwrap();
    let pid = child.id() as i32;
    let mut sampler = ProcSampler::new();
    let path = |sampler: &mut ProcSampler| {
      sampler.sample(0.0).into_iter().find(|p| p.pid == pid).map(|p| p.path)
    };

    let shell = path(&mut sampler).unwrap();
    assert_ne!(shell, sleep);

    drop(child.stdin.take()); // `read` returns at the end of its input
    let started = Instant::now();
    while path(&mut sampler).unwrap() != sleep {
      assert!(started.elapsed() < Duration::from_secs(5), "no exec seen");
    }

    child.kill().unwrap();
    child.wait().unwrap();
  }

  #[test]
  fn samples_current_process() {
    let pid = std::process::id() as i32;
    let mut sampler = ProcSampler::new();

    let first = sampler.sample(0.0);
    let me = first.iter().find(|p| p.pid == pid).expect("own process is sampled");
    let exe = std::env::current_exe().unwrap();
    assert_eq!(me.path, exe.to_string_lossy(), "the full executable path");
    assert!(me.path.ends_with(&format!("/{}", me.name)));
    assert_eq!(me.user, user_name(unsafe { libc::geteuid() }));
    assert!(me.mem_bytes > 0);
    assert_eq!(me.cpu_pct, 0.0); // no baseline yet
    let info = bsd_info(pid).unwrap();
    assert_eq!(me.started, Some((info.pbi_start_tvsec, info.pbi_start_tvusec)));
    assert_eq!(sampler.known.len(), first.len()); // pids are unique

    // launchd belongs to another user, so it's only readable through ps.
    let launchd = first.iter().find(|p| p.pid == 1).expect("launchd is sampled");
    assert_eq!((launchd.name.as_str(), launchd.path.as_str()), ("launchd", "/sbin/launchd"));
    assert_eq!(launchd.user, "root");
    assert!(launchd.mem_bytes > 0);
    assert_eq!((launchd.cpu_power_w, launchd.started), (None, None));

    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(50) {
      black_box(started);
    }

    let second = sampler.sample(0.0);
    let me = second.iter().find(|p| p.pid == pid).expect("own process is sampled");
    assert!(me.cpu_pct > 0.0, "cpu_pct = {}", me.cpu_pct);
    assert!(me.cpu_time_ns > 0);
    assert!(me.cpu_power_w.is_none_or(|w| w >= 0.0));
    assert!(second.iter().all(|p| (0.0..=100.0).contains(&p.gpu_pct)));
  }
}
