//! CSV persistence of historical build durations.

use std::{
  collections::{BTreeMap, HashSet},
  fs::{self, File, OpenOptions},
  hash::BuildHasher,
  io::{self, BufReader, BufWriter},
  path::PathBuf,
  sync::atomic::{AtomicU64, Ordering},
  time::{Duration, SystemTime},
};

use csv::{Reader, Writer};
use etcetera::{BaseStrategy, HomeDirError, choose_base_strategy};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::state::BuildReport;

/// Maximum number of historical builds to keep per derivation.
const HISTORY_LIMIT: usize = 10;
/// Builds to keep per unit of a package, which has thousands of them.
const UNIT_HISTORY_LIMIT: usize = 1;
/// How long a derivation that no longer builds keeps its history.
const HISTORY_AGE: Duration = Duration::from_hours(90 * 24);
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Build report cache for CSV persistence.
pub struct BuildReportCache {
  cache_path: PathBuf,
}

/// CSV row format for build reports.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BuildReportRow {
  hostname:        String,
  derivation_name: String,
  utc_time:        String,
  build_seconds:   u64,
}

impl BuildReportCache {
  /// Creates a cache backed by the given path.
  #[must_use]
  pub const fn new(cache_path: PathBuf) -> Self {
    Self { cache_path }
  }

  /// Returns the default cache file path under the user's state directory.
  ///
  /// # Errors
  ///
  /// Returns an error if the user's home directory cannot be determined.
  pub fn default_cache_path() -> Result<PathBuf, HomeDirError> {
    let strategy = choose_base_strategy()?;
    Ok(
      strategy
        .state_dir()
        .unwrap_or_else(|| strategy.data_dir())
        .join("rom")
        .join("build-reports-v1.csv"),
    )
  }

  /// Loads build reports from the CSV file.
  ///
  /// Returns an empty [`BTreeMap`] if the file doesn't exist or can't be
  /// parsed.
  #[must_use]
  pub fn load(&self) -> BTreeMap<(String, String), Vec<BuildReport>> {
    if !self.cache_path.exists() {
      return BTreeMap::new();
    }

    let Ok(file) = File::open(&self.cache_path) else {
      return BTreeMap::new();
    };

    let reader = BufReader::new(file);
    let mut csv_reader = Reader::from_reader(reader);

    let mut reports = BTreeMap::<(String, String), Vec<BuildReport>>::new();

    for result in csv_reader.deserialize::<BuildReportRow>() {
      let Ok(row) = result else {
        continue;
      };

      let Some(completed_at) = parse_utc_time(&row.utc_time) else {
        continue;
      };

      let report = BuildReport {
        duration_secs: row.build_seconds,
        completed_at,
      };

      let key = (row.hostname, row.derivation_name);
      reports.entry(key).or_default().push(report);
    }

    // Sort each entry by timestamp (newest first) and limit to HISTORY_LIMIT
    for entries in reports.values_mut() {
      entries.sort_by_key(|entry| std::cmp::Reverse(entry.completed_at));
      entries.truncate(HISTORY_LIMIT);
    }

    reports
  }

  /// Merges build reports into the CSV file.
  ///
  /// Atomically replaces the file under a lock and enforces the history limit.
  /// Keeps one build for each of `units`, the names of builds inside a
  /// package, and drops derivations that have not built in 90 days.
  ///
  /// # Errors
  ///
  /// Returns an error if the cache directory, lock file, or replacement file
  /// cannot be created, locked, written, or renamed.
  pub fn save<S: BuildHasher>(
    &self,
    reports: &BTreeMap<(String, String), Vec<BuildReport>>,
    units: &HashSet<&str, S>,
  ) -> Result<(), std::io::Error> {
    // Ensure directory exists
    if let Some(parent) = self.cache_path.parent() {
      fs::create_dir_all(parent)?;
    }

    let lock_path = self.cache_path.with_extension("lock");
    let lock_file = OpenOptions::new()
      .read(true)
      .write(true)
      .create(true)
      .truncate(false)
      .open(&lock_path)?;
    lock_file.lock()?;
    self.remove_stale();

    let mut merged = self.load();
    for ((hostname, derivation_name), entries) in reports {
      let key = (hostname.clone(), derivation_name.clone());
      merged
        .entry(key)
        .or_default()
        .extend(entries.iter().cloned());
    }

    for ((_, name), entries) in &mut merged {
      let mut seen = HashSet::new();
      entries.retain(|report| {
        seen.insert((report.completed_at, report.duration_secs))
      });
      entries.sort_by_key(|entry| std::cmp::Reverse(entry.completed_at));

      let limit = if units.contains(name.as_str()) {
        UNIT_HISTORY_LIMIT
      } else {
        HISTORY_LIMIT
      };
      entries.truncate(limit);
    }

    let oldest = SystemTime::now().checked_sub(HISTORY_AGE);
    merged.retain(|_, entries| {
      entries
        .first()
        .is_some_and(|newest| Some(newest.completed_at) >= oldest)
    });

    // Write to a temp file in the same directory, then rename atomically.
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let tmp_path = self.cache_path.with_extension(format!(
      "csv.{}.{}.tmp",
      std::process::id(),
      sequence,
    ));

    let file = OpenOptions::new()
      .write(true)
      .create_new(true)
      .open(&tmp_path)?;

    let result: io::Result<()> = (|| {
      let writer = BufWriter::new(file);
      let mut csv_writer = Writer::from_writer(writer);

      // Flatten and write all reports
      for ((hostname, derivation_name), entries) in &merged {
        for report in entries {
          let row = BuildReportRow {
            hostname:        hostname.clone(),
            derivation_name: derivation_name.clone(),
            utc_time:        format_utc_time(report.completed_at)
              .map_err(io::Error::other)?,
            build_seconds:   report.duration_secs,
          };
          csv_writer.serialize(row)?;
        }
      }

      csv_writer.flush()?;
      drop(csv_writer);

      // Atomic replace
      fs::rename(&tmp_path, &self.cache_path)?;
      Ok(())
    })();
    if result.is_err() {
      let _ = fs::remove_file(&tmp_path);
    }
    result
  }

  /// Removes the replacement files of saves that died before their rename.
  ///
  /// The caller holds the lock, so no live save owns one.
  fn remove_stale(&self) {
    let (Some(parent), Some(name)) = (
      self.cache_path.parent(),
      self.cache_path.file_name().and_then(|name| name.to_str()),
    ) else {
      return;
    };
    let Ok(entries) = fs::read_dir(parent) else {
      return;
    };

    for entry in entries.flatten() {
      let path = entry.path();
      let stale = path.extension().is_some_and(|extension| extension == "tmp")
        && entry.file_name().to_str().is_some_and(|file| {
          file
            .strip_prefix(name)
            .is_some_and(|rest| rest.starts_with('.'))
        });
      if stale {
        let _ = fs::remove_file(path);
      }
    }
  }

  /// Calculates the median build time from historical reports.
  ///
  /// Returns [`None`] if there are no reports.
  #[must_use]
  pub fn calculate_median(reports: &[BuildReport]) -> Option<u64> {
    if reports.is_empty() {
      return None;
    }

    let mut durations = reports
      .iter()
      .map(|r| r.duration_secs)
      .collect::<Vec<u64>>();
    durations.sort_unstable();

    let len = durations.len();
    if len % 2 == 1 {
      Some(durations[len / 2])
    } else {
      let mid1 = durations[len / 2 - 1];
      let mid2 = durations[len / 2];
      Some(u64::midpoint(mid1, mid2))
    }
  }
}

/// Parses an RFC 3339 timestamp, returning `None` if it is invalid.
#[must_use]
pub fn parse_utc_time(input: &str) -> Option<SystemTime> {
  input.parse::<Timestamp>().ok()?.try_into().ok()
}

/// Formats a time as an RFC 3339 UTC timestamp.
///
/// # Errors
///
/// Returns an error if the time is outside the range a timestamp can represent.
pub fn format_utc_time(time: SystemTime) -> Result<String, jiff::Error> {
  Ok(Timestamp::try_from(time)?.to_string())
}
