//! How each wire struct decodes under Go's rules ([`crate::godecode`]): its Go type, its fields and
//! the Go type of each.

use crate::capabilities::{CapabilityManifest, Limits, OperationCapability, SchemaRef};
use crate::errors::WireError;
use crate::flows::{AppTraffic, FlowRecord, FlowReport, FlowTracker};
use crate::godecode::{At, Decoder, GoStruct, Node, go_deserialize};
use crate::host::HostInfo;
use crate::message::{HealthResult, InspectParams, Request, Response, SnapshotCreateParams};
use crate::result::DiagnosticResult;
use crate::spectra::{SpectraCapabilities, SpectraInterface};

go_deserialize!(
    Request,
    Response,
    WireError,
    HealthResult,
    InspectParams,
    SnapshotCreateParams,
    SchemaRef,
    OperationCapability,
    Limits,
    CapabilityManifest,
    DiagnosticResult,
    SpectraInterface,
    SpectraCapabilities,
    HostInfo,
    FlowReport,
    AppTraffic,
    FlowRecord,
    FlowTracker,
);

impl GoStruct for Request {
    const GO_TYPE: &'static str = "v1.Request";
    const NAME: &'static str = "Request";
    const FIELDS: &'static [&'static str] = &["protocol_version", "request_id", "operation", "timeout_ms", "params"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "protocol_version" => d.string(v, at, "string", &mut self.protocol_version),
            "request_id" => d.string(v, at, "string", &mut self.request_id),
            "operation" => d.cow(v, at, "v1.Operation", &mut self.operation.0),
            "timeout_ms" => d.int(v, at, "int", &mut self.timeout_ms),
            _ => d.raw(v, &mut self.params),
        }
        Ok(())
    }
}

impl GoStruct for Response {
    const GO_TYPE: &'static str = "v1.Response";
    const NAME: &'static str = "Response";
    const FIELDS: &'static [&'static str] = &["protocol_version", "request_id", "result", "error"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "protocol_version" => d.string(v, at, "string", &mut self.protocol_version),
            "request_id" => d.string(v, at, "string", &mut self.request_id),
            "result" => d.raw(v, &mut self.result),
            _ => return d.pointer(v, at, &mut self.error),
        }
        Ok(())
    }
}

impl GoStruct for WireError {
    const GO_TYPE: &'static str = "v1.Error";
    const NAME: &'static str = "Error";
    const FIELDS: &'static [&'static str] = &["code", "message"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "code" => d.cow(v, at, "v1.ErrorCode", &mut self.code.0),
            _ => d.string(v, at, "string", &mut self.message),
        }
        Ok(())
    }
}

impl GoStruct for HealthResult {
    const GO_TYPE: &'static str = "v1.HealthResult";
    const NAME: &'static str = "HealthResult";
    const FIELDS: &'static [&'static str] = &["capabilities"];

    fn field(&mut self, d: &mut Decoder, _: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        d.strukt(v, at, &mut self.capabilities)
    }
}

impl GoStruct for InspectParams {
    const GO_TYPE: &'static str = "v1.InspectParams";
    const NAME: &'static str = "InspectParams";
    const FIELDS: &'static [&'static str] = &["app_paths"];

    fn field(&mut self, d: &mut Decoder, _: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        strings(d, v, at, &mut self.app_paths)
    }
}

impl GoStruct for SnapshotCreateParams {
    const GO_TYPE: &'static str = "v1.SnapshotCreateParams";
    const NAME: &'static str = "SnapshotCreateParams";
    const FIELDS: &'static [&'static str] = &["include_apps"];

    fn field(&mut self, d: &mut Decoder, _: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        d.bool(v, at, &mut self.include_apps);
        Ok(())
    }
}

impl GoStruct for SchemaRef {
    const GO_TYPE: &'static str = "v1.SchemaRef";
    const NAME: &'static str = "SchemaRef";
    const FIELDS: &'static [&'static str] = &["name", "version"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "name" => d.string(v, at, "string", &mut self.name),
            _ => d.int(v, at, "int", &mut self.version),
        }
        Ok(())
    }
}

impl GoStruct for OperationCapability {
    const GO_TYPE: &'static str = "v1.OperationCapability";
    const NAME: &'static str = "OperationCapability";
    const FIELDS: &'static [&'static str] = &["name", "result_schema"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "name" => d.cow(v, at, "v1.Operation", &mut self.name.0),
            _ => return d.pointer(v, at, &mut self.result_schema),
        }
        Ok(())
    }
}

impl GoStruct for Limits {
    const GO_TYPE: &'static str = "v1.Limits";
    const NAME: &'static str = "Limits";
    const FIELDS: &'static [&'static str] = &["max_request_bytes", "max_response_bytes", "max_timeout_ms"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "max_request_bytes" => d.int(v, at, "int64", &mut self.max_request_bytes),
            "max_response_bytes" => d.int(v, at, "int64", &mut self.max_response_bytes),
            _ => d.int(v, at, "int", &mut self.max_timeout_ms),
        }
        Ok(())
    }
}

impl GoStruct for CapabilityManifest {
    const GO_TYPE: &'static str = "v1.CapabilityManifest";
    const NAME: &'static str = "CapabilityManifest";
    const FIELDS: &'static [&'static str] = &["protocol_versions", "spectra_version", "agent_version", "operations", "limits"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "protocol_versions" => return strings(d, v, at, &mut self.protocol_versions),
            "spectra_version" => d.string(v, at, "string", &mut self.spectra_version),
            "agent_version" => d.string(v, at, "string", &mut self.agent_version),
            "operations" => return structs(d, v, at, "[]v1.OperationCapability", &mut self.operations),
            _ => return d.strukt(v, at, &mut self.limits),
        }
        Ok(())
    }
}

impl GoStruct for DiagnosticResult {
    const GO_TYPE: &'static str = "v1.DiagnosticResult";
    const NAME: &'static str = "DiagnosticResult";
    const FIELDS: &'static [&'static str] = &["schema", "spectra_version", "data"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "schema" => return d.strukt(v, at, &mut self.schema),
            "spectra_version" => d.string(v, at, "string", &mut self.spectra_version),
            _ => d.raw(v, &mut self.data),
        }
        Ok(())
    }
}

impl GoStruct for SpectraInterface {
    const GO_TYPE: &'static str = "v1.SpectraInterface";
    const NAME: &'static str = "SpectraInterface";
    const FIELDS: &'static [&'static str] = &["name", "argv", "output", "result_schema"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "name" => d.string(v, at, "string", &mut self.name),
            "argv" => return strings(d, v, at, &mut self.argv),
            "output" => d.string(v, at, "string", &mut self.output),
            _ => return d.pointer(v, at, &mut self.result_schema),
        }
        Ok(())
    }
}

impl GoStruct for SpectraCapabilities {
    const GO_TYPE: &'static str = "v1.SpectraCapabilities";
    const NAME: &'static str = "SpectraCapabilities";
    const FIELDS: &'static [&'static str] = &["schema", "spectra_version", "os", "arch", "host", "interfaces"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "schema" => return d.strukt(v, at, &mut self.schema),
            "spectra_version" => d.string(v, at, "string", &mut self.spectra_version),
            "os" => d.string(v, at, "string", &mut self.os),
            "arch" => d.string(v, at, "string", &mut self.arch),
            "host" => return d.pointer(v, at, &mut self.host),
            _ => return structs(d, v, at, "[]v1.SpectraInterface", &mut self.interfaces),
        }
        Ok(())
    }
}

impl GoStruct for HostInfo {
    const GO_TYPE: &'static str = "v1.HostInfo";
    const NAME: &'static str = "HostInfo";
    const FIELDS: &'static [&'static str] = &["kind", "os", "model", "attachment"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "kind" => d.string(v, at, "string", &mut self.kind),
            "os" => d.string(v, at, "string", &mut self.os),
            "model" => d.string(v, at, "string", &mut self.model),
            _ => d.string(v, at, "string", &mut self.attachment),
        }
        Ok(())
    }
}

impl GoStruct for FlowReport {
    const GO_TYPE: &'static str = "v1.FlowReport";
    const NAME: &'static str = "FlowReport";
    const FIELDS: &'static [&'static str] = &["schema", "host", "generated_at_micros", "apps", "flows"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "schema" => return d.strukt(v, at, &mut self.schema),
            "host" => return d.strukt(v, at, &mut self.host),
            "generated_at_micros" => d.int(v, at, "int64", &mut self.generated_at_micros),
            "apps" => return structs(d, v, at, "[]v1.AppTraffic", &mut self.apps),
            _ => return structs(d, v, at, "[]v1.FlowRecord", &mut self.flows),
        }
        Ok(())
    }
}

impl GoStruct for AppTraffic {
    const GO_TYPE: &'static str = "v1.AppTraffic";
    const NAME: &'static str = "AppTraffic";
    const FIELDS: &'static [&'static str] = &["app_uid", "app_id", "label", "flows", "bytes_sent", "bytes_received"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "app_uid" => d.int_pointer(v, at, &mut self.app_uid),
            "app_id" => d.string_pointer(v, at, &mut self.app_id),
            "label" => d.string_pointer(v, at, &mut self.label),
            "flows" => d.int_pointer(v, at, &mut self.flows),
            "bytes_sent" => d.int(v, at, "int64", &mut self.bytes_sent),
            _ => d.int(v, at, "int64", &mut self.bytes_received),
        }
        Ok(())
    }
}

impl GoStruct for FlowRecord {
    const GO_TYPE: &'static str = "v1.FlowRecord";
    const NAME: &'static str = "FlowRecord";
    const FIELDS: &'static [&'static str] = &[
        "protocol",
        "initiator_addr",
        "initiator_port",
        "responder_addr",
        "responder_port",
        "packets_sent",
        "bytes_sent",
        "packets_received",
        "bytes_received",
        "first_seen_micros",
        "last_seen_micros",
        "display_name",
        "name_source",
        "dns_name",
        "sni",
        "alpn",
        "ja4",
        "ech",
        "app_uid",
        "app_id",
        "trackers",
    ];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "protocol" => d.int(v, at, "int64", &mut self.protocol),
            "initiator_addr" => d.string(v, at, "string", &mut self.initiator_addr),
            "initiator_port" => d.int(v, at, "int64", &mut self.initiator_port),
            "responder_addr" => d.string(v, at, "string", &mut self.responder_addr),
            "responder_port" => d.int(v, at, "int64", &mut self.responder_port),
            "packets_sent" => d.int(v, at, "int64", &mut self.packets_sent),
            "bytes_sent" => d.int(v, at, "int64", &mut self.bytes_sent),
            "packets_received" => d.int(v, at, "int64", &mut self.packets_received),
            "bytes_received" => d.int(v, at, "int64", &mut self.bytes_received),
            "first_seen_micros" => d.int(v, at, "int64", &mut self.first_seen_micros),
            "last_seen_micros" => d.int(v, at, "int64", &mut self.last_seen_micros),
            "display_name" => d.string_pointer(v, at, &mut self.display_name),
            "name_source" => d.string(v, at, "string", &mut self.name_source),
            "dns_name" => d.string_pointer(v, at, &mut self.dns_name),
            "sni" => d.string_pointer(v, at, &mut self.sni),
            "alpn" => return strings(d, v, at, &mut self.alpn),
            "ja4" => d.string_pointer(v, at, &mut self.ja4),
            "ech" => d.bool(v, at, &mut self.ech),
            "app_uid" => d.int_pointer(v, at, &mut self.app_uid),
            "app_id" => d.string_pointer(v, at, &mut self.app_id),
            _ => return structs(d, v, at, "[]v1.FlowTracker", &mut self.trackers),
        }
        Ok(())
    }
}

impl GoStruct for FlowTracker {
    const GO_TYPE: &'static str = "v1.FlowTracker";
    const NAME: &'static str = "FlowTracker";
    const FIELDS: &'static [&'static str] = &["id", "name", "categories"];

    fn field(&mut self, d: &mut Decoder, name: &str, v: &Node<'_>, at: At<'_>) -> Result<(), String> {
        match name {
            "id" => d.int(v, at, "int64", &mut self.id),
            "name" => d.string(v, at, "string", &mut self.name),
            _ => return strings(d, v, at, &mut self.categories),
        }
        Ok(())
    }
}

/// A `[]string` field.
fn strings(d: &mut Decoder, v: &Node<'_>, at: At<'_>, dst: &mut Option<Vec<String>>) -> Result<(), String> {
    d.slice(v, at, "[]string", dst, |d, item, s| {
        d.string(item, at, "string", s);
        Ok(())
    })
}

/// A slice of structs: each element is a struct-typed value at the slice's own path.
fn structs<T: GoStruct>(d: &mut Decoder, v: &Node<'_>, at: At<'_>, go_type: &str, dst: &mut Option<Vec<T>>) -> Result<(), String> {
    d.slice(v, at, go_type, dst, |d, item, elem| d.strukt(item, at, elem))
}
