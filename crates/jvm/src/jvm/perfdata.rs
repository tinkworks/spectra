//! HotSpot's jvmstat counters, read from the file every JVM keeps mapped at
//! `<tmp>/hsperfdata_<user>/<pid>`: what `jps` and `jstat` print, without starting a JVM.
//!
//! The format is PerfData 2.0 (`perfMemory.hpp`, `sun.jvmstat.perfdata.monitor.v2_0`): a 32-byte
//! prologue, then entries of a name and a scalar long or a byte string, in the JVM's byte order.
//! The bytes belong to another process, so every offset is checked.

use std::collections::BTreeMap;

use super::{ClassStats, GcStats};

/// The prologue's first four bytes, in this order whatever the JVM's byte order is.
const MAGIC: [u8; 4] = [0xca, 0xfe, 0xc0, 0xc0];

/// Why the bytes are not usable counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PerfError {
    /// Not PerfData, or a major version other than 2.
    Unsupported,
    /// The JVM is still starting and has not published its counters.
    NotReady,
    /// An offset or length points outside the data.
    Corrupt,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    Long(i64),
    Text(String),
}

/// One reading of a JVM's counters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counters(BTreeMap<String, Value>);

struct Reader<'a> {
    data: &'a [u8],
    little: bool,
}

impl Reader<'_> {
    fn array<const N: usize>(&self, at: usize) -> Result<[u8; N], PerfError> {
        let end = at.checked_add(N).ok_or(PerfError::Corrupt)?;
        self.data.get(at..end).and_then(|b| b.try_into().ok()).ok_or(PerfError::Corrupt)
    }

    /// A non-negative `jint`: every length and offset in the format.
    fn size(&self, at: usize) -> Result<usize, PerfError> {
        let b = self.array(at)?;
        let n = if self.little { i32::from_le_bytes(b) } else { i32::from_be_bytes(b) };
        usize::try_from(n).map_err(|_| PerfError::Corrupt)
    }

    fn long(&self, at: usize) -> Result<i64, PerfError> {
        let b = self.array(at)?;
        Ok(if self.little { i64::from_le_bytes(b) } else { i64::from_be_bytes(b) })
    }

    /// The bytes in `at..end` up to the first NUL.
    fn text(&self, at: usize, end: usize) -> Result<String, PerfError> {
        let b = self.data.get(at..end).ok_or(PerfError::Corrupt)?;
        let b = b.split(|c| *c == 0).next().unwrap_or_default();
        Ok(String::from_utf8_lossy(b).into_owned())
    }

    /// The entry at `at`, and where the next one starts. An entry of a type or shape this reader
    /// does not know has no value.
    fn entry(&self, at: usize) -> Result<(String, Option<Value>, usize), PerfError> {
        let field = |offset: usize| at.checked_add(offset).ok_or(PerfError::Corrupt);
        let next = field(self.size(at)?)?;
        // An entry holds at least its own 20-byte header, so the walk always moves on.
        if next < field(20)? || next > self.data.len() {
            return Err(PerfError::Corrupt);
        }
        let vector_len = self.size(field(8)?)?;
        let [kind] = self.array(field(12)?)?;
        let data = field(self.size(field(16)?)?)?;
        let name = self.text(field(self.size(field(4)?)?)?, next)?;
        let value = match (kind, vector_len) {
            (b'J', 0) => Some(Value::Long(self.long(data)?)),
            (b'B', n) if n > 0 => {
                let end = data.checked_add(n).filter(|end| *end <= next).ok_or(PerfError::Corrupt)?;
                Some(Value::Text(self.text(data, end)?))
            }
            _ => None,
        };
        Ok((name, value, next))
    }
}

impl Counters {
    pub fn parse(data: &[u8]) -> Result<Counters, PerfError> {
        if data.get(..4) != Some(MAGIC.as_slice()) {
            return Err(PerfError::Unsupported);
        }
        let mut r = Reader { data, little: false };
        let [order, major, _minor, accessible] = r.array(4)?;
        if order > 1 || major != 2 {
            return Err(PerfError::Unsupported);
        }
        if accessible == 0 {
            return Err(PerfError::NotReady);
        }
        r.little = order == 1;
        let (mut at, count) = (r.size(24)?, r.size(28)?);
        let mut counters = BTreeMap::new();
        for _ in 0..count {
            let (name, value, next) = r.entry(at)?;
            if let Some(value) = value {
                counters.insert(name, value);
            }
            at = next;
        }
        Ok(Counters(counters))
    }

    fn long(&self, name: &str) -> Option<i64> {
        match self.0.get(name) {
            Some(Value::Long(n)) => Some(*n),
            _ => None,
        }
    }

    /// Several counters added up. One the JVM does not keep (a collector without that generation,
    /// which jstat prints as `-`) counts as 0.
    fn sum(&self, names: &[&str]) -> i64 {
        names.iter().filter_map(|n| self.long(n)).fold(0, i64::saturating_add)
    }

    /// Bytes as jstat's `scale K`, `format "0.0"`.
    fn kib(&self, names: &[&str]) -> f64 {
        rounded(self.sum(names) as f64 / 1024.0, 1)
    }

    /// Ticks as seconds with `decimals` places; `None` without the tick frequency.
    fn seconds(&self, names: &[&str], decimals: usize) -> Option<f64> {
        let hz = self.long("sun.os.hrt.frequency").filter(|hz| *hz > 0)?;
        Some(rounded(self.sum(names) as f64 / hz as f64, decimals))
    }

    /// `jstat -gc`, from the counters its `jstat_options` names and rounded as it prints them.
    pub fn gc_stats(&self) -> Option<GcStats> {
        const YOUNG: &str = "sun.gc.collector.0.time";
        const FULL: &str = "sun.gc.collector.1.time";
        const CONCURRENT: &str = "sun.gc.collector.2.time";
        Some(GcStats {
            s0c: self.kib(&["sun.gc.generation.0.space.1.capacity"]),
            s1c: self.kib(&["sun.gc.generation.0.space.2.capacity"]),
            s0u: self.kib(&["sun.gc.generation.0.space.1.used"]),
            s1u: self.kib(&["sun.gc.generation.0.space.2.used"]),
            ec: self.kib(&["sun.gc.generation.0.space.0.capacity"]),
            eu: self.kib(&["sun.gc.generation.0.space.0.used"]),
            oc: self.kib(&["sun.gc.generation.1.space.0.capacity"]),
            ou: self.kib(&["sun.gc.generation.1.space.0.used"]),
            mc: self.kib(&["sun.gc.metaspace.capacity"]),
            mu: self.kib(&["sun.gc.metaspace.used"]),
            ccsc: self.kib(&["sun.gc.compressedclassspace.capacity"]),
            ccsu: self.kib(&["sun.gc.compressedclassspace.used"]),
            ygc: self.sum(&["sun.gc.collector.0.invocations"]),
            ygct: self.seconds(&[YOUNG], 3)?,
            fgc: self.sum(&["sun.gc.collector.1.invocations"]),
            fgct: self.seconds(&[FULL], 3)?,
            gct: self.seconds(&[YOUNG, FULL, CONCURRENT], 3)?,
        })
    }

    /// `jstat -class`, likewise.
    pub fn class_stats(&self) -> Option<ClassStats> {
        Some(ClassStats {
            loaded: self.sum(&["java.cls.loadedClasses", "java.cls.sharedLoadedClasses"]),
            loaded_kib: self.kib(&["sun.cls.loadedBytes", "sun.cls.sharedLoadedBytes"]),
            unloaded: self.sum(&["java.cls.unloadedClasses", "java.cls.sharedUnloadedClasses"]),
            unloaded_kib: self.kib(&["sun.cls.unloadedBytes", "sun.cls.sharedUnloadedBytes"]),
            class_load_time: self.seconds(&["sun.cls.time"], 2)?,
        })
    }

    /// Whether the JVM says it serves attach requests. One started with
    /// `-XX:+DisableAttachMechanism` does not, and answers `SIGQUIT` with a thread dump on its own
    /// stdout.
    pub fn attachable(&self) -> bool {
        matches!(self.0.get("sun.rt.jvmCapabilities"), Some(Value::Text(c)) if c.starts_with('1'))
    }

    /// What `jps -l` prints after the pid: the Java command line up to its first space.
    pub fn main_class(&self) -> String {
        match self.0.get("sun.rt.javaCommand") {
            Some(Value::Text(cmd)) => cmd.split(' ').next().unwrap_or_default().trim().to_string(),
            _ => "Unknown".to_string(),
        }
    }
}

/// `v` as a decimal with `decimals` places, half to even like Java's `DecimalFormat`.
fn rounded(v: f64, decimals: usize) -> f64 {
    format!("{v:.decimals$}").parse().unwrap_or(v)
}

#[cfg(test)]
mod tests;
