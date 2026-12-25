//! The `spectra.flows` document: a phone's traffic, per app and per flow.
//!
//! [`FlowRecord`] is written exactly as `spectra-mobile-core` writes its own (a test there holds
//! the two equal), so a flow reads the same whether the phone's app or a tethered collector saw it.

use serde::Serialize;

use crate::capabilities::SchemaRef;
use crate::errors::{ErrorCode, ProtocolError};
use crate::godecode;
use crate::host::HostInfo;
use crate::limits::MAX_RESPONSE_BYTES;
use crate::result::check_result_schema;

pub const SCHEMA_FLOWS: &str = "spectra.flows";
pub const FLOWS_SCHEMA_VERSION: i64 = 1;

/// The `spectra.flows` document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Default)]
pub struct FlowReport {
    pub schema: SchemaRef,
    /// The phone the traffic is from.
    pub host: HostInfo,
    /// Microseconds since the Unix epoch, as are the flows' times.
    pub generated_at_micros: i64,
    /// Totals per app. A source that only counts bytes per app (Android's netstats) fills this
    /// and leaves `flows` empty.
    pub apps: Option<Vec<AppTraffic>>,
    pub flows: Option<Vec<FlowRecord>>,
}

/// One app's traffic; both `app_uid` and `app_id` `null` is traffic no app was found for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Default)]
pub struct AppTraffic {
    /// Android's app uid.
    pub app_uid: Option<i64>,
    /// Android package name or iOS bundle id.
    pub app_id: Option<String>,
    /// The name to show.
    pub label: Option<String>,
    /// `null` when the source counts bytes only.
    pub flows: Option<i64>,
    pub bytes_sent: i64,
    pub bytes_received: i64,
}

/// One flow. "Sent" is from the initiator (the app, for outbound connections).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Default)]
pub struct FlowRecord {
    /// IP protocol number (6 TCP, 17 UDP).
    pub protocol: i64,
    pub initiator_addr: String,
    pub initiator_port: i64,
    pub responder_addr: String,
    pub responder_port: i64,
    pub packets_sent: i64,
    pub bytes_sent: i64,
    pub packets_received: i64,
    pub bytes_received: i64,
    pub first_seen_micros: i64,
    pub last_seen_micros: i64,
    /// The text to show for the responder.
    pub display_name: Option<String>,
    /// Where `display_name` came from: `unknown`, `dns`, `sni` or `ech_ip_only`. Read any other
    /// value as `unknown`.
    pub name_source: String,
    pub dns_name: Option<String>,
    pub sni: Option<String>,
    pub alpn: Option<Vec<String>>,
    pub ja4: Option<String>,
    /// The ClientHello carried Encrypted Client Hello.
    pub ech: bool,
    pub app_uid: Option<i64>,
    pub app_id: Option<String>,
    pub trackers: Option<Vec<FlowTracker>>,
}

/// A tracker a flow's name matched, from the Exodus list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Default)]
pub struct FlowTracker {
    pub id: i64,
    pub name: String,
    pub categories: Option<Vec<String>>,
}

fn invalid(message: impl AsRef<str>) -> ProtocolError {
    ProtocolError::coded(ErrorCode::INVALID_REQUEST, format!("invalid_request: flow report: {}", message.as_ref()))
}

/// Every one of `fields` is in `0..=max`.
fn in_range(what: &str, max: i64, fields: &[(&str, i64)]) -> Result<(), ProtocolError> {
    match fields.iter().find(|(_, v)| !(0..=max).contains(v)) {
        Some((name, v)) => Err(invalid(format!("{what}: {name} {v} out of range"))),
        None => Ok(()),
    }
}

impl FlowReport {
    /// An unsupported schema is `incompatible_spectra`; anything else is `invalid_request`.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.schema.name != SCHEMA_FLOWS {
            return Err(ProtocolError::coded(
                ErrorCode::INCOMPATIBLE_SPECTRA,
                format!("incompatible_spectra: schema name {:?}, want {SCHEMA_FLOWS:?}", self.schema.name),
            ));
        }
        check_result_schema(&self.schema)?;
        self.host.check().map_err(invalid)?;
        in_range("report", i64::MAX, &[("generated_at_micros", self.generated_at_micros)])?;
        for (i, app) in self.apps.iter().flatten().enumerate() {
            app.validate(&format!("apps[{i}]"))?;
        }
        for (i, flow) in self.flows.iter().flatten().enumerate() {
            flow.validate(&format!("flows[{i}]"))?;
        }
        Ok(())
    }
}

impl AppTraffic {
    fn validate(&self, what: &str) -> Result<(), ProtocolError> {
        in_range(what, u32::MAX.into(), &[("app_uid", self.app_uid.unwrap_or_default())])?;
        let counts = [("flows", self.flows.unwrap_or_default()), ("bytes_sent", self.bytes_sent), ("bytes_received", self.bytes_received)];
        in_range(what, i64::MAX, &counts)
    }
}

impl FlowRecord {
    fn validate(&self, what: &str) -> Result<(), ProtocolError> {
        if self.initiator_addr.is_empty() || self.responder_addr.is_empty() {
            return Err(invalid(format!("{what}: initiator_addr and responder_addr are required")));
        }
        in_range(what, u8::MAX.into(), &[("protocol", self.protocol)])?;
        in_range(what, u16::MAX.into(), &[("initiator_port", self.initiator_port), ("responder_port", self.responder_port)])?;
        in_range(what, u32::MAX.into(), &[("app_uid", self.app_uid.unwrap_or_default())])?;
        let counts = [
            ("packets_sent", self.packets_sent),
            ("bytes_sent", self.bytes_sent),
            ("packets_received", self.packets_received),
            ("bytes_received", self.bytes_received),
            ("first_seen_micros", self.first_seen_micros),
            ("last_seen_micros", self.last_seen_micros),
        ];
        in_range(what, i64::MAX, &counts)
    }
}

/// Decodes and validates a flow report, rejecting oversized input and trailing data.
pub fn decode_flow_report(data: &[u8]) -> Result<FlowReport, ProtocolError> {
    if i64::try_from(data.len()).map_or(true, |n| n > MAX_RESPONSE_BYTES) {
        return Err(ProtocolError::coded(ErrorCode::MESSAGE_TOO_LARGE, "message_too_large: flow report"));
    }
    let decoded: FlowReport = godecode::from_slice(data).map_err(|e| invalid(format!("decode: {e}")))?;
    decoded.validate()?;
    Ok(decoded)
}
