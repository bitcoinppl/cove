#!/usr/bin/env bash
set -euo pipefail

mkdir -p target/kani-solvers
cd target/kani-solvers
archive=cvc5-Linux-x86_64-static.zip
curl --fail --location --retry 3 --output "$archive" \
    "https://github.com/cvc5/cvc5/releases/download/cvc5-1.5.0/$archive"
echo "1627d6a1debbb64d1f7ae3659233d8e14e1ac53db22c1f4e5663da8972ddd6a6  $archive" | sha256sum --check
unzip -qo "$archive" '*/bin/cvc5'

# the CBMC backend selects cvc5 by name and does not forward solver options
cat > cvc5 <<'WRAPPER'
#!/bin/sh
exec "$(dirname "$0")/cvc5-Linux-x86_64-static/bin/cvc5" --solve-bv-as-int=sum "$@"
WRAPPER
chmod +x cvc5
