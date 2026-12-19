//! Low-level Apple Silicon metric sources.
//!
//! This module exposes the SMC, IOReport, IOHID, CoreFoundation, and system
//! profiler helpers used by [`crate::Sampler`]. It is useful for advanced
//! integrations, debugging new hardware, or experimenting with additional Apple
//! Silicon counters before they are added to the high-level metrics API.
//!
//! Prefer [`crate::Sampler`] for regular use. The APIs in this module are lower
//! level and may change between releases as macOS, hardware generations, and
//! metric keys change.

#![allow(non_upper_case_globals)]
//! Low-level macOS metric sources.

#![allow(dead_code)]

use std::collections::HashMap;
use std::ffi::CString;
use std::marker::{PhantomData, PhantomPinned};
use std::mem::{MaybeUninit, size_of};
use std::os::raw::c_void;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use core_foundation::array::{
  CFArray, CFArrayAppendValue, CFArrayCreateMutable, CFArrayGetCount, CFArrayGetValueAtIndex,
  CFArrayRef, CFMutableArrayRef, kCFTypeArrayCallBacks,
};
use core_foundation::base::{
  CFAllocatorRef, CFGetTypeID, CFRange, CFRelease, CFType, CFTypeRef, TCFType, kCFAllocatorDefault,
  kCFAllocatorNull,
};
use core_foundation::boolean::CFBoolean;
use core_foundation::data::{CFDataGetBytes, CFDataGetLength, CFDataGetTypeID, CFDataRef};
use core_foundation::dictionary::{
  CFDictionary, CFDictionaryCreate, CFDictionaryCreateMutableCopy, CFDictionaryGetCount,
  CFDictionaryGetKeysAndValues, CFDictionaryGetTypeID, CFDictionaryGetValue, CFDictionaryRef,
  CFDictionarySetValue, CFMutableDictionary, CFMutableDictionaryRef, kCFTypeDictionaryKeyCallBacks,
  kCFTypeDictionaryValueCallBacks,
};
use core_foundation::number::{
  CFNumber, CFNumberCreate, CFNumberGetValue, CFNumberRef, kCFNumberSInt32Type, kCFNumberSInt64Type,
};
use core_foundation::string::{
  CFString, CFStringCreateWithBytesNoCopy, CFStringGetCString, CFStringRef, kCFStringEncodingUTF8,
};
use core_foundation::url::{CFURL, CFURLRef, kCFURLVolumeTotalCapacityKey};
use serde::Serialize;

/// Error type used by low-level source helpers.
pub type WithError<T> = Result<T, Box<dyn std::error::Error>>;
/// Raw CoreFoundation/IOKit pointer used by FFI bindings.
pub type CVoidRef = *const std::ffi::c_void;

static SOC_INFO_CACHE: OnceLock<SocInfo> = OnceLock::new();

// MARK: CFUtils

/// Create a CoreFoundation number object from an `i32`.
pub fn cfnum(val: i32) -> CFNumberRef {
  unsafe { CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &val as *const i32 as _) }
}

/// Create a CoreFoundation string object from a Rust string.
pub fn cfstr(val: &str) -> CFStringRef {
  // this creates broken objects if string len > 9
  // CFString::from_static_string(val).as_concrete_TypeRef()
  // CFString::new(val).as_concrete_TypeRef()

  unsafe {
    CFStringCreateWithBytesNoCopy(
      kCFAllocatorDefault,
      val.as_ptr(),
      val.len() as isize,
      kCFStringEncodingUTF8,
      0,
      kCFAllocatorNull,
    )
  }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
/// Convert a CoreFoundation string reference into a Rust `String`.
pub fn from_cfstr(val: CFStringRef) -> String {
  unsafe {
    let mut buf = Vec::with_capacity(128);
    if CFStringGetCString(val, buf.as_mut_ptr(), 128, kCFStringEncodingUTF8) == 0 {
      panic!("Failed to convert CFString to CString");
    }
    std::ffi::CStr::from_ptr(buf.as_ptr()).to_string_lossy().to_string()
  }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
/// Return all keys from a CoreFoundation dictionary as Rust strings.
pub fn cfdict_keys(dict: CFDictionaryRef) -> Vec<String> {
  unsafe {
    let count = CFDictionaryGetCount(dict) as usize;
    let mut keys: Vec<CFStringRef> = Vec::with_capacity(count);
    let mut vals: Vec<CFTypeRef> = Vec::with_capacity(count);
    CFDictionaryGetKeysAndValues(dict, keys.as_mut_ptr() as _, vals.as_mut_ptr());
    keys.set_len(count);
    vals.set_len(count);

    keys.iter().map(|k| from_cfstr(*k as _)).collect()
  }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
/// Look up a value in a CoreFoundation dictionary by string key.
pub fn cfdict_get_val(dict: CFDictionaryRef, key: &str) -> Option<CFTypeRef> {
  unsafe {
    let key = cfstr(key);
    let val = CFDictionaryGetValue(dict, key as _);
    CFRelease(key as _);

    match val {
      _ if val.is_null() => None,
      _ => Some(val),
    }
  }
}

/// Bytes of a CFData value in a dictionary; None when the key is missing or holds another type.
pub(crate) fn cfdict_data(dict: CFDictionaryRef, key: &str) -> Option<Vec<u8>> {
  let obj = cfdict_get_val(dict, key)?;
  if unsafe { CFGetTypeID(obj) != CFDataGetTypeID() } {
    return None;
  }

  let obj = obj as CFDataRef;
  let len = unsafe { CFDataGetLength(obj) }.max(0);
  let mut data = vec![0u8; len as usize];
  unsafe { CFDataGetBytes(obj, CFRange::init(0, len), data.as_mut_ptr()) };
  Some(data)
}

// MARK: IOReport Bindings

#[link(name = "IOKit", kind = "framework")]
#[rustfmt::skip]
unsafe extern "C" {
  fn IOServiceMatching(name: *const i8) -> CFMutableDictionaryRef;
  fn IOServiceGetMatchingServices(mainPort: u32, matching: CFDictionaryRef, existing: *mut u32) -> i32;
  fn IOIteratorNext(iterator: u32) -> u32;
  fn IORegistryEntryGetName(entry: u32, name: *mut i8) -> i32;
  fn IORegistryEntryGetRegistryEntryID(entry: u32, id: *mut u64) -> i32;
  fn IORegistryEntryCreateCFProperties(entry: u32, properties: *mut CFMutableDictionaryRef, allocator: CFAllocatorRef, options: u32) -> i32;
  fn IORegistryEntryCreateCFProperty(entry: u32, key: CFStringRef, allocator: CFAllocatorRef, options: u32) -> CFTypeRef;
  fn IORegistryEntrySearchCFProperty(entry: u32, plane: *const i8, key: CFStringRef, allocator: CFAllocatorRef, options: u32) -> CFTypeRef;
  fn IORegistryEntryFromPath(mainPort: u32, path: *const i8) -> u32;
  fn IOObjectRelease(obj: u32) -> u32;
}

#[repr(C)]
struct IOReportSubscription {
  _data: [u8; 0],
  _phantom: PhantomData<(*mut u8, PhantomPinned)>,
}

type IOReportSubscriptionRef = *const IOReportSubscription;
type ChannelFilter = fn(&str, &str, &str, &str) -> bool;
type ChannelFilterRef<'a> = &'a dyn Fn(&str, &str, &str, &str) -> bool;

#[link(name = "IOReport", kind = "dylib")]
#[rustfmt::skip]
unsafe extern "C" {
  fn IOReportCopyAllChannels(a: u64, b: u64) -> CFDictionaryRef;
  fn IOReportCreateSubscription(a: CVoidRef, b: CFMutableDictionaryRef, c: *mut CFMutableDictionaryRef, d: u64, b: CFTypeRef) -> IOReportSubscriptionRef;
  fn IOReportCreateSamples(a: IOReportSubscriptionRef, b: CFMutableDictionaryRef, c: CFTypeRef) -> CFDictionaryRef;
  fn IOReportCreateSamplesDelta(a: CFDictionaryRef, b: CFDictionaryRef, c: CFTypeRef) -> CFDictionaryRef;
  fn IOReportChannelGetGroup(a: CFDictionaryRef) -> CFStringRef;
  fn IOReportChannelGetSubGroup(a: CFDictionaryRef) -> CFStringRef;
  fn IOReportChannelGetChannelName(a: CFDictionaryRef) -> CFStringRef;
  fn IOReportChannelGetChannelID(a: CFDictionaryRef) -> u64;
  fn IOReportChannelGetDriverID(a: CFDictionaryRef) -> u64;
  fn IOReportSimpleGetIntegerValue(a: CFDictionaryRef, b: i32) -> i64;
  fn IOReportChannelGetUnitLabel(a: CFDictionaryRef) -> CFStringRef;
  fn IOReportStateGetCount(a: CFDictionaryRef) -> i32;
  fn IOReportStateGetNameForIndex(a: CFDictionaryRef, b: i32) -> CFStringRef;
  fn IOReportStateGetResidency(a: CFDictionaryRef, b: i32) -> i64;
}

// MARK: IOReport helpers

fn cfio_get_group(item: CFDictionaryRef) -> String {
  match unsafe { IOReportChannelGetGroup(item) } {
    x if x.is_null() => String::new(),
    x => from_cfstr(x),
  }
}

fn cfio_get_subgroup(item: CFDictionaryRef) -> String {
  match unsafe { IOReportChannelGetSubGroup(item) } {
    x if x.is_null() => String::new(),
    x => from_cfstr(x),
  }
}

fn cfio_get_channel(item: CFDictionaryRef) -> String {
  match unsafe { IOReportChannelGetChannelName(item) } {
    x if x.is_null() => String::new(),
    x => from_cfstr(x),
  }
}

fn cfio_channel_matches(items: &[(&str, Option<&str>)], group: &str, subgroup: &str) -> bool {
  items.is_empty()
    || items.iter().any(|(item_group, item_subgroup)| {
      *item_group == group && item_subgroup.is_none_or(|value| value == subgroup)
    })
}

/// Copy all CoreFoundation properties from an IORegistry entry.
pub fn cfio_get_props(entry: u32, name: String) -> WithError<CFDictionaryRef> {
  unsafe {
    let mut props: MaybeUninit<CFMutableDictionaryRef> = MaybeUninit::uninit();
    if IORegistryEntryCreateCFProperties(entry, props.as_mut_ptr(), kCFAllocatorDefault, 0) != 0 {
      return Err(format!("Failed to get properties for {}", name).into());
    }

    Ok(props.assume_init())
  }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
/// Read IOReport state residency counters from a channel item.
pub fn cfio_get_residencies(item: CFDictionaryRef) -> Vec<(String, i64)> {
  let count = unsafe { IOReportStateGetCount(item) };
  let mut res = vec![];

  for i in 0..count {
    let name = unsafe { IOReportStateGetNameForIndex(item, i) };
    let val = unsafe { IOReportStateGetResidency(item, i) };
    let name = match name {
      x if x.is_null() => format!("S{i}"),
      x => from_cfstr(x),
    };
    res.push((name, val));
  }

  res
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
/// Convert an IOReport energy counter into Watts for a sampling duration.
pub fn cfio_watts(item: CFDictionaryRef, unit: &str, duration: Duration) -> WithError<f32> {
  let val = unsafe { IOReportSimpleGetIntegerValue(item, 0) } as f64;
  watts_from_energy(val, unit, duration)
}

fn watts_from_energy(val: f64, unit: &str, duration: Duration) -> WithError<f32> {
  let val = val / duration.as_secs_f64();
  match unit {
    "mJ" => Ok((val / 1e3) as f32),
    "uJ" => Ok((val / 1e6) as f32),
    "nJ" => Ok((val / 1e9) as f32),
    _ => Err(format!("Invalid energy unit: {}", unit).into()),
  }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
/// Read the integer value from an IOReport channel item.
pub fn cfio_integer_value(item: CFDictionaryRef) -> i64 {
  unsafe { IOReportSimpleGetIntegerValue(item, 0) }
}

// MARK: IOServiceIterator

/// Iterator over IORegistry services matching a service name.
pub struct IOServiceIterator {
  existing: u32,
}

impl IOServiceIterator {
  /// Create an iterator for services such as `AppleSMC` or `AppleARMIODevice`.
  pub fn new(service_name: &str) -> WithError<Self> {
    let service_name = std::ffi::CString::new(service_name).unwrap();
    let existing = unsafe {
      let service = IOServiceMatching(service_name.as_ptr() as _);
      let mut existing = 0;
      if IOServiceGetMatchingServices(0, service, &mut existing) != 0 {
        return Err(format!("{} not found", service_name.to_string_lossy()).into());
      }
      existing
    };

    Ok(Self { existing })
  }
}

impl Drop for IOServiceIterator {
  fn drop(&mut self) {
    unsafe {
      IOObjectRelease(self.existing);
    }
  }
}

impl Iterator for IOServiceIterator {
  type Item = (u32, String);

  fn next(&mut self) -> Option<Self::Item> {
    let next = unsafe { IOIteratorNext(self.existing) };
    if next == 0 {
      return None;
    }

    let mut name = [0; 128]; // 128 defined in apple docs
    if unsafe { IORegistryEntryGetName(next, name.as_mut_ptr()) } != 0 {
      return None;
    }

    let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) };
    let name = name.to_string_lossy().to_string();
    Some((next, name))
  }
}

// MARK: IOReportIterator

/// Iterator over IOReport channel samples.
pub struct IOReportIterator {
  sample: CFDictionaryRef,
  index: isize,
  items: CFArrayRef,
  items_size: isize,
  metadata: Vec<(String, String, String, String)>,
}

impl IOReportIterator {
  fn from_sample(data: CFDictionaryRef) -> Self {
    // Subscription can omit unsupported channels and samples can reorder them.
    // Read metadata from the actual sample, never by position in the request.
    Self::new(data, cfio_channel_metadata(data))
  }

  /// Create an iterator from raw IOReport sample data and channel metadata.
  pub fn new(data: CFDictionaryRef, metadata: Vec<(String, String, String, String)>) -> Self {
    let items = cfdict_get_val(data, "IOReportChannels").unwrap() as CFArrayRef;
    let items_size = unsafe { CFArrayGetCount(items) } as isize;
    debug_assert_eq!(metadata.len(), items_size as usize);
    Self { sample: data, items, items_size, index: 0, metadata }
  }
}

impl Drop for IOReportIterator {
  fn drop(&mut self) {
    unsafe { CFRelease(self.sample as _) };
  }
}

#[derive(Debug)]
/// One IOReport channel item returned by [`IOReportIterator`].
pub struct IOReportIteratorItem {
  /// IOReport group name.
  pub group: String,
  /// IOReport subgroup name.
  pub subgroup: String,
  /// IOReport channel name.
  pub channel: String,
  /// IOReport unit label.
  pub unit: String,
  /// Raw IOReport channel dictionary for advanced parsing.
  pub item: CFDictionaryRef,
}

impl Iterator for IOReportIterator {
  type Item = IOReportIteratorItem;

  fn next(&mut self) -> Option<Self::Item> {
    if self.index >= self.items_size {
      return None;
    }

    let item = unsafe { CFArrayGetValueAtIndex(self.items, self.index) } as CFDictionaryRef;
    let (group, subgroup, channel, unit) =
      self.metadata.get(self.index as usize).cloned().unwrap_or_default();

    self.index += 1;
    Some(IOReportIteratorItem { group, subgroup, channel, unit, item })
  }
}

// MARK: CPU ticks

/// User, system, idle and nice ticks of each CPU (`cpuN` order), from
/// `host_processor_info(PROCESSOR_CPU_LOAD_INFO)`.
pub(crate) fn cpu_load_ticks() -> Option<Vec<[u32; 4]>> {
  let (mut count, mut info, mut info_count) = (0, null_mut(), 0);
  // todo: https://github.com/JohnTitor/mach2/issues/34
  #[allow(deprecated)]
  let rc = unsafe {
    let host = libc::mach_host_self();
    libc::host_processor_info(
      host,
      libc::PROCESSOR_CPU_LOAD_INFO,
      &mut count,
      &mut info,
      &mut info_count,
    )
  };
  if rc != 0 {
    return None;
  }

  let ticks = unsafe { std::slice::from_raw_parts(info as *const u32, info_count as usize) };
  let cpus = ticks.as_chunks::<4>().0.iter().take(count as usize).copied().collect();
  #[allow(deprecated)]
  unsafe {
    libc::vm_deallocate(
      libc::mach_task_self(),
      info as usize,
      info_count as usize * size_of::<u32>(),
    )
  };
  Some(cpus)
}

// MARK: RAM

/// Read used and total RAM in bytes via libc/mach APIs.
pub fn libc_ram() -> WithError<(u64, u64)> {
  ram().map(|x| (x[0], x[1]))
}

/// Used, total, wired and compressed RAM in bytes. The last two are Activity Monitor's numbers:
/// `wire_count` and the pages the compressor occupies.
pub(crate) fn ram() -> WithError<[u64; 4]> {
  let (mut usage, mut total) = (0u64, 0u64);
  let (wired, compressed);

  unsafe {
    let mut name = [libc::CTL_HW, libc::HW_MEMSIZE];
    let mut size = std::mem::size_of::<u64>();
    let ret_code = libc::sysctl(
      name.as_mut_ptr(),
      name.len() as _,
      &mut total as *mut _ as *mut _,
      &mut size,
      std::ptr::null_mut(),
      0,
    );

    if ret_code != 0 {
      return Err("Failed to get total memory".into());
    }
  }

  unsafe {
    let mut count: u32 = libc::HOST_VM_INFO64_COUNT as _;
    let mut stats = std::mem::zeroed::<libc::vm_statistics64>();

    // todo: https://github.com/JohnTitor/mach2/issues/34
    #[allow(deprecated)]
    let ret_code = libc::host_statistics64(
      libc::mach_host_self(),
      libc::HOST_VM_INFO64,
      &mut stats as *mut _ as *mut _,
      &mut count,
    );

    if ret_code != 0 {
      return Err("Failed to get memory stats".into());
    }

    let page_size_kb = libc::sysconf(libc::_SC_PAGESIZE) as u64;

    usage = (stats.active_count as u64
      + stats.inactive_count as u64
      + stats.wire_count as u64
      + stats.speculative_count as u64
      + stats.compressor_page_count as u64
      - stats.purgeable_count as u64
      - stats.external_page_count as u64)
      * page_size_kb;

    wired = stats.wire_count as u64 * page_size_kb;
    compressed = stats.compressor_page_count as u64 * page_size_kb;
  }

  Ok([usage, total, wired, compressed])
}

/// Read used and total swap in bytes via libc sysctl.
pub fn libc_swap() -> WithError<(u64, u64)> {
  let (mut usage, mut total) = (0u64, 0u64);

  unsafe {
    let mut name = [libc::CTL_VM, libc::VM_SWAPUSAGE];
    let mut size = std::mem::size_of::<libc::xsw_usage>();
    let mut xsw: libc::xsw_usage = std::mem::zeroed::<libc::xsw_usage>();

    let ret_code = libc::sysctl(
      name.as_mut_ptr(),
      name.len() as _,
      &mut xsw as *mut _ as *mut _,
      &mut size,
      std::ptr::null_mut(),
      0,
    );

    if ret_code != 0 {
      return Err("Failed to get swap usage".into());
    }

    usage = xsw.xsu_used;
    total = xsw.xsu_total;
  }

  Ok((usage, total))
}

// MARK: Network and disk

/// `IFT_ETHER` of `net/if_types.h`: Ethernet and Wi-Fi. It leaves out loopback, tunnels and
/// bridges.
const IFT_ETHER: u8 = 6;
/// `kIORegistryIterateRecursively | kIORegistryIterateParents`: the entry, then up its providers.
const IOREGISTRY_SEARCH_PARENTS: u32 = 3;

/// Reads a value of type `T` from the sysctl `mib`.
fn sysctl_mib<T>(mib: &[i32]) -> Option<T> {
  let mut val = MaybeUninit::<T>::uninit();
  let mut size = size_of::<T>();
  let ret = unsafe {
    let (name, len) = (mib.as_ptr() as *mut _, mib.len() as u32);
    libc::sysctl(name, len, val.as_mut_ptr().cast(), &mut size, null_mut(), 0)
  };
  (ret == 0).then(|| unsafe { val.assume_init() })
}

/// `read` on every IORegistry service named `service` and its properties, leaving out the `None`s.
fn read_services<T>(service: &str, read: impl Fn(u32, CFDictionaryRef) -> Option<T>) -> Vec<T> {
  let Ok(services) = IOServiceIterator::new(service) else { return vec![] };
  let read_one = |(entry, name)| {
    let val = cfio_get_props(entry, name).ok().and_then(|props| {
      let val = read(entry, props);
      unsafe { CFRelease(props as _) };
      val
    });
    unsafe { IOObjectRelease(entry) };
    val
  };
  services.filter_map(read_one).collect()
}

fn sum_pairs(pairs: impl IntoIterator<Item = [u64; 2]>) -> Option<[u64; 2]> {
  pairs.into_iter().reduce(|a, b| [a[0] + b[0], a[1] + b[1]])
}

/// Whether `x` is a physical link: `vmenetN` is Ethernet too, but under a VM's bridge it repeats
/// the traffic of the VM, which the interface the bridge goes out through counts.
fn is_physical(x: &libc::ifmibdata) -> bool {
  let vmenet = x.ifmd_name[..6].iter().map(|&c| c as u8).eq(*b"vmenet");
  x.ifmd_data.ifi_type == IFT_ETHER && !vmenet
}

/// Bytes received and sent by the Ethernet and Wi-Fi interfaces since they came up, or None
/// without one. From `IFMIB_IFDATA`, which matches `netstat -ib`: on macOS 27 `getifaddrs` and
/// `NET_RT_IFLIST2` give the same counters cut to 32 bits and rounded down to 1 KiB.
pub(crate) fn net_bytes() -> Option<[u64; 2]> {
  let [net, link, generic] = [libc::CTL_NET, libc::PF_LINK, libc::NETLINK_GENERIC];
  let count: i32 = sysctl_mib(&[net, link, generic, libc::IFMIB_SYSTEM, libc::IFMIB_IFCOUNT])?;
  let data = |i| sysctl_mib(&[net, link, generic, libc::IFMIB_IFDATA, i, libc::IFDATA_GENERAL]);
  let ifs = (1..=count).filter_map(data).filter(is_physical).map(|x| x.ifmd_data);
  sum_pairs(ifs.map(|x| [x.ifi_ibytes, x.ifi_obytes]))
}

/// Whether the storage `driver` is on a disk image, whose traffic the disk that holds it counts
/// too. By `Device Characteristics`: the device's class differs by image (`...DeviceOutKernel`,
/// `...DeviceInKernel`), and only the first has a `File` location in `Protocol Characteristics`.
fn on_disk_image(driver: u32) -> bool {
  let key = cfstr("Device Characteristics");
  let val = unsafe {
    let (plane, options) = (c"IOService".as_ptr(), IOREGISTRY_SEARCH_PARENTS);
    IORegistryEntrySearchCFProperty(driver, plane, key, kCFAllocatorDefault, options)
  };
  unsafe { CFRelease(key as _) };
  if val.is_null() {
    return false;
  }

  let product = cfdict_get_val(val as _, "Product Name");
  let image = product.is_some_and(|x| from_cfstr(x as _) == "Disk Image");
  unsafe { CFRelease(val) };
  image
}

/// Bytes read and written by the storage drivers since they came up, without disk images, or None
/// without one.
pub(crate) fn disk_bytes() -> Option<[u64; 2]> {
  sum_pairs(read_services("IOBlockStorageDriver", |driver, props| {
    if on_disk_image(driver) {
      return None;
    }

    let stats = cfdict_get_val(props, "Statistics")? as CFDictionaryRef;
    let bytes = |key| cfnum_get_i64(stats, key).map(|x| x as u64);
    Some([bytes("Bytes (Read)")?, bytes("Bytes (Write)")?])
  }))
}

// MARK: GPU memory

fn gpu_memory_from(stats: CFDictionaryRef) -> Option<[u64; 2]> {
  let bytes = |key| u64::try_from(cfnum_get_i64(stats, key)?).ok();
  Some([bytes("Alloc system memory")?, bytes("In use system memory")?])
}

/// Bytes of system memory the GPU has allocated and has in use, from the `PerformanceStatistics`
/// of `AGXAccelerator` (what nvtop shows), or None without one, as in a VM.
/// Copies only that property: all of the accelerator's properties take milliseconds to copy.
pub(crate) fn gpu_memory() -> Option<[u64; 2]> {
  let services = IOServiceIterator::new("AGXAccelerator").ok()?;
  let key = cfstr("PerformanceStatistics");
  let read = |(entry, _)| {
    let stats = unsafe { IORegistryEntryCreateCFProperty(entry, key, kCFAllocatorDefault, 0) };
    unsafe { IOObjectRelease(entry) };
    if stats.is_null() {
      return None;
    }

    let val = gpu_memory_from(stats as _);
    unsafe { CFRelease(stats) };
    val
  };

  let val = services.filter_map(read).last();
  unsafe { CFRelease(key as _) };
  val
}

// MARK: Uptime and battery

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
  static kCFURLVolumeAvailableCapacityForImportantUsageKey: CFStringRef;
  fn CFURLCopyResourcePropertyForKey(
    url: CFURLRef,
    key: CFStringRef,
    value: *mut CFTypeRef,
    error: *mut c_void,
  ) -> u8;
}

/// Bytes available on the startup disk, purgeable space included, and in all of it, as About This
/// Mac shows them, or None when unavailable.
pub(crate) fn disk_space() -> Option<[u64; 2]> {
  let url = CFURL::from_path("/", true)?;
  let read = |key| {
    let mut value: CFTypeRef = null();
    let url = url.as_concrete_TypeRef();
    if unsafe { CFURLCopyResourcePropertyForKey(url, key, &mut value, null_mut()) } == 0 {
      return None;
    }

    let value = unsafe { CFType::wrap_under_create_rule(value) };
    u64::try_from(value.downcast::<CFNumber>()?.to_i64()?).ok()
  };

  let free = read(unsafe { kCFURLVolumeAvailableCapacityForImportantUsageKey })?;
  Some([free, read(unsafe { kCFURLVolumeTotalCapacityKey })?])
}

/// The marketing name of the Mac, such as `MacBook Air (13-inch, M5)`, from the device tree, or
/// None when unavailable.
pub(crate) fn mac_name() -> Option<String> {
  let entry = unsafe { IORegistryEntryFromPath(0, c"IODeviceTree:/product".as_ptr()) };
  if entry == 0 {
    return None;
  }

  let props = cfio_get_props(entry, String::new()).ok();
  unsafe { IOObjectRelease(entry) };
  let name = props.and_then(|x| {
    let name = cfdict_data(x, "product-name");
    unsafe { CFRelease(x as _) };
    name
  })?;
  let name = String::from_utf8_lossy(&name).trim_end_matches('\0').to_string();
  (!name.is_empty()).then_some(name)
}

/// Seconds since boot.
pub(crate) fn uptime_secs() -> Option<u64> {
  let boot: libc::timeval = sysctl_mib(&[libc::CTL_KERN, libc::KERN_BOOTTIME])?;
  let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
  now.checked_sub(boot.tv_sec as u64)
}

/// The internal battery, from the properties of `AppleSmartBattery`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Battery {
  pub(crate) percent: u8,
  pub(crate) charging: bool,
  /// External power is connected, charging or not.
  pub(crate) plugged: bool,
  pub(crate) cycles: Option<u32>,
  /// Capacity at full charge in mAh.
  pub(crate) capacity: Option<u32>,
  /// Capacity when new in mAh.
  pub(crate) design_capacity: Option<u32>,
  /// Cycles the battery is rated for.
  pub(crate) design_cycles: Option<u32>,
  /// Rated power of the connected adapter in Watts.
  pub(crate) adapter_watts: Option<u32>,
}

/// As in `pmset -g batt`: on Apple Silicon `CurrentCapacity` is the percent, not mAh. The
/// capacities in mAh are read beside it, then under `BatteryData`, where macOS 27 keeps them.
fn battery_from(props: CFDictionaryRef) -> Option<Battery> {
  if !battery_installed(props) {
    return None;
  }

  let is_dict = |x: &CFTypeRef| unsafe { CFGetTypeID(*x) == CFDictionaryGetTypeID() };
  let data = cfdict_get_val(props, "BatteryData").filter(is_dict);
  let num = |key| cfnum_get_i64(props, key).or_else(|| cfnum_get_i64(data? as _, key));
  let count = |key| num(key).and_then(|x| u32::try_from(x).ok());
  // the last adapter stays in `AdapterDetails` after it is unplugged
  let plugged = cfdict_get_bool(props, "ExternalConnected")?;
  let adapter = cfdict_get_val(props, "AdapterDetails").filter(|x| plugged && is_dict(x));
  let watts = adapter.and_then(|x| cfnum_get_i64(x as _, "Watts")).filter(|&x| x > 0);

  Some(Battery {
    percent: u8::try_from(cfnum_get_i64(props, "CurrentCapacity")?).ok()?,
    charging: cfdict_get_bool(props, "IsCharging")?,
    plugged,
    cycles: count("CycleCount"),
    capacity: count("AppleRawMaxCapacity"),
    design_capacity: count("DesignCapacity"),
    design_cycles: count("DesignCycleCount9C"),
    adapter_watts: watts.and_then(|x| u32::try_from(x).ok()),
  })
}

/// Whether `AppleSmartBattery` describes a real battery. Desktops can publish the service too:
/// Mac Studio (Mac17,15, macOS 27.2) has it with `BatteryInstalled = No` and every reading at 0.
/// Without the key the service counts as a battery, as before.
fn battery_installed(props: CFDictionaryRef) -> bool {
  cfdict_get_bool(props, "BatteryInstalled").unwrap_or(true)
}

fn cfdict_get_bool(props: CFDictionaryRef, key: &str) -> Option<bool> {
  let val = cfdict_get_val(props, key)?;
  Some(bool::from(unsafe { CFBoolean::wrap_under_get_rule(val as _) }))
}

/// The internal battery, or None on a desktop.
pub(crate) fn battery() -> Option<Battery> {
  read_services("AppleSmartBattery", |_, props| battery_from(props)).pop()
}

/// Whether the Mac has an internal battery.
pub(crate) fn has_battery() -> bool {
  !read_services("AppleSmartBattery", |_, props| battery_installed(props).then_some(())).is_empty()
}

// MARK: SockInfo

/// Static Apple Silicon system information.
///
/// This describes the current machine and the frequency tables used to interpret
/// CPU/GPU residency counters.
#[derive(Debug, Default, Clone, Serialize)]
pub struct SocInfo {
  /// Apple hardware model identifier, such as `Mac14,7`.
  pub mac_model: String,
  /// Marketing name of the Mac, such as `MacBook Air (13-inch, M5)`, empty when unknown.
  pub mac_name: String,
  /// Human-readable chip name.
  pub chip_name: String,
  /// Installed unified memory size in GiB.
  pub memory_gb: u16,
  /// CPU tiers (core types) from the lowest to the highest: `E`, `P` on M1-M4, `E`, `S` on M5,
  /// `P`, `S` on M5 Pro/Max, `E`, `P`, `S` on M6, `_` when the core type is unknown, e.g. the
  /// single tier of a macOS VM.
  pub cpu_tiers: Vec<CpuTierInfo>,
  /// Number of cores of the lowest CPU tier.
  #[deprecated(since = "0.10.0", note = "use `cpu_tiers`")]
  pub ecpu_cores: u8,
  /// Number of cores of the highest CPU tier.
  #[deprecated(since = "0.10.0", note = "use `cpu_tiers`")]
  pub pcpu_cores: u8,
  /// Label of the lowest CPU tier.
  #[deprecated(since = "0.10.0", note = "use `cpu_tiers`")]
  pub ecpu_label: String,
  /// Label of the highest CPU tier.
  #[deprecated(since = "0.10.0", note = "use `cpu_tiers`")]
  pub pcpu_label: String,
  /// Frequencies of the lowest CPU tier in MHz.
  #[deprecated(since = "0.10.0", note = "use `cpu_tiers`")]
  pub ecpu_freqs: Vec<u32>,
  /// Frequencies of the highest CPU tier in MHz.
  #[deprecated(since = "0.10.0", note = "use `cpu_tiers`")]
  pub pcpu_freqs: Vec<u32>,
  /// Number of GPU cores.
  pub gpu_cores: u8,
  /// Supported GPU frequencies in MHz.
  pub gpu_freqs: Vec<u32>,
  /// The machine is a virtual machine (sysctl `kern.hv_vmm_present`), such as a macOS VM under
  /// Apple Virtualization. A VM has no power counters, frequency tables, temperature sensors or
  /// fans: power and frequencies read 0, temperatures None, and fans are empty.
  pub vm: bool,
}

/// One CPU tier (core type) of [`SocInfo::cpu_tiers`].
#[derive(Debug, Default, Clone, Serialize)]
pub struct CpuTierInfo {
  /// Tier label: `E`, `P` or `S`, or `_` when the core type is unknown, e.g. the single tier of a
  /// macOS VM (not a letter, so it can't collide with a future Apple core type).
  pub label: String,
  /// Number of cores.
  pub cores: u8,
  /// Supported frequencies in MHz.
  pub freqs: Vec<u32>,
}

impl SocInfo {
  /// Load static SoC information for the current machine.
  pub fn new() -> WithError<Self> {
    // Keep this constructor for external library users; internal call sites use get_soc_info().
    get_soc_info()
  }

  // Fills the deprecated `ecpu_*` / `pcpu_*` fields from the lowest and the highest CPU tier.
  #[allow(deprecated)]
  fn with_deprecated_tiers(mut self) -> Self {
    if let Some(tier) = self.cpu_tiers.first() {
      self.ecpu_cores = tier.cores;
      self.ecpu_label = tier.label.clone();
      self.ecpu_freqs = tier.freqs.clone();
    }
    if let Some(tier) = self.cpu_tiers.last() {
      self.pcpu_cores = tier.cores;
      self.pcpu_label = tier.label.clone();
      self.pcpu_freqs = tier.freqs.clone();
    }
    self
  }
}

/// Parse dynamic voltage and frequency scaling data from an IORegistry dictionary.
pub fn get_dvfs_mhz(dict: CFDictionaryRef, key: &str) -> Option<(Vec<u32>, Vec<u32>)> {
  unsafe {
    let obj = cfdict_get_val(dict, key)? as CFDataRef;
    let obj_len = CFDataGetLength(obj);
    let obj_val = vec![0u8; obj_len as usize];
    CFDataGetBytes(obj, CFRange::init(0, obj_len), obj_val.as_ptr() as *mut u8);

    // obj_val is pairs of (freq, voltage) 4 bytes each
    let items_count = (obj_len / 8) as usize;
    let [mut freqs, mut volts] = [vec![0u32; items_count], vec![0u32; items_count]];
    for (i, x) in obj_val.as_chunks::<8>().0.iter().enumerate() {
      volts[i] = u32::from_le_bytes([x[4], x[5], x[6], x[7]]);
      freqs[i] = u32::from_le_bytes([x[0], x[1], x[2], x[3]]);
    }

    Some((volts, freqs))
  }
}

// Parse acc-clusters bytes into (ecpu_key, pcpu_key) voltage-states key names.
// Each 8-byte entry: byte 0 = voltage-states index, byte 1 = cluster type
// (0 = efficiency/lowest tier, higher = higher perf tier).
// Picks highest type as pcpu, second-highest as ecpu — handles M5 Max where
// type 0 (E-core cluster) is absent and the two active tiers are 1 and 2.
fn parse_acc_clusters(data: &[u8]) -> Option<(String, String)> {
  let mut clusters: Vec<(u8, String)> = Vec::new();
  for chunk in data.as_chunks::<8>().0 {
    clusters.push((chunk[1], format!("voltage-states{}-sram", chunk[0])));
  }
  clusters.sort_by_key(|c| c.0);
  if clusters.len() < 2 {
    return None;
  }
  let ecpu_key = clusters[clusters.len() - 2].1.clone();
  let pcpu_key = clusters.last()?.1.clone();
  Some((ecpu_key, pcpu_key))
}

// Read acc-clusters from pmgr dict and parse into (ecpu_key, pcpu_key).
fn parse_acc_clusters_from(dict: CFDictionaryRef) -> Option<(String, String)> {
  parse_acc_clusters(&cfdict_data(dict, "acc-clusters")?)
}

// M1-M5 keep DVFS tables on "pmgr"; M6+ move them to a "pmgr-child" node
// (compatible "pmgr2,t8152") and leave "pmgr" as a bare "pmgr2,arch" stub.
pub(crate) fn is_pmgr_node(name: &str) -> bool {
  name == "pmgr" || name == "pmgr-child"
}

fn to_mhz(vals: Vec<u32>, scale: u32) -> Vec<u32> {
  vals.iter().map(|x| *x / scale).collect()
}

// M1–M3 and A-series chips store frequencies in Hz; M4+ store in kHz.
fn cpu_freq_scale(chip_name: &str) -> u32 {
  let hz_freqs = chip_name.contains("M1")
    || chip_name.contains("M2")
    || chip_name.contains("M3")
    || chip_name.contains("A1"); // A14–A18 and future A1x chips
  if hz_freqs { 1_000_000 } else { 1_000 }
}

// Try known voltage-states key (M1-M4) first, fall back to acc-clusters discovery (M5+).
fn cpu_freqs(item: CFDictionaryRef, key: &str, is_ecpu: bool, scale: u32) -> Option<Vec<u32>> {
  if let Some((_, freqs)) = get_dvfs_mhz(item, key) {
    return Some(to_mhz(freqs, scale));
  }
  let (ecpu_key, pcpu_key) = parse_acc_clusters_from(item)?;
  let key = if is_ecpu { ecpu_key } else { pcpu_key };
  let (_, freqs) = get_dvfs_mhz(item, &key)?;
  Some(to_mhz(freqs, scale))
}

// Parse "proc T:P:E" (macOS 15), "proc T:P_or_S:E:M" (macOS 26) or "proc T:S:P:E" (macOS 27)
// into (ecpu, pcpu, has_mcpu). macOS 26: M5+ has M>0 (ecpu=M, pcpu=S), M1-M4 has M=0 (ecpu=E,
// pcpu=P). macOS 27 reorders the fields, and M1-M4 have no S cores: an M2 reads "proc 8:0:4:4".
fn parse_cpu_cores(value: &str) -> (u64, u64, bool) {
  let procs = value.strip_prefix("proc ").unwrap_or("");
  let parts: Vec<u64> = procs.split(':').map(|x| x.parse().unwrap_or(0)).collect();

  match parts[..] {
    [_, 0, p, e] => (e, p, false),
    [_, s, _, m] if m > 0 => (m, s, true),
    [_, p, e, _] | [_, p, e] => (e, p, false),
    _ => (0, 0, false),
  }
}

// Static hardware fields obtainable either via `system_profiler` or directly via
// sysctl/IOKit. Kept separate from SocInfo so the two sourcing strategies below
// don't need to touch the CPU/GPU frequency tables, which are always read via IOKit.
#[derive(Debug)]
pub(crate) struct HwInfo {
  pub(crate) chip_name: String,
  pub(crate) mac_model: String,
  pub(crate) memory_gb: u16,
  /// CPU tiers from the lowest to the highest.
  pub(crate) cpu_tiers: CpuTiers,
  pub(crate) gpu_cores: u8,
}

/// Core counts and labels of the CPU tiers, from the lowest to the highest.
pub(crate) type CpuTiers = Vec<(u8, &'static str)>;

/// Read a string sysctl value by name.
pub(crate) fn sysctl_str(name: &str) -> Option<String> {
  let cname = CString::new(name).ok()?;
  unsafe {
    let mut size: usize = 0;
    let ret = libc::sysctlbyname(cname.as_ptr(), null_mut(), &mut size, null_mut(), 0);
    if ret != 0 || size == 0 {
      return None;
    }

    let mut buf = vec![0u8; size];
    let ret =
      libc::sysctlbyname(cname.as_ptr(), buf.as_mut_ptr() as *mut c_void, &mut size, null_mut(), 0);
    if ret != 0 {
      return None;
    }

    buf.truncate(size.saturating_sub(1)); // drop trailing NUL
    String::from_utf8(buf).ok()
  }
}

fn sysctl_buf<const N: usize>(name: &str) -> Option<[u8; N]> {
  let cname = CString::new(name).ok()?;
  let mut buf = [0; N];
  let mut size = N;
  let ret = unsafe {
    libc::sysctlbyname(cname.as_ptr(), buf.as_mut_ptr().cast(), &mut size, null_mut(), 0)
  };
  (ret == 0).then_some(buf)
}

pub(crate) fn sysctl_u32(name: &str) -> Option<u32> {
  sysctl_buf(name).map(u32::from_ne_bytes)
}

fn sysctl_u64(name: &str) -> Option<u64> {
  sysctl_buf(name).map(u64::from_ne_bytes)
}

/// `kern.memorystatus_level`, readable without root.
pub(crate) fn memory_status_raw() -> Option<u32> {
  sysctl_u32("kern.memorystatus_level")
}

/// Memory pressure in percent as in Activity Monitor, which reads the same level through
/// `memorystatus_get_level()` and shows 100 minus it. `None` for a level above 100.
pub(crate) fn memory_pressure_percent(raw: u32) -> Option<u8> {
  u8::try_from(raw).ok().and_then(|x| 100u8.checked_sub(x))
}

/// The kernel's memory pressure level as the raw sysctl value; readable without root.
pub(crate) fn memory_pressure_raw() -> Option<u32> {
  sysctl_u32("kern.memorystatus_vm_pressure_level")
}

/// 0 normal, 1 warning, 2 critical from the sysctl value: XNU returns its
/// `NOTE_MEMORYSTATUS_PRESSURE_*` flags (`bsd/sys/event_private.h`), the same as
/// `DISPATCH_MEMORYPRESSURE_*` (1, 2, 4), see `sysctl_memorystatus_vm_pressure_level` in
/// `bsd/kern/kern_memorystatus_notify.c`.
pub(crate) fn memory_pressure_level(raw: u32) -> Option<u8> {
  match raw {
    1 => Some(0),
    2 => Some(1),
    4 => Some(2),
    _ => None,
  }
}

/// Read an integer CFNumber property from an IORegistry properties dictionary.
fn cfnum_get_i64(dict: CFDictionaryRef, key: &str) -> Option<i64> {
  let obj = cfdict_get_val(dict, key)? as CFNumberRef;
  let mut val: i64 = 0;
  let ok = unsafe { CFNumberGetValue(obj, kCFNumberSInt64Type, &mut val as *mut _ as *mut c_void) };
  ok.then_some(val)
}

// perflevel0 is Apple's highest-capability CPU cluster, the last perflevel is the lowest.
// The perflevel names label the tiers when they are all known, as read on real machines:
// Performance / Efficiency on M1 and M2, Super / Performance on an M5 Max (issue #47), and
// Super / Efficiency on the base M5. Without names (macOS 12.1 has none), the labels follow the
// chip: E/P on M1-M4, P/S on M5 Pro/Max, E/P/S for the three tiers of M6, which runs 2 Super +
// 4 Performance + 6 Efficiency cores on the base chip (issue #80; IORegistry cluster-type P x2,
// M x4, E x6 in exelban/stats#3668). Its perflevel names haven't been seen yet. A macOS VM has
// one perflevel, "Standard", of no known core type: a single tier `_`, the core type unknown.
pub(crate) fn tiers_from_perflevels(
  perflevel_cores: &[u32],
  perflevel_names: &[Option<String>],
  chip_name: &str,
) -> Option<CpuTiers> {
  let is_legacy = ["M1", "M2", "M3", "M4", "A1"].iter().any(|x| chip_name.contains(x));
  let tiers = match *perflevel_cores {
    [cores] => return Some(vec![(cores as u8, "_")]),
    [hi, lo] if is_legacy => vec![(lo as u8, "E"), (hi as u8, "P")],
    [hi, lo] => vec![(lo as u8, "P"), (hi as u8, "S")],
    [hi, mid, lo] => vec![(lo as u8, "E"), (mid as u8, "P"), (hi as u8, "S")],
    _ => return None,
  };

  // names come highest first, tiers lowest first
  let label = |name: &Option<String>| match name.as_deref()? {
    "Efficiency" => Some("E"),
    "Performance" => Some("P"),
    "Super" => Some("S"),
    _ => None,
  };
  let labels = perflevel_names.iter().rev().map(label).collect::<Option<Vec<_>>>();
  match labels {
    Some(labels) if labels.len() == tiers.len() => {
      Some(tiers.into_iter().zip(labels).map(|((cores, _), label)| (cores, label)).collect())
    }
    _ => Some(tiers),
  }
}

fn cpu_tier_counts(chip_name: &str) -> Option<CpuTiers> {
  let nperflevels = sysctl_u32("hw.nperflevels")?;
  let perflevel_cores = (0..nperflevels)
    .map(|i| sysctl_u32(&format!("hw.perflevel{i}.physicalcpu")))
    .collect::<Option<Vec<_>>>()?;
  let perflevel_names =
    (0..nperflevels).map(|i| sysctl_str(&format!("hw.perflevel{i}.name"))).collect::<Vec<_>>();
  tiers_from_perflevels(&perflevel_cores, &perflevel_names, chip_name)
}

/// Read hardware descriptor fields via sysctl and IORegistry only (no subprocess).
pub(crate) fn hw_native() -> WithError<HwInfo> {
  let chip_name = sysctl_str("machdep.cpu.brand_string").ok_or("Failed to read chip name")?;
  let mac_model = sysctl_str("hw.model").ok_or("Failed to read mac model")?;
  let memory_gb =
    sysctl_u64("hw.memsize").ok_or("Failed to read memory size")? / (1024 * 1024 * 1024);
  let cpu_tiers = cpu_tier_counts(&chip_name).ok_or("Failed to read CPU core topology")?;

  let mut gpu_cores = 0u8;
  for (entry, name) in IOServiceIterator::new("AGXAccelerator")? {
    if let Ok(item) = cfio_get_props(entry, name) {
      if let Some(cores) = cfnum_get_i64(item, "gpu-core-count") {
        gpu_cores = cores as u8;
      }
      unsafe { CFRelease(item as _) }
    }
  }

  Ok(HwInfo { chip_name, mac_model, memory_gb: memory_gb as u16, cpu_tiers, gpu_cores })
}

/// Hardware and display report of `system_profiler` (~250-300ms subprocess spawn).
pub(crate) fn profiler_report() -> WithError<serde_json::Value> {
  let out = std::process::Command::new("system_profiler")
    .args(["SPHardwareDataType", "SPDisplaysDataType", "-json"])
    .output()?;
  let out = std::str::from_utf8(&out.stdout)?;
  Ok(serde_json::from_str::<serde_json::Value>(out)?)
}

/// Read hardware descriptor fields via `system_profiler`.
///
/// Deprecated fallback, to be removed: its text format changes between macOS releases (15, 26,
/// 27), while `hw_native` reads the same data from sysctl and IORegistry.
pub(crate) fn hw_from_profiler() -> WithError<HwInfo> {
  Ok(hw_from_profiler_report(&profiler_report()?))
}

pub(crate) fn hw_from_profiler_report(out: &serde_json::Value) -> HwInfo {
  // SPHardwareDataType.0.chip_type
  let chip_name = out["SPHardwareDataType"][0]["chip_type"].as_str();
  let chip_name = chip_name.unwrap_or("Unknown chip").to_string();

  // SPHardwareDataType.0.machine_model
  let mac_model = out["SPHardwareDataType"][0]["machine_model"].as_str();
  let mac_model = mac_model.unwrap_or("Unknown model").to_string();

  // SPHardwareDataType.0.physical_memory -> "x GB"
  let mem_gb = out["SPHardwareDataType"][0]["physical_memory"].as_str();
  let mem_gb = mem_gb.and_then(|x| x.strip_suffix(" GB")).and_then(|x| x.parse::<u64>().ok());
  let mem_gb = mem_gb.unwrap_or(0);

  // SPHardwareDataType.0.number_processors -> "proc x:y:z" or "proc x:y:z:w"
  let number_processors = out["SPHardwareDataType"][0]["number_processors"].as_str().unwrap_or("");
  let (ecpu_cores, pcpu_cores, has_mcpu) = parse_cpu_cores(number_processors);

  // SPDisplaysDataType.0.sppci_cores
  let gpu_cores = out["SPDisplaysDataType"][0]["sppci_cores"].as_str();
  let gpu_cores = gpu_cores.unwrap_or("0").parse::<u64>().unwrap_or(0);

  HwInfo {
    chip_name,
    mac_model,
    memory_gb: mem_gb as u16,
    cpu_tiers: match has_mcpu {
      true => vec![(ecpu_cores as u8, "P"), (pcpu_cores as u8, "S")],
      false => vec![(ecpu_cores as u8, "E"), (pcpu_cores as u8, "P")],
    },
    gpu_cores: gpu_cores as u8,
  }
}

/// `cluster-type` of each CPU core from IORegistry (`cpuN` devices): `E`, `M` or `P`.
pub(crate) fn cpu_cluster_types() -> WithError<Vec<String>> {
  let mut types = Vec::new();
  for (entry, name) in IOServiceIterator::new("IOPlatformDevice")? {
    let id = name.strip_prefix("cpu").unwrap_or_default();
    if id.is_empty() || !id.bytes().all(|x| x.is_ascii_digit()) {
      continue;
    }

    // "-" for a core without a readable type, so the counts still cover every core
    let mut cluster_type = "-".to_string();
    if let Ok(item) = cfio_get_props(entry, name) {
      if let Some(data) = cfdict_data(item, "cluster-type") {
        cluster_type = String::from_utf8_lossy(&data).trim_end_matches('\0').to_string();
      }
      unsafe { CFRelease(item as _) }
    }
    types.push(cluster_type);
  }
  Ok(types)
}

// CPU tiers with their frequency tables: the E-complex table for the lowest tier, the P-complex one
// for the tiers above it. M6 Performance cores share the P complex and its states with the Super
// cores: IOReport lists PACC0_PCPU0-1 and PACC0_MCPU2-5 with the same 20 states, and no other CPU
// complex than EACC and PACC0 (issue #80, exelban/stats#3668). That a Performance core also runs
// at the P table's frequency in each state is assumed: not yet checked against powermetrics on
// M6, and an M5 Max gives its Performance cores a table of their own (voltage-states23-sram).
pub(crate) fn cpu_tier_infos(
  tiers: &CpuTiers,
  ecpu_freqs: &[u32],
  pcpu_freqs: &[u32],
) -> Vec<CpuTierInfo> {
  let tier = |(i, &(cores, label)): (usize, &(u8, &str))| CpuTierInfo {
    label: label.into(),
    cores,
    freqs: if i == 0 { ecpu_freqs } else { pcpu_freqs }.to_vec(),
  };
  tiers.iter().enumerate().map(tier).collect()
}

fn load_soc_info() -> WithError<SocInfo> {
  let hw = match hw_native() {
    Ok(hw) => hw,
    Err(_) => hw_from_profiler()?,
  };

  let cpu_scale = cpu_freq_scale(&hw.chip_name);
  let gpu_scale: u32 = 1000 * 1000; // MHz
  let (mut ecpu_freqs, mut pcpu_freqs, mut gpu_freqs) = (Vec::new(), Vec::new(), Vec::new());
  let mut has_pmgr = false;

  // CPU/GPU frequencies always come from IOKit directly, regardless of how the
  // rest of the hardware descriptor above was sourced.
  for (entry, name) in IOServiceIterator::new("AppleARMIODevice")? {
    if is_pmgr_node(&name) {
      has_pmgr = true;
      let item = cfio_get_props(entry, name)?;
      // 1) `strings /usr/bin/powermetrics | grep voltage-states` uses non-sram keys but their
      //    values are zero, so sram used here; it looks valid.
      // 2) sudo powermetrics --samplers cpu_power -i 1000 -n 1 | grep "active residency" | grep
      //    "Cluster"
      // First node with a table wins, so a stub node can't clobber real values.
      if ecpu_freqs.is_empty()
        && let Some(f) = cpu_freqs(item, "voltage-states1-sram", true, cpu_scale)
      {
        ecpu_freqs = f;
      }
      if pcpu_freqs.is_empty()
        && let Some(f) = cpu_freqs(item, "voltage-states5-sram", false, cpu_scale)
      {
        pcpu_freqs = f;
      }

      if gpu_freqs.is_empty()
        && let Some((_, freqs)) = get_dvfs_mhz(item, "voltage-states9")
      {
        gpu_freqs = to_mhz(freqs, gpu_scale);
      }
      unsafe { CFRelease(item as _) }
    }
  }

  let freqs = has_pmgr.then_some((ecpu_freqs, pcpu_freqs, gpu_freqs));
  let mac_name = mac_name().unwrap_or_default();
  Ok(SocInfo { vm: in_vm(), mac_name, ..soc_info_from(hw, freqs)? })
}

/// Whether macOS runs in a virtual machine: `kern.hv_vmm_present` is 1 there, 0 or absent on a Mac.
fn in_vm() -> bool {
  sysctl_u32("kern.hv_vmm_present").is_some_and(|x| x != 0)
}

/// SoC info of `hw` with the (lowest CPU tier, CPU tiers above it, GPU) frequency tables of the
/// `pmgr` nodes, or None without a `pmgr` node: a VM has none and no tables. A `pmgr` node without
/// CPU tables is a chip that keeps them elsewhere and needs support, so it fails.
fn soc_info_from(hw: HwInfo, freqs: Option<(Vec<u32>, Vec<u32>, Vec<u32>)>) -> WithError<SocInfo> {
  if freqs.as_ref().is_some_and(|(ecpu, pcpu, _)| ecpu.is_empty() || pcpu.is_empty()) {
    return Err("No CPU frequencies found".into());
  }
  let (ecpu_freqs, pcpu_freqs, gpu_freqs) = freqs.unwrap_or_default();

  let info = SocInfo {
    cpu_tiers: cpu_tier_infos(&hw.cpu_tiers, &ecpu_freqs, &pcpu_freqs),
    chip_name: hw.chip_name,
    mac_model: hw.mac_model,
    memory_gb: hw.memory_gb,
    gpu_cores: hw.gpu_cores,
    gpu_freqs,
    ..Default::default()
  };
  Ok(info.with_deprecated_tiers())
}

/// Load cached static SoC information for the current machine.
pub fn get_soc_info() -> WithError<SocInfo> {
  if let Some(info) = SOC_INFO_CACHE.get() {
    return Ok(info.clone());
  }

  let info = load_soc_info()?;
  let _ = SOC_INFO_CACHE.set(info.clone());
  Ok(info)
}

// MARK: IOReport

struct IOReportChannels {
  chan: CFMutableDictionaryRef,
  source: CFDictionaryRef,
  selected: CFMutableArrayRef,
}

impl Drop for IOReportChannels {
  fn drop(&mut self) {
    unsafe {
      CFRelease(self.chan as _);
      CFRelease(self.selected as _);
      CFRelease(self.source as _);
    }
  }
}

fn clpc_energy_channel(
  driver: u64,
  id: u64,
  name: &str,
  unit: &str,
) -> CFMutableDictionary<CFString, CFType> {
  // IOReportTypes.h: simple integer, power category, one element; energy in nJ or mJ.
  let channel_type = 1i64 | (2 << 16) | (1 << 32);
  let unit = (3i64 << 56) | ((if unit == "mJ" { 124i64 } else { 118 }) << 32);
  let legend = CFArray::from_CFTypes(&[
    CFNumber::from(id as i64).into_CFType(),
    CFNumber::from(channel_type).into_CFType(),
    CFString::new(name).into_CFType(),
  ]);
  let info = CFDictionary::from_CFType_pairs(&[(
    CFString::new("IOReportChannelUnit"),
    CFNumber::from(unit),
  )]);
  let channel = CFDictionary::from_CFType_pairs(&[
    (CFString::new("DriverID"), CFNumber::from(driver as i64).into_CFType()),
    (CFString::new("DriverName"), CFString::new("AppleCLPC").into_CFType()),
    (CFString::new("IOReportGroupName"), CFString::new("CLPC").into_CFType()),
    (CFString::new("IOReportSubGroupName"), CFString::new("Energy Counters").into_CFType()),
    (CFString::new("IOReportChannelInfo"), info.into_CFType()),
    (CFString::new("LegendChannel"), legend.into_CFType()),
  ]);
  // IOReport's getters cache derived fields in the channel dictionary.
  CFMutableDictionary::from(&channel)
}

fn cfio_add_clpc_channels(selected: CFMutableArrayRef, filter: Option<ChannelFilterRef<'_>>) {
  let Some(os_version) = sysctl_str("kern.osproductversion") else { return };
  let Ok(services) = IOServiceIterator::new("AppleCLPC") else { return };
  for (entry, name) in services {
    let mut driver = 0;
    let result = unsafe { IORegistryEntryGetRegistryEntryID(entry, &mut driver) };
    let props = if result == 0 { cfio_get_props(entry, name).ok() } else { None };
    unsafe { IOObjectRelease(entry) };
    let Some(props) = props else { continue };
    let channels = cfdict_get_val(props, "CFBundleIdentifier").and_then(|value| {
      let bundle = unsafe { CFType::wrap_under_get_rule(value) }.downcast::<CFString>()?;
      crate::clpc::energy_channels(&bundle.to_string(), &os_version)
    });
    unsafe { CFRelease(props as _) };
    let Some(channels) = channels else { continue };

    cfio_append_clpc_channels(selected, driver, &channels, filter);
  }
}

fn cfio_append_clpc_channels(
  selected: CFMutableArrayRef,
  driver: u64,
  channels: &[(u64, &str, &str)],
  filter: Option<ChannelFilterRef<'_>>,
) {
  for &(id, name, unit) in channels {
    if filter.is_some_and(|f| !f("CLPC", "Energy Counters", name, unit)) {
      continue;
    }

    let exists = (0..unsafe { CFArrayGetCount(selected) }).any(|i| {
      let item = unsafe { CFArrayGetValueAtIndex(selected, i) } as CFDictionaryRef;
      // Alternate table indices can resolve to the same underlying CLPC counter.
      unsafe {
        IOReportChannelGetDriverID(item) == driver
          && IOReportChannelGetChannelID(item) as u32 == id as u32
      }
    });
    if !exists {
      let channel = clpc_energy_channel(driver, id, name, unit);
      unsafe { CFArrayAppendValue(selected, channel.as_CFTypeRef()) };
    }
  }
}

fn cfio_get_chan(filter: Option<ChannelFilterRef<'_>>) -> WithError<IOReportChannels> {
  let all_channels = unsafe { IOReportCopyAllChannels(0, 0) };
  if all_channels.is_null() {
    return Err("Failed to get channels".into());
  }

  let Some(channel_array) = cfdict_get_val(all_channels, "IOReportChannels") else {
    unsafe { CFRelease(all_channels as _) };
    return Err("Failed to get channels".into());
  };
  let channel_array = channel_array as CFArrayRef;

  let size = unsafe { CFDictionaryGetCount(all_channels) };
  let chan = unsafe { CFDictionaryCreateMutableCopy(kCFAllocatorDefault, size, all_channels) };

  let count = unsafe { CFArrayGetCount(channel_array) };
  let selected = unsafe { CFArrayCreateMutable(kCFAllocatorDefault, 0, &kCFTypeArrayCallBacks) };

  for i in 0..count {
    let item = unsafe { CFArrayGetValueAtIndex(channel_array, i) } as CFDictionaryRef;
    let group = cfio_get_group(item);
    let subgroup = cfio_get_subgroup(item);
    let channel = cfio_get_channel(item);
    let unit = from_cfstr(unsafe { IOReportChannelGetUnitLabel(item) }).trim().to_string();
    if filter.is_none_or(|f| f(&group, &subgroup, &channel, &unit)) {
      unsafe { CFArrayAppendValue(selected, item as _) };
    }
  }
  cfio_add_clpc_channels(selected, filter);

  let key = cfstr("IOReportChannels");
  unsafe {
    CFDictionarySetValue(chan, key as _, selected as _);
    CFRelease(key as _);
  }

  Ok(IOReportChannels { chan, source: all_channels, selected })
}

fn cfio_channel_metadata(channels: CFDictionaryRef) -> Vec<(String, String, String, String)> {
  let Some(channel_array) = cfdict_get_val(channels, "IOReportChannels") else {
    return Vec::new();
  };
  let channel_array = channel_array as CFArrayRef;
  let count = unsafe { CFArrayGetCount(channel_array) };
  let mut metadata = Vec::with_capacity(count as usize);

  for i in 0..count {
    let item = unsafe { CFArrayGetValueAtIndex(channel_array, i) } as CFDictionaryRef;
    metadata.push((
      cfio_get_group(item),
      cfio_get_subgroup(item),
      cfio_get_channel(item),
      from_cfstr(unsafe { IOReportChannelGetUnitLabel(item) }).trim().to_string(),
    ));
  }

  metadata
}

fn cfio_get_subs(
  chan: CFMutableDictionaryRef,
) -> WithError<(IOReportSubscriptionRef, CFMutableDictionaryRef)> {
  let mut subscribed = null_mut();
  let rs = unsafe { IOReportCreateSubscription(null(), chan, &mut subscribed, 0, null()) };
  if rs.is_null() || subscribed.is_null() {
    unsafe {
      if !rs.is_null() {
        CFRelease(rs as _);
      }
      if !subscribed.is_null() {
        CFRelease(subscribed as _);
      }
    }
    return Err("Failed to create subscription".into());
  }

  // Use the subscription's channel dictionary; unsupported reports may be omitted.
  Ok((rs, subscribed))
}

/// IOReport subscription used to sample Apple Silicon power and residency counters.
pub struct IOReport {
  subs: IOReportSubscriptionRef,
  chan: CFMutableDictionaryRef,
  prev: Option<(CFDictionaryRef, std::time::Instant)>,
}

impl IOReport {
  /// Subscribe to discovered scalar CLPC reports alongside independent legacy energy channels.
  /// Report names are hexadecimal IDs; their units are provisional until verified.
  #[cfg(feature = "app")]
  #[doc(hidden)]
  pub fn with_clpc_reports(driver: u64, ids: &[u64]) -> WithError<Self> {
    let filter = |group: &str, subgroup: &str, channel: &str, unit: &str| {
      group == "Energy Model" || crate::shared::is_pmp_ane_channel(group, subgroup, channel, unit)
    };
    let channels = cfio_get_chan(Some(&filter))?;
    for id in ids {
      let channel = clpc_energy_channel(driver, *id, &format!("0x{id:016x}"), "nJ");
      unsafe { CFArrayAppendValue(channels.selected, channel.as_CFTypeRef()) };
    }
    let (subs, chan) = cfio_get_subs(channels.chan)?;
    Ok(Self { subs, chan, prev: None })
  }

  /// Subscription to the channels `filter` selects, or None when it selects none (a VM).
  fn from_filter(filter: Option<ChannelFilterRef<'_>>) -> WithError<Option<Self>> {
    let channels = cfio_get_chan(filter)?;
    if unsafe { CFArrayGetCount(channels.selected) } == 0 {
      return Ok(None);
    }
    let (subs, chan) = cfio_get_subs(channels.chan)?;
    Ok(Some(Self { subs, chan, prev: None }))
  }

  /// Subscribe to IOReport channels by group and optional subgroup.
  pub fn new(channels: Vec<(&str, Option<&str>)>) -> WithError<Self> {
    let filter = |group: &str, subgroup: &str, _channel: &str, _unit: &str| {
      cfio_channel_matches(&channels, group, subgroup)
    };
    Self::from_filter(Some(&filter))?.ok_or_else(|| "No IOReport channels found".into())
  }

  pub(crate) fn with_filter(filter: Option<ChannelFilter>) -> WithError<Option<Self>> {
    match filter {
      Some(filter) => Self::from_filter(Some(&filter)),
      None => Self::from_filter(None),
    }
  }

  /// Whether a subscribed channel is in `group`.
  pub(crate) fn has_group(&self, group: &str) -> bool {
    cfio_channel_metadata(self.chan).iter().any(|x| x.0 == group)
  }

  /// Whether `channel` of `group` is subscribed.
  pub(crate) fn has_channel(&self, group: &str, channel: &str) -> bool {
    cfio_channel_metadata(self.chan).iter().any(|x| x.0 == group && x.2 == channel)
  }

  /// Collect one delta sample over `duration` milliseconds.
  pub fn get_sample(&self, duration: u64) -> IOReportIterator {
    unsafe {
      let sample1 = IOReportCreateSamples(self.subs, self.chan, null());
      std::thread::sleep(std::time::Duration::from_millis(duration));
      let sample2 = IOReportCreateSamples(self.subs, self.chan, null());

      let sample3 = IOReportCreateSamplesDelta(sample1, sample2, null());
      CFRelease(sample1 as _);
      CFRelease(sample2 as _);
      IOReportIterator::from_sample(sample3)
    }
  }

  fn raw_sample(&self) -> (CFDictionaryRef, std::time::Instant) {
    (unsafe { IOReportCreateSamples(self.subs, self.chan, null()) }, std::time::Instant::now())
  }

  /// Replace the baseline with a fresh snapshot, without calculating a delta.
  pub(crate) fn reset_sample(&mut self) {
    if let Some(prev) = self.prev.replace(self.raw_sample()) {
      unsafe { CFRelease(prev.0 as _) };
    }
  }

  /// Collect a delta since the preceding call or reset, without waiting.
  ///
  /// Returns the actual interval between snapshots, with a minimum of 1 ns.
  pub(crate) fn get_sample_now(&mut self) -> (IOReportIterator, Duration) {
    let prev = match self.prev {
      Some(x) => x,
      None => self.raw_sample(),
    };

    let next = self.raw_sample();
    let diff = unsafe { IOReportCreateSamplesDelta(prev.0, next.0, null()) };
    unsafe { CFRelease(prev.0 as _) };

    let elapsed = next.1.duration_since(prev.1).max(Duration::from_nanos(1));
    self.prev = Some(next);

    (IOReportIterator::from_sample(diff), elapsed)
  }

  /// Collect multiple delta samples across one sampling window.
  pub fn get_samples(&mut self, duration: u64, count: usize) -> Vec<(IOReportIterator, u64)> {
    let count = count.clamp(1, 32);
    let mut samples: Vec<(IOReportIterator, u64)> = Vec::with_capacity(count);

    let mut prev = match self.prev {
      Some(x) => x,
      None => self.raw_sample(),
    };

    let started_at = prev.1;
    for i in 1..=count {
      // Keep the requested sampling window stable: IOReportCreateSamples time should not
      // accumulate as drift on top of the caller's interval.
      let target_msec = duration.saturating_mul(i as u64) / count as u64;
      let target_at = started_at + std::time::Duration::from_millis(target_msec);
      let now = std::time::Instant::now();
      if target_at > now {
        std::thread::sleep(target_at.duration_since(now));
      }

      let next = self.raw_sample();
      let diff = unsafe { IOReportCreateSamplesDelta(prev.0, next.0, null()) };
      unsafe { CFRelease(prev.0 as _) };

      let elapsed = next.1.duration_since(prev.1).as_millis() as u64;
      prev = next;

      samples.push((IOReportIterator::from_sample(diff), elapsed.max(1)));
    }

    self.prev = Some(prev);
    samples
  }
}

impl Drop for IOReport {
  fn drop(&mut self) {
    unsafe {
      CFRelease(self.chan as _);
      CFRelease(self.subs as _);
      if let Some(prev) = self.prev {
        CFRelease(prev.0 as _);
      }
    }
  }
}

// MARK: IOHID Bindings
// referenced from: https://github.com/freedomtan/sensors/blob/master/sensors/sensors.m

#[repr(C)]
struct IOHIDServiceClient(libc::c_void);

#[repr(C)]
struct IOHIDEventSystemClient(libc::c_void);

#[repr(C)]
struct IOHIDEvent(libc::c_void);

type IOHIDServiceClientRef = *const IOHIDServiceClient;
type IOHIDEventSystemClientRef = *const IOHIDEventSystemClient;
type IOHIDEventRef = *const IOHIDEvent;

const kHIDPage_AppleVendor: i32 = 0xff00;
const kHIDUsage_AppleVendor_TemperatureSensor: i32 = 0x0005;

const kIOHIDEventTypeTemperature: i64 = 15;
const kIOHIDEventTypePower: i64 = 25;

#[link(name = "IOKit", kind = "framework")]
#[rustfmt::skip]
unsafe extern "C" {
  fn IOHIDEventSystemClientCreate(allocator: CFAllocatorRef) -> IOHIDEventSystemClientRef;
  fn IOHIDEventSystemClientSetMatching(a: IOHIDEventSystemClientRef, b: CFDictionaryRef) -> i32;
  fn IOHIDEventSystemClientCopyServices(a: IOHIDEventSystemClientRef) -> CFArrayRef;
  fn IOHIDServiceClientCopyProperty(a: IOHIDServiceClientRef, b: CFStringRef) -> CFStringRef;
  fn IOHIDServiceClientCopyEvent(a: IOHIDServiceClientRef, v0: i64, v1: i32, v2: i64) -> IOHIDEventRef;
  fn IOHIDEventGetFloatValue(event: IOHIDEventRef, field: i64) -> f64;
}

// MARK: IOHIDSensors

/// IOHID temperature sensor reader.
pub struct IOHIDSensors {
  sensors: CFDictionaryRef,
}

impl IOHIDSensors {
  /// Create an IOHID temperature sensor reader.
  pub fn new() -> WithError<Self> {
    let keys = [cfstr("PrimaryUsagePage"), cfstr("PrimaryUsage")];
    let nums = [cfnum(kHIDPage_AppleVendor), cfnum(kHIDUsage_AppleVendor_TemperatureSensor)];

    let sensors = unsafe {
      CFDictionaryCreate(
        kCFAllocatorDefault,
        keys.as_ptr() as _,
        nums.as_ptr() as _,
        2,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks,
      )
    };

    Ok(Self { sensors })
  }

  /// Read temperature sensor values as `(sensor_name, celsius)`.
  pub fn get_metrics(&self) -> Vec<(String, f32)> {
    unsafe {
      let system = match IOHIDEventSystemClientCreate(kCFAllocatorDefault) {
        x if x.is_null() => return vec![],
        x => x,
      };

      IOHIDEventSystemClientSetMatching(system, self.sensors);

      let services = match IOHIDEventSystemClientCopyServices(system) {
        x if x.is_null() => return vec![],
        x => x,
      };

      let mut items = vec![] as Vec<(String, f32)>;
      for i in 0..CFArrayGetCount(services) {
        let sc = match CFArrayGetValueAtIndex(services, i) as IOHIDServiceClientRef {
          x if x.is_null() => continue,
          x => x,
        };

        let name = match IOHIDServiceClientCopyProperty(sc, cfstr("Product")) {
          x if x.is_null() => continue,
          x => from_cfstr(x),
        };

        let event = match IOHIDServiceClientCopyEvent(sc, kIOHIDEventTypeTemperature, 0, 0) {
          x if x.is_null() => continue,
          x => x,
        };

        let temp = IOHIDEventGetFloatValue(event, kIOHIDEventTypeTemperature << 16);
        CFRelease(event as _);
        if temp <= 0.0 || temp > 150.0 {
          continue;
        }
        items.push((name, temp as f32));
      }

      CFRelease(services as _);
      CFRelease(system as _);

      items.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
      items
    }
  }
}

impl Drop for IOHIDSensors {
  fn drop(&mut self) {
    unsafe { CFRelease(self.sensors as _) };
  }
}

// MARK: SMC Bindings

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
  fn mach_task_self() -> u32;
  fn IOServiceOpen(device: u32, a: u32, b: u32, c: *mut u32) -> i32;
  fn IOServiceClose(conn: u32) -> i32;
  fn IOConnectCallStructMethod(
    conn: u32,
    selector: u32,
    ival: *const c_void,
    isize: usize,
    oval: *mut c_void,
    osize: *mut usize,
  ) -> i32;
}

#[repr(C)]
#[derive(Debug, Default)]
/// SMC protocol version payload.
pub struct KeyDataVer {
  /// SMC protocol major version.
  pub major: u8,
  /// SMC protocol minor version.
  pub minor: u8,
  /// SMC protocol build number.
  pub build: u8,
  /// Reserved SMC protocol byte.
  pub reserved: u8,
  /// SMC protocol release number.
  pub release: u16,
}

#[repr(C)]
#[derive(Debug, Default)]
/// SMC power limit payload.
pub struct PLimitData {
  /// Payload version.
  pub version: u16,
  /// Payload length.
  pub length: u16,
  /// CPU power limit field.
  pub cpu_p_limit: u32,
  /// GPU power limit field.
  pub gpu_p_limit: u32,
  /// Memory power limit field.
  pub mem_p_limit: u32,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
/// Metadata describing an SMC key value.
pub struct KeyInfo {
  /// Size of the SMC value payload in bytes.
  pub data_size: u32,
  /// FourCC data type for the SMC value.
  pub data_type: u32,
  /// SMC key attributes.
  pub data_attributes: u8,
}

#[repr(C)]
#[derive(Debug, Default)]
/// Raw SMC request/response payload.
pub struct KeyData {
  /// Four-byte SMC key encoded as a big-endian integer.
  pub key: u32,
  /// SMC protocol version data.
  pub vers: KeyDataVer,
  /// Power limit payload.
  pub p_limit_data: PLimitData,
  /// SMC key metadata.
  pub key_info: KeyInfo,
  /// SMC result byte.
  pub result: u8,
  /// SMC status byte.
  pub status: u8,
  /// 8-bit command/data field.
  pub data8: u8,
  /// 32-bit command/data field.
  pub data32: u32,
  /// Raw SMC value bytes.
  pub bytes: [u8; 32],
}

#[derive(Debug, Clone)]
/// Decoded SMC sensor value.
pub struct SensorVal {
  /// Four-byte SMC key name.
  pub name: String,
  /// FourCC unit/data type string.
  pub unit: String,
  /// Raw sensor bytes.
  pub data: Vec<u8>,
}

// MARK: SMC

#[allow(clippy::upper_case_acronyms)]
/// Apple System Management Controller connection.
pub struct SMC {
  conn: u32,
  keys: HashMap<u32, KeyInfo>,
}

impl SMC {
  /// Open an SMC connection.
  pub fn new() -> WithError<Self> {
    Self::open()?.ok_or_else(|| "AppleSMC not found".into())
  }

  /// Open an SMC connection, or None without an SMC service (a VM).
  pub(crate) fn open() -> WithError<Option<Self>> {
    let mut conn = 0;

    for (device, name) in IOServiceIterator::new("AppleSMC")? {
      if name == "AppleSMCKeysEndpoint" {
        let rs = unsafe { IOServiceOpen(device, mach_task_self(), 0, &mut conn) };
        if rs != 0 {
          return Err(format!("IOServiceOpen: {}", rs).into());
        }
      }
    }

    Ok((conn != 0).then(|| Self { conn, keys: HashMap::new() }))
  }

  fn read(&self, input: &KeyData) -> WithError<KeyData> {
    let ival = input as *const _ as _;
    let ilen = size_of::<KeyData>();
    let mut oval = KeyData::default();
    let mut olen = size_of::<KeyData>();

    let rs = unsafe {
      IOConnectCallStructMethod(self.conn, 2, ival, ilen, &mut oval as *mut _ as _, &mut olen)
    };

    if rs != 0 {
      // println!("{:?}", input);
      return Err(format!("IOConnectCallStructMethod: {}", rs).into());
    }

    if oval.result == 132 {
      return Err("SMC key not found".into());
    }

    if oval.result != 0 {
      return Err(format!("SMC error: {}", oval.result).into());
    }

    Ok(oval)
  }

  fn parse_key(key: &str) -> WithError<u32> {
    if key.len() != 4 {
      return Err("SMC key must be 4 bytes long".into());
    }

    Ok(key.bytes().fold(0, |acc, x| (acc << 8) + x as u32))
  }

  fn read_key_info_by_id(&mut self, key: u32) -> WithError<KeyInfo> {
    if let Some(key_info) = self.keys.get(&key) {
      // println!("cache hit for {}", key);
      return Ok(*key_info);
    }

    let ival = KeyData { data8: 9, key, ..Default::default() };
    let oval = self.read(&ival)?;
    self.keys.insert(key, oval.key_info);
    Ok(oval.key_info)
  }

  /// Read an SMC key name by numeric index.
  pub fn key_by_index(&self, index: u32) -> WithError<String> {
    let ival = KeyData { data8: 8, data32: index, ..Default::default() };
    let oval = self.read(&ival)?;
    Ok(std::str::from_utf8(&oval.key.to_be_bytes()).unwrap().to_string())
  }

  /// Read metadata for a four-byte SMC key.
  pub fn read_key_info(&mut self, key: &str) -> WithError<KeyInfo> {
    let key = Self::parse_key(key)?;
    self.read_key_info_by_id(key)
  }

  /// Read a raw SMC sensor value by four-byte key.
  pub fn read_val(&mut self, key: &str) -> WithError<SensorVal> {
    let name = key.to_string();
    let key = Self::parse_key(key)?;
    let key_info = self.read_key_info_by_id(key)?;
    let ival = KeyData { data8: 5, key, key_info, ..Default::default() };
    let oval = self.read(&ival)?;

    Ok(SensorVal {
      name,
      unit: std::str::from_utf8(&key_info.data_type.to_be_bytes()).unwrap().to_string(),
      data: oval.bytes[0..key_info.data_size as usize].to_vec(),
    })
  }

  /// Read a four-byte float SMC value.
  pub fn read_float_val(&mut self, key: &str) -> WithError<f32> {
    const FLOAT_TYPE: u32 = 1718383648; // FourCC: "flt "

    let key_id = Self::parse_key(key)?;
    let key_info = self.read_key_info_by_id(key_id)?;
    if key_info.data_size != 4 || key_info.data_type != FLOAT_TYPE {
      return Err(
        format!(
          "SMC key '{}' is not a 4-byte float (size={}, type={})",
          key, key_info.data_size, key_info.data_type
        )
        .into(),
      );
    }

    let ival = KeyData { data8: 5, key: key_id, key_info, ..Default::default() };
    let oval = self.read(&ival)?;

    Ok(f32::from_le_bytes(oval.bytes[0..4].try_into().unwrap()))
  }

  /// Read the number of SMC keys exposed by the current machine.
  pub fn key_count(&mut self) -> WithError<u32> {
    let key = Self::parse_key("#KEY")?;
    let key_info = self.read_key_info_by_id(key)?;
    let ival = KeyData { data8: 5, key, key_info, ..Default::default() };
    let oval = self.read(&ival)?;
    Ok(u32::from_be_bytes(oval.bytes[0..4].try_into().unwrap()))
  }

  /// Enumerate all SMC key names.
  pub fn read_all_keys(&mut self) -> WithError<Vec<String>> {
    let count = self.key_count()?;

    let mut keys = Vec::new();
    for i in 0..count {
      match self.key_by_index(i) {
        Ok(key) => keys.push(key),
        Err(_) => continue,
      }
    }

    Ok(keys)
  }
}

impl Drop for SMC {
  fn drop(&mut self) {
    unsafe {
      IOServiceClose(self.conn);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn battery_needs_percent_charging_and_plugged_state() {
    let key = |x| CFString::new(x).as_CFType();
    let percent = |x: i32| (key("CurrentCapacity"), CFNumber::from(x).as_CFType());
    let charging = (key("IsCharging"), CFBoolean::false_value().as_CFType());
    let plugged = (key("ExternalConnected"), CFBoolean::true_value().as_CFType());
    let read = |pairs: &[(CFType, CFType)]| {
      let battery = battery_from(CFDictionary::from_CFType_pairs(pairs).as_concrete_TypeRef());
      battery.map(|x| (x.percent, x.charging, x.plugged))
    };

    assert_eq!(read(&[percent(87), charging.clone(), plugged.clone()]), Some((87, false, true)));
    assert_eq!(read(&[percent(87), charging.clone()]), None);
    assert_eq!(read(&[percent(87), plugged.clone()]), None);
    assert_eq!(read(&[percent(-1), charging, plugged]), None);
  }

  #[test]
  fn battery_wear_is_beside_the_percent_or_under_battery_data() {
    let key = |x| CFString::new(x).as_CFType();
    let num = |x, v: i32| (key(x), CFNumber::from(v).as_CFType());
    let state = [
      num("CurrentCapacity", 100),
      (key("IsCharging"), CFBoolean::false_value().as_CFType()),
      (key("ExternalConnected"), CFBoolean::true_value().as_CFType()),
    ];
    let wear = |extra: &[(CFType, CFType)]| {
      let dict = CFDictionary::from_CFType_pairs(&[&state[..], extra].concat());
      let battery = battery_from(dict.as_concrete_TypeRef()).unwrap();
      (battery.cycles, battery.capacity, battery.design_capacity)
    };

    // MacBook Air M2 (Mac14,7, macOS 27.2): the capacities are under BatteryData
    let data = [num("AppleRawMaxCapacity", 3943), num("DesignCapacity", 5103)];
    let nested = (key("BatteryData"), CFDictionary::from_CFType_pairs(&data).as_CFType());
    assert_eq!(wear(&[num("CycleCount", 678), nested]), (Some(678), Some(3943), Some(5103)));

    let flat =
      [num("CycleCount", 9), num("AppleRawMaxCapacity", 4469), num("DesignCapacity", 4629)];
    assert_eq!(wear(&flat), (Some(9), Some(4469), Some(4629)));
    assert_eq!(wear(&[num("BatteryData", 1)]), (None, None, None));
  }

  #[test]
  fn battery_service_without_installed_battery_is_no_battery() {
    let key = |x| CFString::new(x).as_CFType();
    let flag = |x, v: bool| {
      (key(x), if v { CFBoolean::true_value() } else { CFBoolean::false_value() }.as_CFType())
    };
    let percent = (key("CurrentCapacity"), CFNumber::from(0).as_CFType());
    let dict = |pairs: &[(CFType, CFType)]| CFDictionary::from_CFType_pairs(pairs);

    // Mac Studio (Mac17,15, macOS 27.2): the service exists, BatteryInstalled = No
    let studio = dict(&[
      percent.clone(),
      flag("IsCharging", false),
      flag("ExternalConnected", true),
      flag("BatteryInstalled", false),
    ]);
    assert!(!battery_installed(studio.as_concrete_TypeRef()));
    assert_eq!(battery_from(studio.as_concrete_TypeRef()), None);

    let laptop = dict(&[
      percent.clone(),
      flag("IsCharging", false),
      flag("ExternalConnected", true),
      flag("BatteryInstalled", true),
    ]);
    assert!(battery_installed(laptop.as_concrete_TypeRef()));
    let battery = battery_from(laptop.as_concrete_TypeRef()).unwrap();
    assert_eq!((battery.percent, battery.charging, battery.plugged), (0, false, true));

    // older macOS without the key: unchanged, counts as a battery
    let no_key = dict(&[percent, flag("IsCharging", false), flag("ExternalConnected", true)]);
    assert!(battery_installed(no_key.as_concrete_TypeRef()));
  }

  #[test]
  fn gpu_memory_needs_both_statistics() {
    let key = |x| CFString::new(x).as_CFType();
    let alloc = (key("Alloc system memory"), CFNumber::from(2000i64).as_CFType());
    let in_use = (key("In use system memory"), CFNumber::from(1000i64).as_CFType());
    let read = |stats: &[(CFType, CFType)]| {
      gpu_memory_from(CFDictionary::from_CFType_pairs(stats).as_concrete_TypeRef())
    };

    assert_eq!(read(&[alloc.clone(), in_use.clone()]), Some([2000, 1000]));
    assert_eq!(read(std::slice::from_ref(&alloc)), None);
    assert_eq!(read(&[in_use]), None);
    assert_eq!(
      read(&[alloc.clone(), (key("In use system memory"), CFNumber::from(-1i64).as_CFType())]),
      None
    );
  }

  #[test]
  fn a_missing_service_reads_nothing_as_on_a_desktop() {
    assert!(read_services("MacmonNoSuchService", |_, _| Some(1)).is_empty());
  }

  #[test]
  fn only_physical_links_count() {
    let link = |name: &[u8], kind| {
      let mut x: libc::ifmibdata = unsafe { std::mem::zeroed() };
      x.ifmd_name.iter_mut().zip(name).for_each(|(a, b)| *a = *b as _);
      x.ifmd_data.ifi_type = kind;
      is_physical(&x)
    };

    assert!(link(b"en0", IFT_ETHER) && link(b"awdl0", IFT_ETHER));
    assert!(!link(b"vmenet0", IFT_ETHER) && !link(b"utun0", 1) && !link(b"lo0", 24));
  }

  #[test]
  fn the_boot_disk_is_not_a_disk_image() {
    assert!(disk_bytes().is_some());
  }

  #[test]
  fn uptime_is_read() {
    assert!(uptime_secs().is_some_and(|x| x > 0));
  }

  #[test]
  fn sample_duration_follows_external_waits_resets_and_consecutive_calls() {
    let mut earliest = std::time::Instant::now();
    if let Some(mut ior) =
      IOReport::with_filter(Some(crate::shared::ioreport_channels_filter)).unwrap()
    {
      ior.reset_sample();
      for delay in [Duration::from_millis(10), Duration::from_millis(30), Duration::ZERO] {
        std::thread::sleep(delay);
        let before = std::time::Instant::now();
        let (sample, elapsed) = ior.get_sample_now();
        assert!(elapsed >= delay.max(Duration::from_nanos(1)));
        assert!(elapsed <= earliest.elapsed());
        assert!(sample.count() > 0);
        earliest = before;
      }
      std::thread::sleep(Duration::from_millis(30));
      earliest = std::time::Instant::now();
      ior.reset_sample();
      std::thread::sleep(Duration::from_millis(10));
      let (sample, elapsed) = ior.get_sample_now();
      assert!(elapsed >= Duration::from_millis(10));
      assert!(elapsed <= earliest.elapsed());
      assert!(sample.count() > 0);
      assert!(ior.get_sample(10).count() > 0);
    } else {
      assert!(in_vm(), "no sampling channels outside a VM");
    }
  }

  #[test]
  fn clpc_descriptors_preserve_driver_counter_ids_and_energy_units() {
    let driver = 0x1_0000_0428;
    let channels = crate::clpc::energy_channels("com.apple.driver.AppleT8152CLPC", "27.2").unwrap();
    for (id, name, unit) in channels {
      let channel = clpc_energy_channel(driver, id, name, unit);
      let item = channel.as_concrete_TypeRef();
      assert_eq!(unsafe { IOReportChannelGetDriverID(item) }, driver);
      assert_eq!(unsafe { IOReportChannelGetChannelID(item) }, id);
      assert_eq!(cfio_get_group(item), "CLPC");
      assert_eq!(cfio_get_subgroup(item), "Energy Counters");
      assert_eq!(cfio_get_channel(item), name);
      assert_eq!(from_cfstr(unsafe { IOReportChannelGetUnitLabel(item) }).trim(), unit);
    }
  }

  #[test]
  fn sample_metadata_follows_channels_after_omission_or_reordering() {
    let channel_ids: Vec<_> = [
      "com.apple.driver.AppleT8112CLPC",
      "com.apple.driver.AppleT6002CLPC",
      "com.apple.driver.AppleT8142CLPC",
    ]
    .into_iter()
    .flat_map(|bundle| crate::clpc::energy_channels(bundle, "27.0.1").unwrap())
    .collect();
    let requested: Vec<_> = channel_ids
      .iter()
      .map(|&(id, name, unit)| clpc_energy_channel(0x1_0000_0428, id, name, unit))
      .collect();
    for order in [vec![1], vec![2, 0, 1], vec![5, 3, 4], vec![8, 6, 7]] {
      let channels: Vec<_> = order.iter().map(|&i| requested[i].clone()).collect();
      let sample = CFDictionary::from_CFType_pairs(&[(
        CFString::new("IOReportChannels"),
        CFArray::from_CFTypes(&channels),
      )]);
      let data = sample.as_concrete_TypeRef();
      // The iterator takes ownership of one retained reference to the sample.
      unsafe { core_foundation::base::CFRetain(data as _) };
      let actual: Vec<_> =
        IOReportIterator::from_sample(data).map(|item| (item.channel, item.unit)).collect();
      let expected: Vec<_> =
        order.iter().map(|&i| (channel_ids[i].1.to_string(), "nJ".to_string())).collect();
      assert_eq!(actual, expected);
    }
  }

  #[test]
  fn clpc_subscription_deduplicates_counter_aliases_per_driver_and_respects_filter() {
    let driver = 0x1_0000_0428;
    let channels =
      crate::clpc::energy_channels("com.apple.driver.AppleT8142CLPC", "27.0.1").unwrap();
    let selected = unsafe { CFArrayCreateMutable(kCFAllocatorDefault, 0, &kCFTypeArrayCallBacks) };
    let alias = clpc_energy_channel(driver, 0x0000_0018_6a01_0933, "GPU Energy", "nJ");
    unsafe { CFArrayAppendValue(selected, alias.as_CFTypeRef()) };

    cfio_append_clpc_channels(selected, driver, &channels, None);
    cfio_append_clpc_channels(selected, driver, &channels, None);
    assert_eq!(unsafe { CFArrayGetCount(selected) }, 6);

    let gpu_only = |group: &str, subgroup: &str, name: &str, unit: &str| {
      group == "CLPC" && subgroup == "Energy Counters" && name == "GPU Energy" && unit == "nJ"
    };
    cfio_append_clpc_channels(selected, driver + 1, &channels, Some(&gpu_only));
    assert_eq!(unsafe { CFArrayGetCount(selected) }, 7);
    let item = unsafe { CFArrayGetValueAtIndex(selected, 6) } as CFDictionaryRef;
    assert_eq!(unsafe { IOReportChannelGetDriverID(item) }, driver + 1);
    assert_eq!(unsafe { IOReportChannelGetChannelID(item) }, 0x0000_0019_6a01_0933);

    unsafe { CFRelease(selected as _) };
  }

  #[test]
  fn parse_acc_clusters_values() {
    // Real acc-clusters bytes captured from M5 Max via ioreg
    #[rustfmt::skip]
    let data = [
      0x16, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
      0x17, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
      0x05, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    let (e, p) = parse_acc_clusters(&data).unwrap();
    // Second-highest type (1 = Performance) as ecpu, highest (2 = Super) as pcpu
    assert_eq!(e, "voltage-states23-sram");
    assert_eq!(p, "voltage-states5-sram");
    assert!(parse_acc_clusters(&[]).is_none());
    // Single cluster – need both ecpu and pcpu
    assert!(parse_acc_clusters(&[1, 0, 0, 0, 0, 0, 0, 0]).is_none());
  }

  #[test]
  fn parse_cpu_core_counts() {
    // number_processors read on real machines
    for (value, expected) in [
      ("proc 8:0:4:4", (4, 4, false)),    // M2, macOS 27.0.1
      ("proc 18:6:0:12", (12, 6, true)),  // M5 Max, macOS 26.4 beta (issue #47)
      ("proc 16:12:4:0", (4, 12, false)), // M4 Max, macOS 26
      ("proc 8:4:4:0", (4, 4, false)),    // M3 Air, macOS 26
      ("proc 8:4:4", (4, 4, false)),      // M3 Air, macOS 15.6.1; M1, macOS 15.8.1
      ("", (0, 0, false)),
      ("garbage", (0, 0, false)),
      ("10:8:2", (0, 0, false)),
      ("proc 8", (0, 0, false)),
      ("proc 8:4", (0, 0, false)),
      ("proc 24:6:0:12:6", (0, 0, false)),
    ] {
      assert_eq!(parse_cpu_cores(value), expected, "{value}");
    }
  }

  #[test]
  fn cpu_tiers_from_perflevels() {
    // hw.perflevelN.physicalcpu and .name read on real machines, highest tier first
    let pe = ["Performance", "Efficiency"].as_slice();
    for (cores, names, chip, expected) in [
      (&[4, 4][..], pe, "Apple M1", Some(vec![(4, "E"), (4, "P")])), // macOS 15.8.1
      (&[4, 4], pe, "Apple M2", Some(vec![(4, "E"), (4, "P")])),     // macOS 27.0.1
      (&[6, 12], &["Super", "Performance"], "Apple M5 Max", Some(vec![(12, "P"), (6, "S")])), // #47
      (&[4, 6], &["Super", "Efficiency"], "Apple M5", Some(vec![(6, "E"), (4, "S")])), /* macOS 27.0.1 */
      (&[2, 4, 6], &[], "Apple M6", Some(vec![(6, "E"), (4, "P"), (2, "S")])), /* issue #80, names unseen */
      (&[4], &["Standard"], "Apple M2 (Virtual)", Some(vec![(4, "_")])),       // macOS 27 VM
      (&[], &[], "Apple M1", None),
    ] {
      let names = names.iter().map(|x| Some(x.to_string())).collect::<Vec<_>>();
      assert_eq!(tiers_from_perflevels(cores, &names, chip), expected, "{chip} {cores:?}");
    }

    // without names (macOS 12.1 has none) the labels follow the chip, as on the base M5 before
    let names = [None, None];
    assert_eq!(tiers_from_perflevels(&[4, 6], &names, "Apple M5"), Some(vec![(6, "P"), (4, "S")]));
  }

  #[test]
  fn soc_info_without_pmgr_has_no_frequency_tables() {
    let hw = |cpu_tiers| HwInfo {
      chip_name: "Apple M2 (Virtual)".into(),
      mac_model: "VirtualMac2,1".into(),
      memory_gb: 8,
      cpu_tiers,
      gpu_cores: 0,
    };
    let soc = soc_info_from(hw(vec![(4, "_")]), None).unwrap();
    let tiers = soc.cpu_tiers.iter().map(|x| (x.label.as_str(), x.cores, x.freqs.len()));
    assert_eq!(tiers.collect::<Vec<_>>(), [("_", 4, 0)]);
    assert!(soc.gpu_freqs.is_empty());

    // a pmgr node without CPU tables stays an error
    let m2 = || hw(vec![(4, "E"), (4, "P")]);
    for freqs in
      [(vec![], vec![], vec![]), (vec![600], vec![], vec![]), (vec![], vec![660], vec![])]
    {
      assert!(soc_info_from(m2(), Some(freqs)).is_err());
    }
    let soc = soc_info_from(m2(), Some((vec![600, 912], vec![660, 3504], vec![444]))).unwrap();
    let freqs = soc.cpu_tiers.iter().map(|x| x.freqs.clone()).collect::<Vec<_>>();
    assert_eq!((freqs, soc.gpu_freqs), (vec![vec![600, 912], vec![660, 3504]], vec![444]));
  }

  #[test]
  fn memory_pressure_percent_is_100_minus_the_level() {
    let cases = [(75, Some(25)), (41, Some(59)), (0, Some(100)), (100, Some(0))];
    for (raw, percent) in cases.into_iter().chain([(101, None), (300, None)]) {
      assert_eq!(memory_pressure_percent(raw), percent, "{raw}");
    }
  }

  #[test]
  fn memory_pressure_level_maps_the_kernel_flags() {
    let cases = [(1, Some(0)), (2, Some(1)), (4, Some(2)), (0, None), (3, None), (8, None)];
    for (raw, level) in cases {
      assert_eq!(memory_pressure_level(raw), level, "{raw}");
    }
  }

  #[test]
  fn vm_flag_follows_kern_hv_vmm_present() {
    // 0 or absent on a Mac, 1 in a VM; CI runners are VMs, so the value itself isn't asserted
    let present = sysctl_u32("kern.hv_vmm_present");
    assert!(matches!(present, None | Some(0 | 1)), "{present:?}");
    assert_eq!(in_vm(), present == Some(1));
    // JSON: one more key in the soc object
    let json = serde_json::to_value(SocInfo { vm: true, ..Default::default() });
    assert_eq!(json.unwrap()["vm"], true);
  }

  #[test]
  fn tiers_above_the_lowest_use_the_p_complex_table() {
    let tiers = |tiers: &CpuTiers| {
      let tiers = cpu_tier_infos(tiers, &[972, 2940], &[1440, 4788]);
      tiers.into_iter().map(|x| (x.label, x.cores, x.freqs)).collect::<Vec<_>>()
    };
    let m2 = vec![(4, "E"), (4, "P")];
    assert_eq!(tiers(&m2), [("E".into(), 4, vec![972, 2940]), ("P".into(), 4, vec![1440, 4788])]);
    let m6 = vec![(6, "E"), (4, "P"), (2, "S")];
    assert_eq!(
      tiers(&m6),
      [
        ("E".into(), 6, vec![972, 2940]),
        ("P".into(), 4, vec![1440, 4788]),
        ("S".into(), 2, vec![1440, 4788]),
      ]
    );
  }

  #[test]
  fn converts_energy_using_the_exact_sample_duration() {
    let watts = watts_from_energy(1_000_000.0, "uJ", Duration::from_micros(250_500)).unwrap();
    assert!((watts - 3.992_016).abs() < 0.000_001);
  }

  #[test]
  fn cfio_channel_filter_semantics() {
    let group = [("Energy Model", None)];
    assert!(cfio_channel_matches(&group, "Energy Model", ""));
    assert!(cfio_channel_matches(&group, "Energy Model", "CPU Core Performance States"));
    assert!(!cfio_channel_matches(&group, "CPU Stats", "CPU Core Performance States"));

    let subgroup = [("CPU Stats", Some("CPU Core Performance States"))];
    assert!(cfio_channel_matches(&subgroup, "CPU Stats", "CPU Core Performance States"));
    assert!(!cfio_channel_matches(&subgroup, "CPU Stats", "CPU Performance States"));
    assert!(!cfio_channel_matches(&subgroup, "GPU Stats", "CPU Core Performance States"));

    assert!(cfio_channel_matches(&[], "CPU Stats", "CPU Core Performance States"));
    assert!(cfio_channel_matches(&[], "Energy Model", ""));
  }
}
