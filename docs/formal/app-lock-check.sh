#!/usr/bin/env bash
# Checks AppLock.tla with WarpSpec: each configuration must end the way listed here, and a
# violation must name the listed invariant. Set WARPSPEC to the binary; needs jq
set -euo pipefail

cd "$(dirname "$0")"
export CUDA_VISIBLE_DEVICES=""
warpspec="${WARPSPEC:?set WARPSPEC to the warpspec binary}"
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT

# the time limit, a crash or a setup error gives another exit code or no violation, so it fails here
check() {
    local config=$1 expected_exit=$2 expected_property=$3 status=0
    timeout 90s "$warpspec" check --cpu --threads 2 --cache-dir "$out/$config" \
        AppLock.tla "$config.cfg" --json >"$out/$config.json" 2>"$out/$config.err" || status=$?

    local property
    property=$(jq -r '.violation.property // "none"' "$out/$config.json") || property=unreadable
    if [[ $status != "$expected_exit" || $property != "$expected_property" ]]; then
        echo "FAIL $config: exit $status and $property, expected exit $expected_exit and $expected_property" >&2
        cat "$out/$config.err" >&2
        return 1
    fi

    echo "ok $config: exit $status, $property, $(jq -r '.stats | "\(.generated) generated, \(.distinct) distinct, depth \(.depth)"' "$out/$config.json")"
}

check UncheckedBefore 12 NoLockedEffect
check AdmitBefore 12 SameSession
check ArrivalBefore 12 SameSession
check LateArrivalBefore 12 SameSession
check AppLockReturnBefore 12 SameSession
check FinishBefore 12 NoLockedEffect
check SessionBefore 12 SameSession
check AppLockRelockBefore 12 SameSession
check AppLockModeBefore 12 SameMode
check AppLockWipeBefore 12 SameSession
check AppLockCancelBefore 12 SameSession
check AppLockAskBefore 12 AsksFirst
check AppLockAnswerBefore 12 NoLockedEffect
check AppLockReplayBefore 12 ActsOnce
check AppLock 0 none
check AppLockProgress 12 SomeWayUnused
check AppLockReject 12 NeverDropped
