//! [`RawJson`], Go's `json.RawMessage`: one JSON value as the bytes it was written with.

use std::borrow::Cow;
use std::fmt;

use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

use crate::godecode::lossy_per_byte;

/// One JSON value kept as the bytes it was written with, invalid UTF-8 included, as Go's
/// `json.RawMessage` keeps it. (`serde_json`'s `RawValue` can hold only UTF-8.)
///
/// Decode it from [`text`](Self::text), which reads invalid UTF-8 as Go's decoder does; pass it
/// on by serializing it or through [`as_bytes`](Self::as_bytes).
///
/// Valid UTF-8 serializes as a `RawValue`, with any `serde_json` serializer. Other bytes go
/// through `Serializer::serialize_bytes`, which `spectra_base::gojson` and
/// [`write_message`](crate::write_message) write as they are; `serde_json`'s own `to_vec` and
/// `to_value` would write an array of numbers, so encode an envelope with one of those two.
#[derive(Clone)]
pub struct RawJson(Repr);

#[derive(Clone)]
enum Repr {
    Text(Box<RawValue>),
    /// Valid JSON but for bytes of invalid UTF-8 inside its strings.
    Bytes(Box<[u8]>),
}

impl RawJson {
    /// `data`, which must be one JSON value; whitespace around it is dropped.
    pub fn from_slice(data: &[u8]) -> Result<RawJson, serde_json::Error> {
        match std::str::from_utf8(data) {
            Ok(text) => serde_json::from_str::<Box<RawValue>>(text).map(RawJson::from),
            Err(_) => {
                serde_json::from_slice::<IgnoredAny>(data)?;
                Ok(RawJson(Repr::Bytes(trim(data).into())))
            }
        }
    }

    /// The value as it was written.
    pub fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            Repr::Text(raw) => raw.get().as_bytes(),
            Repr::Bytes(bytes) => bytes,
        }
    }

    /// The value as text to decode: each byte of invalid UTF-8 is U+FFFD, as Go decodes it.
    pub fn text(&self) -> Cow<'_, str> {
        match &self.0 {
            Repr::Text(raw) => Cow::Borrowed(raw.get()),
            Repr::Bytes(bytes) => lossy_per_byte(bytes),
        }
    }

    /// Whether the value is `null`.
    pub fn is_null(&self) -> bool {
        trim(self.as_bytes()) == b"null"
    }
}

impl From<Box<RawValue>> for RawJson {
    fn from(raw: Box<RawValue>) -> RawJson {
        RawJson(Repr::Text(raw))
    }
}

/// Equal when written with the same bytes.
impl PartialEq for RawJson {
    fn eq(&self, other: &RawJson) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for RawJson {}

impl fmt::Debug for RawJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RawJson({})", self.as_bytes().escape_ascii())
    }
}

impl Serialize for RawJson {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match &self.0 {
            Repr::Text(raw) => raw.serialize(s),
            Repr::Bytes(bytes) => s.serialize_bytes(bytes),
        }
    }
}

/// From `serde_json` text only, which is UTF-8; [`raw_member`] reads a member of a line that isn't.
impl<'de> Deserialize<'de> for RawJson {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<RawJson, D::Error> {
        Box::<RawValue>::deserialize(d).map(RawJson::from)
    }
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

fn trim(data: &[u8]) -> &[u8] {
    let start = data.iter().position(|&b| !is_space(b)).unwrap_or(data.len());
    let end = data.iter().rposition(|&b| !is_space(b)).map_or(start, |i| i + 1);
    &data[start..end]
}

/// The value of the member `key` of `object`, as it was written; the last one when the key
/// repeats, `None` when there is none. `object` must be valid JSON up to invalid UTF-8 in its
/// strings.
///
/// It is for a `serde` envelope decoded from [`lossy_per_byte`] text, whose raw members would
/// otherwise keep the replaced bytes. Nesting costs no stack: the peer picks its depth.
pub fn raw_member(object: &[u8], key: &str) -> Option<RawJson> {
    let object = trim(object);
    if object.first() != Some(&b'{') {
        return None;
    }
    let mut found = None;
    let (mut depth, mut start, mut colon) = (0usize, 0, None);
    let (mut in_string, mut escaped) = (false, false);
    for (i, &b) in object.iter().enumerate() {
        if in_string {
            in_string = escaped || b != b'"';
            escaped = !escaped && b == b'\\';
            continue;
        }
        if depth == 1 && matches!(b, b',' | b'}') {
            if let Some(c) = colon.take()
                && names(&object[start..c], key)
            {
                found = Some(&object[c + 1..i]);
            }
            start = i + 1;
        }
        match b {
            b'"' => in_string = true,
            b':' if depth == 1 => colon = Some(i),
            b'{' | b'[' => {
                depth += 1;
                if depth == 1 {
                    start = i + 1;
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    found.and_then(|value| RawJson::from_slice(value).ok())
}

/// Whether the JSON string `written` is `key`.
fn names(written: &[u8], key: &str) -> bool {
    serde_json::from_str::<String>(&lossy_per_byte(written)).is_ok_and(|k| k == key)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `F0 AC` (a truncated sequence), a lone `80` and `ED A0 80` (an encoded surrogate).
    const BAD: &[u8] = b"\xf0\xac|\x80|\xed\xa0\x80";

    #[test]
    fn keeps_the_bytes_and_reads_them_as_go_does() {
        let written = [b" {\"s\": \"".as_slice(), BAD, b"\"}\n"].concat();
        let raw = RawJson::from_slice(&written).expect("json");
        assert_eq!(raw.as_bytes(), [b"{\"s\": \"".as_slice(), BAD, b"\"}"].concat());
        assert_eq!(raw.text(), "{\"s\": \"\u{fffd}\u{fffd}|\u{fffd}|\u{fffd}\u{fffd}\u{fffd}\"}");
        assert_eq!(format!("{raw:?}"), r#"RawJson({\"s\": \"\xf0\xac|\x80|\xed\xa0\x80\"})"#);
        assert_eq!(RawJson::from_slice(b" [1] ").expect("json").as_bytes(), b"[1]");
        assert!(RawJson::from_slice(b" null ").expect("json").is_null());
        for bad in [b"\x80".as_slice(), b"{\x80}", b"{\"a\":\"\x80\"", b"\"\x80\" 1", b""] {
            assert!(RawJson::from_slice(bad).is_err(), "{bad:02x?}");
        }
    }

    #[test]
    fn a_member_is_found_by_its_key_and_keeps_its_bytes() {
        let object = [b" { \"a\" : {\"p\":[1,\"},\\\"\"]} , \"\\u0070\":[\"".as_slice(), BAD, b"\"] , \"b\":null}"].concat();
        assert_eq!(raw_member(&object, "p").expect("p").as_bytes(), [b"[\"".as_slice(), BAD, b"\"]"].concat());
        assert_eq!(raw_member(&object, "a").expect("a").as_bytes(), b"{\"p\":[1,\"},\\\"\"]}");
        assert!(raw_member(&object, "b").expect("b").is_null());
        assert_eq!(raw_member(&object, "c"), None);
        assert_eq!(raw_member(b"{\"a\":1,\"a\":2}", "a").expect("a").as_bytes(), b"2");
        for none in [b"{}".as_slice(), b"[\"a\",1]", b"\"a\"", b""] {
            assert_eq!(raw_member(none, "a"), None);
        }
        let deep = [b"{\"a\":".as_slice(), &[b'['; 200_000], &[b']'; 200_000], b",\"b\":\"\x80\"}"].concat();
        assert_eq!(raw_member(&deep, "b").expect("b").as_bytes(), b"\"\x80\"");
    }
}
