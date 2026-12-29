#!/bin/sh
# Runs the tests of our additions to the changed copy of str0m. Its own tests need packages the copy does not
# list, and some of them check the constants we changed, so this works on a copy and only runs `wire_test`.
set -e
cd "$(dirname "$0")/../vendor"
work=${TMPDIR:-/tmp}/wire-str0m-test
mkdir -p "$work/docs"
cp -r str0m/Cargo.toml str0m/src str0m/README.md "$work/"
echo '{}' > "$work/docs/chrome-sdp.json"
grep -q '^\[dev-dependencies\]' "$work/Cargo.toml" || printf '\n[dev-dependencies]\nserde_json = "1"\nsystemstat = "0.2"\ntracing-subscriber = { version = "0.3", features = ["env-filter"] }\n[workspace]\n' >> "$work/Cargo.toml"
cd "$work"
exec cargo test -j4 --lib wire_test "$@"
