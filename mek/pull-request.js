// What mek (tinkworks/mek) checks on a pull request to tinkworks/spectra, beside .github/workflows/ci.yml.
// Shadow only: mek posts these checks and nothing requires them; ci.yml's checks stay the required
// ones until both always agree (tinkworks/mek#50).
//
// A branch in this repository runs its own copy of this file, a fork the one on the target branch; both
// on the files as they would be after the merge. A fork never gets a machine, so `mek` is red on its pull
// requests.

// The `ci` profiles of Cargo.toml and .config/nextest.toml, as ci.yml's `test` and `test-linux` use.
const ci = { profile: "ci", env: { NEXTEST_PROFILE: "ci" } };

// The mobile core's feature sets that the workspace build doesn't cover, as ci.yml's `mobile-core features` steps.
const mobileCore = { ...ci, packages: ["kae-spectra-mobile-core"], noDefaultFeatures: true };

await Promise.all([
  // These read the repository through GitHub's API: nothing builds and no script runs.
  repoRules(),
  // Both lockfiles, and the desktop's in step with the root's about this repository's own crates
  // (scripts/check-rules.sh).
  lockRules({ second: "desktop/Cargo.lock", stale: "desktop/Cargo.lock" }),
  // nagz reads the whole tree, not only what the change adds as ci.yml's step does, so it decides nothing.
  nagz({ advisory: true }),

  // Quick checks on one machine.
  together({
    checks: [
      { function: "format" },
      { function: "format", workspace: "desktop" },
      // Advisory: mek's shellcheck is newer than the runner's and warns (SC2337) on scripts that pass ci.yml.
      // shellcheck only: GitHub runs none of shfmt, actionlint and zizmor, and the tree doesn't pass them.
      { function: "shellLint", tools: ["shellcheck"], advisory: true },
    ],
  }),
  // The scripts' own tests, as ci.yml's `validate-workflows`. Left out, as they can't pass on mek's machine: those
  // that download a tool (the machine's tests have no network), that build a crate (nothing is fetched for it), or
  // that expect no rustup in /usr/bin (cloud-setup). GitHub's workflows still run them.
  shellTest({
    paths: ["scripts/test-*.sh"],
    exclude: [
      "scripts/test-ci-plan.sh",
      "scripts/test-cloud-setup.sh",
      "scripts/test-release-manifest.sh",
      "scripts/test-release-tag-check.sh",
      "scripts/test-tlc.sh",
    ],
  }),

  lint({ profile: "ci", features: "all" }),
  lint({ profile: "ci", workspace: "desktop" }),

  // The root workspace's tests, on mek's Linux machine and on the owner's Mac.
  test({ ...ci }),
  test({ ...mobileCore, features: ["tier-developer", "full"] }),
  test({ ...mobileCore, features: ["tier-store"] }),
  // The desktop's own workspace, as rust.yml's `desktop-linux` tests it. Without NEXTEST_PROFILE: nextest reads
  // .config/nextest.toml from the workspace's root, and desktop/ has none.
  test({ profile: "ci", workspace: "desktop" }),
  // Advisory: shown, but not counted in `mek`. With no runner online it answers "No machine", and a Mac's
  // runner takes no job yet unless it is started with --host-network (mek docs/runners.md).
  test({ ...ci, on: "mac", advisory: true }),
]);
