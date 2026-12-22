#!/usr/bin/env bash
# Breaks one rule of cove-approval at a time, in a copy, and requires the proof of that rule to fail
#
# Usage: docs/formal/check-approved-transaction.sh [--list | name-of-one-control]
# Each run works in its own copy, so the controls that --list prints can run at the same time
set -euo pipefail

crate="$(cd "$(dirname "$0")/../../rust/crates/cove-approval" && pwd)"
only="${1:-}"
export CUDA_VISIBLE_DEVICES=""

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# a copy outside the workspace compiles only the crate and `bitcoin`, at the locked versions
mkdir "$work/crate"
cp -r "$crate/src" "$work/crate/src"
cp "$crate/../../Cargo.lock" "$work/crate/Cargo.lock"
bitcoin=$(awk '/^name = "bitcoin"$/ { getline; gsub(/[^0-9.]/, ""); print; exit }' "$crate/../../Cargo.lock")
cat >"$work/crate/Cargo.toml" <<TOML
[package]
name = "cove-approval"
version = "0.1.0"
edition = "2024"

[dependencies]
bitcoin = "=$bitcoin"

[lints.rust]
unexpected_cfgs = { level = "warn", check-cfg = ['cfg(kani)'] }

[workspace]
TOML

exact_signing="a signed transaction is accepted exactly when its payment is unchanged"
exact_review="a review passes exactly when the transaction makes the payment shown"
ran=0

# the named assertion must be the only failure, so a timeout, a compile error or an unwinding
# failure can never pass for a caught mistake
control() {
    local name=$1 harness=$2 message=$3 from=$4 to=$5
    local log="$work/$name.log" status=0 failed

    if [[ $only == --list ]]; then
        echo "$name"
        ran=$((ran + 1))
        return
    fi

    [[ -z $only || $only == "$name" ]] || return 0
    ran=$((ran + 1))

    FROM="$from" TO="$to" perl -0pe '
        BEGIN { ($from, $to) = @ENV{qw(FROM TO)} }
        $count = s/\Q$from\E/$to/g;
        END { die "the changed line must occur once, found $count\n" unless $count == 1 }
    ' "$crate/src/lib.rs" >"$work/crate/src/lib.rs"

    (cd "$work/crate" && timeout 15m cargo kani --harness "$harness" \
        -Z unstable-options --cbmc-args --unwindset memcmp.0:34) >"$log" 2>&1 || status=$?

    failed=$(sed -nE 's/^Failed Checks: "?([^"]*)"?$/\1/p' "$log" | sort -u)
    if [[ $status == 0 || $failed != "$message" ]]; then
        echo "FAIL $name: exit $status, failed checks: ${failed:-none}" >&2
        tail -40 "$log" >&2
        exit 1
    fi

    echo "ok $name: $harness failed as expected"
}

control version signing_only_is_exact "$exact_signing" \
    'approved.version != signed.version' 'false'
control lock-time signing_only_is_exact "$exact_signing" \
    'approved.lock_time != signed.lock_time' 'false'
control outpoint signing_only_is_exact "$exact_signing" \
    'approved.previous_output == signed.previous_output' 'true'
control sequence signing_only_is_exact "$exact_signing" \
    'approved.sequence == signed.sequence' 'true'
control input-count signing_only_is_exact "$exact_signing" \
    'approved.input.len() == signed.input.len()' 'true'
control outputs signing_only_is_exact "$exact_signing" \
    'approved.output != signed.output' 'approved.output.len() != signed.output.len()'
control amount review_is_exact "$exact_review" \
    'output.value == self.amount && ' ''
control recipient review_is_exact "$exact_review" \
    ' && output.script_pubkey.as_script() == self.recipient' ''
control change review_is_exact "$exact_review" \
    '!returns_the_rest' 'false'
control fee review_is_exact "$exact_review" \
    'fee != Some(self.fee)' 'fee.is_none()'
control total review_is_exact "$exact_review" \
    'self.amount.checked_add(self.fee) != Some(self.total)' 'false'

if [[ $ran == 0 ]]; then
    echo "no control is named '$only'" >&2
    exit 1
fi
