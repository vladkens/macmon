//! Persistent terminal UI settings.

use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_inline_default::serde_inline_default;
use serde_json::{Map, Value};

pub(crate) const TUI_MIN_MS: u32 = 100;
pub(crate) const TUI_MAX_MS: u32 = 10_000;
/// The intervals `-` and `+` step through, ms.
const TUI_STEPS: [u32; 7] = [TUI_MIN_MS, 250, 500, 1000, 2000, 5000, TUI_MAX_MS];

/// Look of the CPU cluster, GPU and RAM boxes (`v`). Saved under the names of released versions,
/// so their configs keep the user's choice and they read ours.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
pub enum ViewType {
  /// History graph (`Sparkline` in released versions).
  #[serde(rename = "Sparkline")]
  Graph,
  /// Bar filled to the current load.
  Gauge,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Clone, Copy)]
pub enum RatioMode {
  Scaled,
  Active,
}

/// Process list sort key, one per column of the process table (see `tui::proc_view`).
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
pub enum ProcSort {
  Cpu,
  /// CPU time since the process started; released versions read it as a bad value.
  Time,
  Mem,
  Power,
  Gpu,
  Pid,
  Name,
  App,
  User,
  /// Disk and network rates; released versions read them as bad values.
  Disk,
  Net,
}

/// Settings saved in `~/.config/macmon.json`. Unknown fields (`color` and `per_core_view` of
/// released versions) are ignored, so old files keep loading.
#[serde_inline_default]
#[derive(Debug, Serialize, Deserialize)]
pub struct Config {
  /// Graph or gauge in the CPU cluster, GPU and RAM boxes (`v`).
  #[serde_inline_default(ViewType::Graph)]
  pub view_type: ViewType,

  /// Saved interval; `interval()` is the one in use.
  #[serde_inline_default(1000)]
  interval: u32,

  #[serde_inline_default(RatioMode::Scaled)]
  pub ratio_mode: RatioMode,

  /// Process list below the metrics (`p`).
  #[serde_inline_default(true)]
  pub show_procs: bool,

  #[serde_inline_default(ProcSort::Cpu)]
  pub proc_sort: ProcSort,

  #[serde_inline_default(true)]
  pub proc_sort_desc: bool,

  /// Columns of the process table besides PID and NAME that the user chose (`o`); not saved until
  /// then, so the defaults of `tui::proc_view` apply.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub proc_columns: Option<Vec<ProcSort>>,

  /// Interval from `-i` for this run only: used instead of the saved one, never saved. `-` / `+`
  /// replace both.
  #[serde(skip)]
  run_interval: Option<u32>,

  /// File the settings are saved to on every change; `None` keeps them in memory only.
  #[serde(skip)]
  path: Option<PathBuf>,
}

impl Default for Config {
  fn default() -> Self {
    serde_json::from_str("{}").unwrap()
  }
}

impl Config {
  fn normalize(mut self) -> Self {
    self.interval = self.interval.clamp(TUI_MIN_MS, TUI_MAX_MS);
    self
  }

  /// `~/.config/macmon.json`; none in tests, so they never read or overwrite the user's settings.
  fn default_path() -> Option<PathBuf> {
    if cfg!(test) {
      return None;
    }

    let home = std::env::var_os("HOME")?;
    Some(Path::new(&home).join(".config").join("macmon.json"))
  }

  /// Parses a config file. A field with a bad value (wrong type, unknown name) gets its default
  /// and the other fields keep theirs; anything but a JSON object gives the defaults.
  fn from_reader(reader: impl Read) -> Self {
    let Ok(Value::Object(fields)) = serde_json::from_reader(reader) else {
      return Self::default().normalize();
    };

    // each field on its own, next to the defaults of the others
    let valid = |(key, value): &(String, Value)| {
      let field = Map::from_iter([(key.clone(), value.clone())]);
      serde_json::from_value::<Self>(Value::Object(field)).is_ok()
    };
    let fields: Map<String, Value> = fields.into_iter().filter(valid).collect();
    serde_json::from_value::<Self>(Value::Object(fields)).unwrap_or_default().normalize()
  }

  pub fn load() -> Self {
    Self::load_from(Self::default_path())
  }

  /// Settings from the file at `path` (the defaults when it is missing), saved back to it.
  pub(crate) fn load_from(path: Option<PathBuf>) -> Self {
    let file = path.as_ref().and_then(|path| File::open(path).ok());
    let cfg = match file {
      Some(file) => Self::from_reader(BufReader::new(file)),
      None => Self::default().normalize(),
    };
    Self { path, ..cfg }
  }

  /// Root sessions keep preference changes in memory; never write through a user's HOME as root.
  pub fn save(&self) {
    self.save_as(unsafe { libc::geteuid() });
  }

  fn save_as(&self, euid: u32) {
    if euid == 0 {
      return;
    }
    let Some(path) = &self.path else { return };
    if let Some(dir) = path.parent() {
      let _ = fs::create_dir_all(dir);
    }
    if let Ok(file) = File::create(path) {
      let _ = serde_json::to_writer_pretty(BufWriter::new(file), self);
    }
  }

  /// Update interval in use: the one from `-i`, else the saved one.
  pub fn interval(&self) -> u32 {
    self.run_interval.unwrap_or(self.interval)
  }

  /// Uses `msec` (clamped) for this run without saving it, as `-i` does.
  pub fn set_run_interval(&mut self, msec: u32) {
    self.run_interval = Some(msec.clamp(TUI_MIN_MS, TUI_MAX_MS));
  }

  /// Sets and saves the interval, which replaces one from `-i`.
  fn set_interval(&mut self, msec: u32) {
    self.interval = msec;
    self.run_interval = None;
    self.save();
  }

  /// The next shorter interval of `TUI_STEPS`.
  pub fn dec_interval(&mut self) {
    let msec = self.interval();
    self.set_interval(TUI_STEPS.into_iter().rev().find(|&x| x < msec).unwrap_or(TUI_MIN_MS));
  }

  /// The next longer interval of `TUI_STEPS`.
  pub fn inc_interval(&mut self) {
    let msec = self.interval();
    self.set_interval(TUI_STEPS.into_iter().find(|&x| x > msec).unwrap_or(TUI_MAX_MS));
  }

  /// The next longer interval of `TUI_STEPS`, after the longest the shortest.
  pub fn cycle_interval(&mut self) {
    let msec = self.interval();
    self.set_interval(TUI_STEPS.into_iter().find(|&x| x > msec).unwrap_or(TUI_MIN_MS));
  }

  pub fn toggle_view_type(&mut self) {
    self.view_type = match self.view_type {
      ViewType::Graph => ViewType::Gauge,
      ViewType::Gauge => ViewType::Graph,
    };
    self.save();
  }

  pub fn toggle_ratio_mode(&mut self) {
    self.ratio_mode = match self.ratio_mode {
      RatioMode::Scaled => RatioMode::Active,
      RatioMode::Active => RatioMode::Scaled,
    };
    self.save();
  }

  pub fn toggle_procs(&mut self) {
    self.show_procs = !self.show_procs;
    self.save();
  }

  pub fn set_proc_sort(&mut self, sort: ProcSort, desc: bool) {
    self.proc_sort = sort;
    self.proc_sort_desc = desc;
    self.save();
  }

  pub fn set_proc_columns(&mut self, columns: Vec<ProcSort>) {
    self.proc_columns = Some(columns);
    self.save();
  }
}

/// A config file in the temp directory for tests, removed with its directory when dropped.
#[cfg(test)]
pub(crate) struct TempConfig(PathBuf);

#[cfg(test)]
impl TempConfig {
  /// A path no other test uses, with no file there yet. Each test gets a directory of its own:
  /// with a shared one, a test removing it could race another creating its file there.
  pub(crate) fn new(name: &str) -> Self {
    let dir = std::env::temp_dir().join(format!("macmon-test-{}-{name}", std::process::id()));
    let path = dir.join("macmon.json");
    let _ = fs::remove_file(&path);
    Self(path)
  }

  pub(crate) fn path(&self) -> PathBuf {
    self.0.clone()
  }

  /// The saved settings as JSON.
  pub(crate) fn saved(&self) -> Value {
    let text = fs::read_to_string(&self.0).expect("settings saved");
    serde_json::from_str(&text).expect("settings are JSON")
  }
}

#[cfg(test)]
impl Drop for TempConfig {
  fn drop(&mut self) {
    let _ = fs::remove_file(&self.0);
    let _ = self.0.parent().map(fs::remove_dir);
  }
}

#[cfg(test)]
mod tests {
  use super::{Config, ProcSort, RatioMode, TUI_MIN_MS, TempConfig, ViewType};

  #[test]
  fn root_saves_leave_symlink_targets_and_missing_directories_untouched() {
    use std::os::unix::fs::{MetadataExt, symlink};

    let file = TempConfig::new("root_save_symlink");
    let dir = file.path().parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("target");
    std::fs::write(&target, "protected content").unwrap();
    let before = std::fs::metadata(&target).unwrap();
    symlink(&target, file.path()).unwrap();
    let cfg = Config::load_from(Some(file.path()));
    cfg.save_as(0);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "protected content");
    let after = std::fs::metadata(&target).unwrap();
    assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));

    // A symlink in a parent directory must also never be traversed for a privileged write.
    let alias = dir.join("alias");
    symlink(&dir, &alias).unwrap();
    Config::load_from(Some(alias.join("target"))).save_as(0);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "protected content");
    let missing = dir.join("missing").join("macmon.json");
    Config::load_from(Some(missing.clone())).save_as(0);
    assert!(!missing.parent().unwrap().exists());
    std::fs::remove_file(alias).unwrap();
    std::fs::remove_file(target).unwrap();
  }

  fn parse(json: &str) -> Config {
    Config::from_reader(json.as_bytes())
  }

  #[test]
  fn released_configs_load() {
    // config of released versions: `color` and `per_core_view` are ignored, the rest is kept
    let cfg = parse(
      r#"{
        "view_type": "Gauge",
        "color": "Red",
        "interval": 500,
        "per_core_view": true,
        "ratio_mode": "Active"
      }"#,
    );
    assert_eq!(cfg.view_type, ViewType::Gauge);
    assert_eq!((cfg.interval, cfg.ratio_mode), (500, RatioMode::Active));
    assert_eq!((cfg.show_procs, cfg.proc_sort, cfg.proc_sort_desc), (true, ProcSort::Cpu, true));

    // the graph keeps its released name both ways, so released versions read our configs too
    assert_eq!(parse(r#"{"view_type": "Sparkline"}"#).view_type, ViewType::Graph);
    for (view_type, name) in [(ViewType::Graph, "Sparkline"), (ViewType::Gauge, "Gauge")] {
      let json = serde_json::to_string(&Config { view_type, ..Config::default() }).unwrap();
      assert!(json.contains(&format!(r#""view_type":"{name}""#)), "{json}");
    }
  }

  #[test]
  fn bad_values_fall_back_one_field_at_a_time() {
    // each bad value gets its default, the good ones stay
    let cfg = parse(
      r#"{
        "view_type": "Braille",
        "interval": 500,
        "ratio_mode": 3,
        "show_procs": "no",
        "proc_sort": "Bogus",
        "proc_sort_desc": false
      }"#,
    );
    assert_eq!((cfg.view_type, cfg.ratio_mode), (ViewType::Graph, RatioMode::Scaled));
    assert_eq!((cfg.show_procs, cfg.proc_sort), (true, ProcSort::Cpu));
    assert_eq!((cfg.interval, cfg.proc_sort_desc), (500, false));

    // anything but a JSON object gives the defaults
    assert_eq!(parse("not json").interval, 1000);
    for (saved, expected) in [(0, 100), (99, 100), (100, 100), (150, 150)] {
      assert_eq!(parse(&format!(r#"{{"interval":{saved}}}"#)).interval, expected);
    }
  }

  #[test]
  fn settings_are_saved_to_the_file() {
    let file = TempConfig::new("settings_are_saved_to_the_file");
    // no file yet: the defaults, saved there on the first change
    let mut cfg = Config::load_from(Some(file.path()));
    assert!(!file.path().exists());

    let saved = |field: &str| file.saved()[field].clone();
    cfg.toggle_procs();
    assert_eq!(saved("show_procs"), false);
    cfg.toggle_view_type();
    assert_eq!(saved("view_type"), "Gauge");
    cfg.toggle_ratio_mode();
    assert_eq!(saved("ratio_mode"), "Active");
    cfg.inc_interval();
    assert_eq!(saved("interval"), 2000);
    cfg.set_proc_sort(ProcSort::Name, false);
    assert_eq!((saved("proc_sort"), saved("proc_sort_desc")), ("Name".into(), false.into()));

    // the next run starts where this one stopped
    let cfg = Config::load_from(Some(file.path()));
    assert_eq!((cfg.show_procs, cfg.view_type), (false, ViewType::Gauge));
    assert_eq!((cfg.ratio_mode, cfg.interval), (RatioMode::Active, 2000));
    assert_eq!((cfg.proc_sort, cfg.proc_sort_desc), (ProcSort::Name, false));
  }

  #[test]
  fn time_sort_is_saved_and_loaded() {
    let file = TempConfig::new("time_sort_is_saved_and_loaded");
    let mut cfg = Config::load_from(Some(file.path()));
    cfg.set_proc_sort(ProcSort::Time, true);
    assert_eq!(file.saved()["proc_sort"], "Time");
    assert_eq!(Config::load_from(Some(file.path())).proc_sort, ProcSort::Time);
  }

  #[test]
  fn proc_columns_are_saved_once_chosen() {
    use ProcSort::{App, Cpu};
    let file = TempConfig::new("proc_columns_are_saved_once_chosen");
    let mut cfg = Config::load_from(Some(file.path()));
    // no field until the user chooses, so the defaults keep applying
    cfg.toggle_view_type();
    assert_eq!((cfg.proc_columns.clone(), file.saved().get("proc_columns")), (None, None));
    cfg.set_proc_columns(vec![App, Cpu]);
    assert_eq!(file.saved()["proc_columns"], serde_json::json!(["App", "Cpu"]));
    assert_eq!(Config::load_from(Some(file.path())).proc_columns, Some(vec![App, Cpu]));

    // a column this version doesn't know makes the list a bad value: the defaults, the rest stays
    let cfg = parse(r#"{"proc_columns": ["Cpu", "Threads"], "interval": 500}"#);
    assert_eq!((cfg.proc_columns, cfg.interval), (None, 500));
  }

  #[test]
  fn app_sort_is_saved_and_loaded() {
    let file = TempConfig::new("app_sort_is_saved_and_loaded");
    let mut cfg = Config::load_from(Some(file.path()));
    cfg.set_proc_sort(ProcSort::App, false);
    assert_eq!(file.saved()["proc_sort"], "App");
    let cfg = Config::load_from(Some(file.path()));
    assert_eq!((cfg.proc_sort, cfg.proc_sort_desc), (ProcSort::App, false));
  }

  #[test]
  fn interval_from_the_command_line_is_not_saved() {
    let file = TempConfig::new("interval_from_the_command_line");
    let mut cfg = Config::load_from(Some(file.path()));
    cfg.inc_interval();
    assert_eq!(file.saved()["interval"], 2000);

    // `-i 500`: used for this run, clamped like a saved value
    cfg.set_run_interval(10);
    assert_eq!(cfg.interval(), TUI_MIN_MS);
    cfg.set_run_interval(100);
    assert_eq!(cfg.interval(), 100);
    cfg.set_run_interval(500);

    // other settings save the interval of the file, not the one from `-i`
    cfg.toggle_ratio_mode();
    assert_eq!((file.saved()["interval"].clone(), cfg.interval()), (2000.into(), 500));
    assert_eq!(Config::load_from(Some(file.path())).interval(), 2000);

    // `-` / `+` step from the interval in use and save it
    cfg.dec_interval();
    assert_eq!((file.saved()["interval"].clone(), cfg.interval()), (250.into(), 250));
    for _ in 0..2 {
      cfg.dec_interval();
      assert_eq!((file.saved()["interval"].clone(), cfg.interval()), (100.into(), 100));
    }

    assert_eq!(Config::load_from(Some(file.path())).interval(), 100);
    cfg.inc_interval();
    assert_eq!((file.saved()["interval"].clone(), cfg.interval()), (250.into(), 250));
  }

  #[test]
  fn the_interval_steps_through_a_ladder() {
    let file = TempConfig::new("the_interval_steps_through_a_ladder");
    let mut cfg = Config::load_from(Some(file.path()));
    let mut seen = vec![];
    for _ in 0..7 {
      cfg.inc_interval();
      seen.push(cfg.interval());
    }

    assert_eq!(seen, [2000, 5000, 10000, 10000, 10000, 10000, 10000]);

    // a saved interval off the ladder steps to its neighbors
    cfg.set_run_interval(1250);
    cfg.dec_interval();
    assert_eq!(cfg.interval(), 1000);
    cfg.set_run_interval(1250);
    cfg.inc_interval();
    assert_eq!(cfg.interval(), 2000);
    for _ in 0..6 {
      cfg.dec_interval();
    }

    assert_eq!(cfg.interval(), 100);
  }
}
