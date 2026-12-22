//! - `orphans/`: leftovers by worktree with the daemon's recorded origins.

use std::sync::Arc;

use serde::Deserialize;
use spectra_cli::Ctx;
use spectra_contract::Case;

use super::{OriginsInput, host_ctx, replay_cases};

/// A case's recorded daemon answer, or Go's "no daemon" when it recorded none.
fn origins_ctx(case: &Case) -> (Ctx, Vec<String>) {
    #[derive(Deserialize)]
    struct Recorded {
        #[serde(default)]
        origins: Option<OriginsInput>,
    }
    let recorded: Recorded = case.input();
    let source = match recorded.origins {
        Some(mut o) => {
            o.response.resolve();
            spectra_host::orphans::OriginSource { response: o.response, unavailable: o.unavailable }
        }
        None => spectra_host::orphans::OriginSource {
            unavailable: spectra_host::orphans::origin::ORIGIN_NO_DAEMON.to_string(),
            ..Default::default()
        },
    };
    let (ctx, args) = host_ctx(case);
    (Ctx { origins: Arc::new(spectra_host::orphans::origin::FixedOrigins(source)), ..ctx }, args)
}

/// `spectra orphans`, JSON and text, on macOS `ps` and `lsof` answers and Linux `/proc` trees:
/// worktree grouping, removed worktrees and cwds, daemonize-by-design tools, `--pids`, the
/// daemon's recorded origins (and their absence), command lines with secrets, and its flag errors.
#[test]
fn orphans_matches_go_through_dispatch() {
    replay_cases("orphans", 31, &origins_ctx);
}

/// The recorded secrets are in what the case reads and in the full listing, and nowhere else.
#[test]
fn only_the_full_listing_has_the_arguments() {
    let case = |name: &str| spectra_contract::cases("orphans").into_iter().find(|c| c.name == name).expect("case");
    let read = |name: &str| String::from_utf8(case(name).expected_stdout()).expect("utf8");
    let full = read("text-darwin-secrets-full");
    // Twelve in arguments; `hunter2-g` is a name one gave itself.
    for id in 'a'..='m' {
        assert!(full.contains(&format!("hunter2-{id}")), "{id}");
    }
    for name in ["json-darwin-secrets", "text-darwin-secrets"] {
        assert!(!read(name).contains("hunter2"), "{name}");
    }
}
