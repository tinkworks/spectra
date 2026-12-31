#!/usr/bin/env bash
set -euo pipefail

# Print the Team ID of the Developer ID Application identity in a keychain, for
# the release build to stamp into `spectra` (SPECTRA_TEAM_ID).
#
# Usage: scripts/signing-team-id.sh <keychain-path>
#
# Apple ends the identity's name with the Team ID: "Developer ID Application:
# <name> (<TEAMID>)". Fails unless the keychain's identities name exactly one.

if [[ $# -ne 1 ]]; then
    echo "Usage: $0 <keychain-path>" >&2
    exit 2
fi

identities="$(security find-identity -v -p codesigning "$1")"
teams="$(sed -n 's/.*"Developer ID Application: .*(\([[:upper:][:digit:]]\{10\}\))".*/\1/p' <<<"$identities" | sort -u)"
if [[ ! "$teams" =~ ^[[:upper:][:digit:]]{10}$ ]]; then
    echo "error: expected one Developer ID Application Team ID in the keychain" >&2
    exit 1
fi
printf '%s\n' "$teams"
