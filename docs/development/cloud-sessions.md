# Cloud sessions

A Claude Code cloud session or a new Hive worker starts without the pinned toolchain and with an empty
`~/.cargo/registry`. `scripts/cloud-setup.sh` fetches both ahead of time, so the first `cargo c` only
compiles. The cloud environment and Hive run the same script.

It is for developing Spectra. To run a released Spectra inside a Hive VM, see
[Hive VMs](../operations/hive.md).

## What the script does

1. Installs the toolchain `rust-toolchain.toml` pins, with its components. Without `rustup`, it first
   installs a pinned `rustup`, checked by SHA-256.
2. Runs `cargo fetch --locked` for `Cargo.lock` and `desktop/Cargo.lock`.
3. Installs a prebuilt `cargo-nextest`, pinned and checked by SHA-256, for `cargo t`. `--no-nextest`
   skips it. It downloads the archive itself because these machines don't have `cargo binstall` either.

Every step checks first, without the network, whether it is done. A second run takes under a second and
works offline, and so do `--offline` builds after the first run. The script supports Linux on x86_64 and
arm64, builds nothing, and writes only to `RUSTUP_HOME` and `CARGO_HOME` (`rustup`'s installer also adds
its `PATH` line to the shell profile).

## Claude Code cloud environment

Paste this into the environment's **Setup script** field
([how setup scripts run](https://code.claude.com/docs/en/cloud-environments#setup-scripts)):

```bash
#!/bin/bash
d="$(mktemp -d)" &&
  git clone -q --depth 1 --branch main https://github.com/tinkworks/spectra "$d/spectra" &&
  bash "$d/spectra/scripts/cloud-setup.sh" || true
rm -rf "$d"
```

It clones `main` instead of using the session's checkout, which can sit on a branch nobody has reviewed.
`|| true` lets the session start cold when a download fails. Claude Code keeps the resulting disk for later
sessions and rebuilds it about every two days, or when the setup script field changes. A session whose
lockfile is newer fetches only what is missing.

## Hive

Run `bash scripts/cloud-setup.sh` from a checkout of `main` on the worker that a repository Snapshot is
taken from. The toolchain and the registry are under `/root`, which a Snapshot keeps.

To save the dependency build too, also run this there before taking the Snapshot, with a target directory
outside the checkout (a Snapshot does not keep the checkout). Workers then need the same
`CARGO_TARGET_DIR`, and reuse the build only for the `ci` profile:

```bash
CARGO_TARGET_DIR=/root/spectra-target cargo check --locked --all-targets --profile ci
```

Take the Snapshot only from `main`, never from a worker that ran a branch, so that no lane's state reaches
another. Take a new one weekly, or when `Cargo.lock`, `desktop/Cargo.lock` or `rust-toolchain.toml` changes.

## No shared compiler cache

Agent sessions get no write credentials for a shared compiler cache (sccache on S3 or R2): a session that can
write to it can poison the builds of every other session. If one is ever added, sessions get read-only
credentials and only CI on `main` writes.

## Times

Measured 2026-12-25 in one Claude Code cloud routine session (4 cores, 15 GB), one run each, with empty
`CARGO_HOME`, `RUSTUP_HOME` and target directories, `CARGO_INCREMENTAL=0` and no debug info:

| Step | Time |
| --- | --- |
| `cargo c`, nothing installed | 79 s |
| `cargo c --offline`, after `cloud-setup.sh` | 64 s |
| `cloud-setup.sh`, nothing installed | 45 s |
| `cloud-setup.sh` again, with no network | 0.7 s |

The 45 s also covers the desktop lockfile and `cargo-nextest`, which `cargo c` does not need. Most of what
is left is compiling the dependencies, which only a Snapshot with a target directory saves. Hive has not
been measured.

Tests: `make test-cloud-setup`.
