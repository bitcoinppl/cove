#!/usr/bin/env bash
# use the same Linux x86_64 releases as xtask swift-tools without building xtask
set -euo pipefail

bin=$(mktemp -d)
install_tool() {
    local tool=$1 repo=$2 archive=$3 member=$4 version digest
    version=$(jq -er --arg tool "$tool" '.[$tool].version' tools/swift-tools.json)
    digest=$(jq -er --arg tool "$tool" '.[$tool].sha256["linux-x86_64"]' tools/swift-tools.json)
    [[ $digest =~ ^[0-9a-f]{64}$ ]]

    curl --fail --silent --show-error --location --retry 3 \
        "https://github.com/$repo/releases/download/$version/$archive" -o "$bin/$archive"
    printf '%s  %s\n' "$digest" "$bin/$archive" | sha256sum --check -
    unzip -p "$bin/$archive" "$member" > "$bin/$tool"
    chmod +x "$bin/$tool"
}

install_tool swiftformat nicklockwood/SwiftFormat swiftformat_linux.zip swiftformat_linux
install_tool swiftlint realm/SwiftLint swiftlint_linux_amd64.zip swiftlint-static
echo "$bin" >> "$GITHUB_PATH"
