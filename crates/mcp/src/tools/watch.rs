//! The tools that read the running daemon's host monitoring: `host_health` (Go's
//! `toolHostHealth`) and `alerts` (Go's `toolAlerts`). Both answer a structured
//! `daemon_unavailable`, `daemon_timeout` or `daemon_error` text when the daemon cannot.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::value::RawValue;
use spectra_base::gojsondecode::match_field;
use spectra_daemon::hostwatch::{Alert, Sample};

use crate::args::{Arg, Ty, decode_args};
use crate::ctx::CallCtx;
use crate::daemon;
use crate::registry::Registry;
use crate::result::{ToolResult, tool_error};
use crate::tools::Deps;

const HEALTH_ARGS: &[Arg] = &[Arg::new("samples", "Samples", Ty::Int)];

const ALERTS_ARGS: &[Arg] = &[
    Arg::new("action", "Action", Ty::Str),
    Arg::new("state", "State", Ty::Str),
    Arg::new("limit", "Limit", Ty::Int),
    Arg::new("id", "ID", Ty::Str),
];

/// The arguments `mark`, `unmark` and `export` added. Decoded on their own so a type error in the
/// original four keeps the recorded text.
const MARK_ARGS: &[Arg] = &[Arg::new("mark", "Mark", Ty::Str), Arg::new("note", "Note", Ty::Str), Arg::new("by", "By", Ty::Str)];

/// Registers this module's tools.
pub fn register(reg: &mut Registry, deps: &Deps) {
    let d = deps.clone();
    let _ = reg.register("host_health", move |c, raw| host_health(&d.bind(c), raw));
    let d = deps.clone();
    let _ = reg.register("alerts", move |ctx, raw| alerts(&d.bind(ctx), ctx, raw));
}

/// Go's `map[string]any{"sample": ..., "active_alerts": ..., "recent_samples": ...}`: the keys
/// sorted, a nil slice as `null`.
#[derive(Serialize)]
struct Health {
    active_alerts: Option<Vec<Alert>>,
    recent_samples: Option<Vec<Sample>>,
    sample: Option<Sample>,
}

fn host_health(deps: &Deps, raw: Option<&RawValue>) -> ToolResult {
    let a = match decode_args(raw, HEALTH_ARGS) {
        Ok(a) => a,
        Err(e) => return tool_error(e),
    };
    let samples = a.int("samples");
    if !(0..=240).contains(&samples) {
        return tool_error("samples must be 0..240");
    }
    let got = deps.link.with(|c| {
        let (sample, alerts) = c.current()?;
        let recent = if samples == 0 { None } else { c.samples(samples)? };
        Ok((sample, alerts, recent))
    });
    let (sample, alerts, recent) = match got {
        Ok(v) => v,
        Err(f) => return daemon::tool_error(&f),
    };
    let active = alerts.as_ref().map_or(0, Vec::len);
    if sample.at.is_zero() {
        return deps.envelope_with(
            format!("the daemon has not taken its first host sample yet; {active} active alerts"),
            vec!["Retry host_health in a few seconds, or use load for a direct reading.".to_string()],
            Some(Health { active_alerts: alerts, recent_samples: recent, sample: None }),
        );
    }
    deps.envelope_with(
        format!(
            "host load {:.2} across {} cores; memory pressure {}; {active} active alerts",
            sample.load1, sample.ncpu, sample.memory_pressure
        ),
        Vec::new(),
        Some(Health { active_alerts: alerts, recent_samples: recent, sample: Some(sample) }),
    )
}

fn alerts(deps: &Deps, _: &CallCtx, raw: Option<&RawValue>) -> ToolResult {
    let req = match AlertsRequest::decode(raw) {
        Ok(r) => r,
        Err(e) => return tool_error(e),
    };
    let summary = format!("daemon alerts {}", req.action);
    let one = |r: Result<Alert, daemon::Failure>| match r {
        Ok(alert) => deps.envelope(summary.clone(), Some(alert)),
        Err(f) => daemon::tool_error(&f),
    };
    let AlertsRequest { action, state, id, limit, mark, note, by } = &req;
    match action.as_str() {
        "ack" => one(deps.link.with(|c| c.ack(id))),
        "mark" => one(deps.link.with(|c| c.mark(id, mark, by, note))),
        "unmark" => one(deps.link.with(|c| c.mark(id, "", "", ""))),
        "export" => match deps
            .link
            .with(|c| c.export(if mark.is_empty() { "marked" } else { mark }, if *limit == 0 { EXPORT_LIMIT } else { *limit }))
        {
            Ok(rows) => deps.envelope(summary, Some(rows)),
            Err(f) => daemon::tool_error(&f),
        },
        _ => match deps.link.with(|c| if mark.is_empty() { c.alerts(state, *limit) } else { c.alerts_marked(state, mark, *limit) }) {
            Ok(alerts) => deps.envelope(summary, Some(alerts)),
            Err(f) => daemon::tool_error(&f),
        },
    }
}

/// How many alerts `export` returns when the call gives no `limit`, as `spectra alerts export` does.
const EXPORT_LIMIT: i64 = 100;

/// Refuses an argument the tool does not have, as `spectra alerts` refuses an unknown flag.
fn refuse_unknown(raw: Option<&RawValue>) -> Result<(), String> {
    let known: Vec<&str> = ALERTS_ARGS.iter().chain(MARK_ARGS).map(|a| a.key).collect();
    // `null` arguments are none; anything else that is no object has failed to decode already.
    let given: BTreeMap<String, &RawValue> = raw.and_then(|r| serde_json::from_str(r.get()).ok()).unwrap_or_default();
    match given.keys().find(|k| match_field(k, &known).is_none()) {
        Some(k) => Err(format!("unknown argument {k:?} (valid: {})", known.join(", "))),
        None => Ok(()),
    }
}

/// The `alerts` tool's arguments, defaulted and checked.
struct AlertsRequest {
    action: String,
    state: String,
    id: String,
    limit: i64,
    mark: String,
    note: String,
    by: String,
}

impl AlertsRequest {
    fn decode(raw: Option<&RawValue>) -> Result<AlertsRequest, String> {
        let a = decode_args(raw, ALERTS_ARGS)?;
        let m = decode_args(raw, MARK_ARGS)?;
        refuse_unknown(raw)?;
        let or = |v: String, default: &str| if v.is_empty() { default.to_string() } else { v };
        let req = AlertsRequest {
            action: or(a.string("action"), "list"),
            state: or(a.string("state"), "firing"),
            id: a.string("id"),
            limit: a.int("limit"),
            mark: m.string("mark"),
            note: m.string("note"),
            by: or(m.string("by"), "mcp"),
        };
        req.check()?;
        req.check_stray(&m.string("by"))?;
        Ok(req)
    }

    /// Refuses an argument the action does not take, as `spectra alerts` does. An empty one counts
    /// as absent, and `state` and `limit` go with any action, as the CLI's flags do.
    fn check_stray(&self, by: &str) -> Result<(), String> {
        let action = self.action.as_str();
        let marks = action == "mark";
        for (name, value, taken) in [
            ("id", self.id.as_str(), matches!(action, "ack" | "mark" | "unmark")),
            ("mark", self.mark.as_str(), matches!(action, "list" | "mark" | "export")),
            ("note", self.note.as_str(), marks),
            ("by", by, marks),
        ] {
            if !taken && !value.is_empty() {
                return Err(format!("{name} does not apply to {action}"));
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<(), String> {
        let action = self.action.as_str();
        if !(0..=2000).contains(&self.limit) {
            return Err("limit must be 1..2000".into());
        }
        if !matches!(action, "list" | "ack" | "mark" | "unmark" | "export") {
            return Err("action must be list, ack, mark, unmark, or export".into());
        }
        if !matches!(self.state.as_str(), "firing" | "resolved" | "all") {
            return Err("state must be firing, resolved, or all".into());
        }
        if matches!(action, "ack" | "mark" | "unmark") && self.id.is_empty() {
            return Err(format!("id is required for {action}"));
        }
        let (valid, message): (&[&str], &str) = match action {
            "mark" => (&["useful", "noise"], "mark must be useful or noise"),
            "list" => (&["", "useful", "noise", "marked", "unmarked"], "mark must be useful, noise, marked, or unmarked"),
            "export" => (&["", "useful", "noise", "marked"], "mark must be useful, noise, or marked"),
            _ => return Ok(()),
        };
        if valid.contains(&self.mark.as_str()) { Ok(()) } else { Err(message.into()) }
    }
}
