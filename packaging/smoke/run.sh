#!/usr/bin/env bash
# Start the debug build with a small SQLite file, click through it and save
# pictures.  usage: run.sh <folder of the binaries> <output folder>
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
bin=$(cd "$1" && pwd)
mkdir -p "$2" && out=$(cd "$2" && pwd -W 2>/dev/null || pwd)
mkdir -p "$out/data"
db="$out/data/people.db"
: > "$db"
url="sqlite:///${db#/}"
export SQLVANTA_DATA_DIR="$out/data"
"$bin/sqlvanta-cli" query "$url" -e "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL)"
"$bin/sqlvanta-cli" query "$url" -e "INSERT INTO people (name) VALUES ('Ada'), ('Grace'), ('Linus')"
cp "$here/desktop.txt" "$out/desktop.txt"
# The script clicks English labels, whatever the language of the computer.
echo 'language = "en"' > "$out/data/settings.toml"
export SQLVANTA_DEV_UNLOCK="smoke-$RANDOM-$RANDOM-$RANDOM" SQLVANTA_CONNECTIONS="People=$url" SQLVANTA_DEV_CONNECT=1 SQLVANTA_DEV_SCRIPT="$out/desktop.txt"
"$bin/sqlvanta" &
app=$!
( sleep 120; kill "$app" ) >/dev/null 2>&1 &
guard=$!
wait "$app" || code=$?
kill "$guard" 2>/dev/null || true
cat "$out/desktop.log"
rm -rf "$out/data"
tail -1 "$out/desktop.log" | grep -q 'DONE, 0 failed'
exit "${code:-0}"
