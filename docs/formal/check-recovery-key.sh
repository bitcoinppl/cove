#!/usr/bin/env bash
# Checks RecoveryKey.tla: the model must pass, and each control and witness must fail on its own invariant
#
# Usage: WARPSPEC=/path/to/warpspec docs/formal/check-recovery-key.sh
set -euo pipefail

cd "$(dirname "$0")"
warpspec="${WARPSPEC:-warpspec}"
export CUDA_VISIBLE_DEVICES=""

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# a pass is exit 0 and a violated invariant is exit 12; anything else, a timeout included, is an error
check() {
    local config=$1 expected=$2 invariant=${3:-}
    local status=0 found

    timeout 90s "$warpspec" check --cpu --threads 2 --cache-dir "$work/$config" \
        RecoveryKey.tla "$config.cfg" --json >"$work/$config.json" 2>"$work/$config.log" || status=$?

    if [[ $status != "$expected" ]]; then
        echo "FAIL $config: exit $status, expected $expected" >&2
        cat "$work/$config.json" "$work/$config.log" >&2
        exit 1
    fi

    found=$(jq -r '.violation.property // empty' "$work/$config.json")
    if [[ $found != "$invariant" ]]; then
        echo "FAIL $config: violated '$found', expected '$invariant'" >&2
        cat "$work/$config.json" >&2
        exit 1
    fi

    echo "ok $config: exit $status${invariant:+, $invariant violated as expected}"
}

check RecoveryKey 0
check RecoveryKeyOwnerBefore 12 NoNewMismatch
check RecoveryKeyRebuildBefore 12 FolderKeys
check RecoveryKeyDetailsBefore 12 DetailsFollowKey
check RecoveryKeyStageBefore 12 NoNewMismatch
check RecoveryKeyReadBefore 12 VerifiedWasRead
check RecoveryKeyAdviceBefore 12 WorkingKeyKept
for witness in Repaired RepairedOnly StoppedAfterSave Rebuilt ReplacedMismatch RestoredOwned \
    RestoredOnly EnabledAfterRestore RefusedWorking; do
    check "RecoveryKey${witness}Witness" 12 "Never$witness"
done
