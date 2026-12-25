# Capabilities manifest

`spectra capabilities --json` emits one JSON object describing the CLI interfaces this build supports. `spectra capabilities` prints a short human-readable table. The manifest is local and requires no host inspection.

The manifest uses `SpectraCapabilities` from the standard-library-only
`github.com/kaeawc/spectra-protocol/protocol/v1` package. Its decoder validates
the emitted document and its result-schema advertisements.

```json
{
  "schema": {"name": "spectra.capabilities", "version": 1},
  "spectra_version": "dev",
  "os": "darwin",
  "arch": "arm64",
  "interfaces": [
    {"name": "version", "argv": ["version"], "output": "text"},
    {"name": "inspect", "argv": ["--json", "<app_path>..."], "output": "json", "result_schema": {"name": "spectra.inspect", "version": 1}},
    {"name": "snapshot", "argv": ["snapshot", "--json", "[--no-apps]"], "output": "json", "result_schema": {"name": "spectra.snapshot", "version": 1}},
    {"name": "load", "argv": ["load", "--json", "[--top <n>]", "[--root <dir>]...", "[--max-load-per-cpu <x>]", "[--min-free-gb <gib>]", "[--backoff-free-gb <gib>]", "[--sample <duration>]"], "output": "json", "result_schema": {"name": "spectra.load", "version": 1}},
    {"name": "orphans", "argv": ["orphans", "--json", "[--root <dir>]...", "[--min-age <duration>]"], "output": "json", "result_schema": {"name": "spectra.orphans", "version": 1}},
    {"name": "owner", "argv": ["owner", "--json", "[--timeout <duration>]", "<target>"], "output": "json", "result_schema": {"name": "spectra.owner", "version": 1}},
    {"name": "owner.under", "argv": ["owner", "--under", "--json", "[--timeout <duration>]", "<dir>..."], "output": "json", "result_schema": {"name": "spectra.owner.under", "version": 1}},
    {"name": "lineage", "argv": ["lineage", "--json", "<pid>"], "output": "json", "result_schema": {"name": "spectra.lineage", "version": 1}},
    {"name": "spawns", "argv": ["spawns", "--json", "[--interval <duration>]", "[--duration <duration>]", "[--pid <pid>]"], "output": "json", "result_schema": {"name": "spectra.spawns", "version": 1}},
    {"name": "idle", "argv": ["idle", "--json", "[--root <dir>]...", "[--pids <pid,...>]", "[--min-age <duration>]", "[--max-cpu <pct>]", "[--window <duration>]", "[--timeout <duration>]"], "output": "json", "result_schema": {"name": "spectra.idle", "version": 1}},
    {"name": "startup", "argv": ["startup", "list", "--json", "[--scope user|system|all]", "[--include-apple]"], "output": "json", "result_schema": {"name": "spectra.startup", "version": 1}},
    {"name": "startup.disable", "argv": ["startup", "disable", "<label>", "--json", "[--scope user]"], "output": "json", "result_schema": {"name": "spectra.startup.change", "version": 1}},
    {"name": "startup.enable", "argv": ["startup", "enable", "<label>", "--json", "[--scope user]"], "output": "json", "result_schema": {"name": "spectra.startup.change", "version": 1}},
    {"name": "uninstall.plan", "argv": ["uninstall", "plan", "--json", "<app_path|bundle_id>"], "output": "json", "result_schema": {"name": "spectra.uninstall.plan", "version": 1}},
    {"name": "uninstall.apply", "argv": ["uninstall", "apply", "--plan", "<plan_file>", "--json", "[--dry-run]", "[--quit]", "[--include-low-confidence]", "[--data-only]", "[--leftovers]"], "output": "json", "result_schema": {"name": "spectra.uninstall.apply", "version": 1}},
    {"name": "capabilities", "argv": ["capabilities", "--json"], "output": "json", "result_schema": {"name": "spectra.capabilities", "version": 1}}
  ]
}
```

`spectra_version` is the exact text printed by `spectra version`, without its trailing newline. `os` and `arch` are the build's Go runtime platform. The `inspect`, `startup`, `startup.disable`, `startup.enable`, `uninstall.plan` and `uninstall.apply` interfaces are advertised only on macOS builds, where app inspection and launchd are available. `inspect` returns an array of [result objects](result-schema.md); `spawns` returns newline-delimited JSON records; every other JSON interface returns a single object. The version interface is plain text and therefore omits `result_schema`.

Interface names are unique, so a command with several output shapes has one entry per shape: `owner` and `owner.under`, `startup` (list) and `startup.disable`/`startup.enable`, `uninstall.plan` and `uninstall.apply`. The JSON shape of every Spectra-owned schema (`spectra.load`, `spectra.orphans`, `spectra.owner`, `spectra.owner.under`, `spectra.lineage`, `spectra.spawns`, `spectra.idle`, `spectra.startup`, `spectra.startup.change`, `spectra.uninstall.plan`, `spectra.uninstall.apply`) is documented in [Command result schemas](command-schemas.md).

The `argv` values describe supported invocation shapes, not every flag. Angle brackets mark a value supplied by the caller (for `inspect`, an absolute app path); the ellipsis permits repeating it. Square brackets mark an optional flag, and `a|b` inside one marks alternatives. A snapshot caller may also pass `--no-store` to avoid local persistence.

## Phones

A document that describes a phone carries `host` between `arch` and `interfaces`. Without it, which is
what `spectra capabilities` prints, the document describes the computer itself.

```json
"host": {"kind": "mobile", "os": "ios", "model": "iPhone17,1", "attachment": "tethered"}
```

| Field | Value |
| --- | --- |
| `kind` | `mobile` |
| `os` | The phone's OS: `android` or `ios`. The document's own `os` and `arch` stay the platform of the Spectra build that wrote it. |
| `model` | The model as the phone reports it; required |
| `attachment` | `tethered` (attached to the computer running Spectra, nothing installed) or `app` (the phone's Spectra app reports) |

A decoder rejects any other value as `incompatible_spectra`. `host` has no serial number or UDID.

A phone's traffic is a `spectra.flows` version 1 document (`FlowReport` in `kae-spectra-protocol`): `schema`,
the same `host`, `generated_at_micros`, `apps` (totals per app) and `flows`. Times are microseconds since the
Unix epoch. An unknown value is `null`: `apps[].flows` is `null` when the source counts only bytes, and
`app_uid` and `app_id` are both `null` for traffic no app was found for. A flow has the fields of
[`FlowRecord` in the mobile core](../design/mobile-core-api.md#types), written the same way. No command
advertises `spectra.flows` yet. `contract/cases/protocol-mobile` records both documents for both platforms.

## Stability

Proxy consumers must check each JSON interface's `result_schema` name and version before decoding its result. Fields may be added within a major schema version. Removing or renaming a field, or changing its JSON type, requires a result schema version bump. This rule applies independently to each schema. The protocol module owns the inspect, snapshot, capabilities and flows schemas; Spectra owns the rest, and a test fails when one of their Go result types drifts from its documented field list. A new capability can add an interface entry without changing an existing result schema.
