use super::*;
use crate::jvm::jstat::{parse_class_stats, parse_gc_stats};

macro_rules! captured {
    ($($name:literal),* $(,)?) => {
        [$((
            $name,
            include_bytes!(concat!("../../../testdata/hsperfdata/", $name, ".hsperf")).as_slice(),
            include_str!(concat!("../../../testdata/hsperfdata/", $name, ".gc.txt")),
            include_str!(concat!("../../../testdata/hsperfdata/", $name, ".class.txt")),
        )),*]
    };
}

/// The tolerance is zero: the counters are rounded as jstat prints them.
#[test]
fn counters_equal_what_jstat_printed() {
    for (name, data, gc, class) in captured!["jdk8-parallel", "jdk17-g1", "jdk21-serial", "jdk21-g1", "jdk21-z", "jdk25-g1", "jdk25-z"] {
        let c = Counters::parse(data).expect(name);
        assert_eq!(c.gc_stats(), Some(parse_gc_stats(gc).expect(name)), "{name}");
        assert_eq!(c.class_stats(), Some(parse_class_stats(class).expect(name)), "{name}");
        assert_eq!(c.main_class(), "Churn", "{name}");
        assert!(c.attachable(), "{name}");
    }
}

/// Big-endian PerfData with one long, one string and one entry of an unknown type.
fn big_endian() -> Vec<u8> {
    let entry = |name: &str, vector_len: i32, kind: u8, value: &[u8]| {
        let mut name = name.as_bytes().to_vec();
        name.resize((name.len() + 8) & !7, 0);
        let data_at = 20 + name.len();
        let mut e = Vec::new();
        for n in [(data_at + value.len()) as i32, 20, vector_len] {
            e.extend(n.to_be_bytes());
        }
        e.extend([kind, 0, 0, 0]);
        e.extend((data_at as i32).to_be_bytes());
        e.extend(name);
        e.extend(value);
        e
    };
    let mut d = vec![0xca, 0xfe, 0xc0, 0xc0, 0, 2, 0, 1];
    d.extend([0; 16]);
    d.extend(32i32.to_be_bytes());
    d.extend(3i32.to_be_bytes());
    d.extend(entry("sun.gc.metaspace.used", 0, b'J', &2048i64.to_be_bytes()));
    d.extend(entry("sun.rt.javaCommand", 16, b'B', b"/a/b.jar --x\0\0\0\0"));
    d.extend(entry("sun.other", 0, b'I', &[0; 8]));
    d
}

#[test]
fn reads_the_jvms_byte_order_and_skips_unknown_types() {
    let c = Counters::parse(&big_endian()).expect("parses");
    assert_eq!(c.long("sun.gc.metaspace.used"), Some(2048));
    assert_eq!(c.main_class(), "/a/b.jar");
    assert_eq!(c.long("sun.other"), None);
    // No tick frequency: times cannot be told, so jstat is asked.
    assert_eq!(c.gc_stats(), None);
    assert_eq!(Counters::default().main_class(), "Unknown");
    assert!(!c.attachable(), "a JVM that does not say so");
}

#[test]
fn refuses_what_is_not_ready_or_not_perfdata() {
    let mut d = big_endian();
    d[7] = 0;
    assert_eq!(Counters::parse(&d), Err(PerfError::NotReady));
    d[5] = 3;
    assert_eq!(Counters::parse(&d), Err(PerfError::Unsupported));
    assert_eq!(Counters::parse(b""), Err(PerfError::Unsupported));
    assert_eq!(Counters::parse(&[0; 64]), Err(PerfError::Unsupported));
}

/// Any truncation or damaged header field is an error or another reading, never a panic or a
/// loop.
#[test]
fn damaged_data_is_refused() {
    let good = big_endian();
    for n in 0..good.len() {
        assert!(Counters::parse(&good[..n]).is_err(), "cut at {n}");
    }
    for at in 24..good.len() - 4 {
        for word in [[0u8; 4], [0xff; 4], [0x7f, 0xff, 0xff, 0xff]] {
            let mut d = good.clone();
            d[at..at + 4].copy_from_slice(&word);
            let _ = Counters::parse(&d);
        }
    }
    let mut looping = good;
    looping[32..36].copy_from_slice(&[0; 4]);
    assert_eq!(Counters::parse(&looping), Err(PerfError::Corrupt));
}
