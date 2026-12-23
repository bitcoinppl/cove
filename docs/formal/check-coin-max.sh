#!/usr/bin/env bash
# Checks CoinMax.tla: the model must pass, and each control must fail on its own invariant
#
# Usage: WARPSPEC=/path/to/warpspec docs/formal/check-coin-max.sh
set -euo pipefail

cd "$(dirname "$0")"
warpspec="${WARPSPEC:-warpspec}"
export CUDA_VISIBLE_DEVICES=""

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# a pass is exit 0 and a violated invariant is exit 12; anything else, a timeout included, is an error
check() {
    local config=$1 expected=$2 invariant=${3:-} cfg=${4:-$1.cfg}
    local status=0 found

    timeout 90s "$warpspec" check --cpu --threads 2 --cache-dir "$work/$config" \
        CoinMax.tla "$cfg" --json >"$work/$config.json" 2>"$work/$config.log" || status=$?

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

# a control breaks one rule, so it must fail that rule's invariant and keep every other one
control() {
    local config=$1 invariant=$2

    check "$config" 12 "$invariant"
    sed -E "s/ $invariant( |\$)/\\1/" "$config.cfg" >"$work/$config-others.cfg"
    check "$config-others" 0 "" "$work/$config-others.cfg"
}

check CoinMax 0
control CoinMaxPlainBefore MaxIsEverything
control CoinMaxShownBefore ShownAmount
control CoinMaxFeeBefore CheckedFee
control CoinMaxLockBefore ApprovedUnlocked
control CoinMaxPickBefore ShownFee
check CoinMaxSmallWitness 12 NeverMaxWithSmall
check CoinMaxChangeWitness 12 NeverPickedWithChange
check CoinMaxRefreshWitness 12 NeverAfterRefresh
check CoinMaxRequoteWitness 12 NeverAfterRequote
check CoinMaxRefusalWitness 12 NeverAfterRefusal
