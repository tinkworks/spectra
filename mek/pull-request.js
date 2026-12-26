// What mek (tinkworks/mek) checks on a pull request to tinkworks/spectra, beside .github/workflows/ci.yml.
// Shadow only: mek posts these checks and nothing requires them; ci.yml's checks stay the required
// ones until both always agree (tinkworks/mek#50).
//
// A branch in this repository runs its own copy of this file, a fork the one on the target branch; both
// on the files as they would be after the merge. A fork never gets a machine.

// The `ci` profiles of Cargo.toml and .config/nextest.toml, as ci.yml's `test` and `test-linux` use.
const ci = { profile: "ci", env: { NEXTEST_PROFILE: "ci" } };

await Promise.all([
  // These read the repository through GitHub's API: nothing builds and no script runs.
  repoRules(),
  lockRules(),

  // The root workspace's tests, on mek's Linux machine and on the owner's Mac (its runner has to be online).
  test({ ...ci }),
  test({ ...ci, on: "mac" }),
]);
