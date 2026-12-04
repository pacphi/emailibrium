#!/usr/bin/env bash
# gmail-archive-probe.sh — watch what archive and undo do to one synthetic
# message in a real Gmail Inbox over IMAP.
#
# Runs backend/tests/live_gmail_archive_probe.rs. It appends one message
# (marked read, dated 1 Jan 2001, subject "emailibrium archive probe (safe
# to delete)") to INBOX, tries three archive/undo pairs on that message
# only, then permanently deletes it and checks nothing is left. It refuses
# a server that is not Gmail before writing anything.
#
# Usage (from the repository root):
#   scripts/gmail-archive-probe.sh <gmail-address> [output-file]
#
# The app password is read from the terminal without echo. It is passed to
# the test only through the environment, never on a command line, and is
# never written to the output file. The output goes to
# backend/target/gmail-archive-probe.txt unless you name another file.
set -euo pipefail

if [ "$#" -lt 1 ]; then
  sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'
  exit 2
fi

user="$1"
root="$(cd "$(dirname "$0")/.." && pwd)"
out="${2:-$root/backend/target/gmail-archive-probe.txt}"
mkdir -p "$(dirname "$out")"

# Without a real terminal, `read -s` cannot hide typing (for example when
# the command is started from an app's chat box): refuse rather than echo
# the password. Echo is also turned off explicitly and always restored.
if [ ! -t 0 ] || [ ! -t 2 ]; then
  echo "Run this in a terminal window: it cannot hide the password here." >&2
  exit 2
fi
printf 'App password for %s (not shown): ' "$user" >&2
trap 'stty echo 2>/dev/null || true' EXIT INT TERM
stty -echo
IFS= read -r password
stty echo
echo >&2

export EMAILIBRIUM_TEST_IMAP_HOST=imap.gmail.com
export EMAILIBRIUM_TEST_IMAP_PORT=993
export EMAILIBRIUM_TEST_IMAP_ENCRYPTION=ssl
export EMAILIBRIUM_TEST_IMAP_USERNAME="$user"
export EMAILIBRIUM_TEST_IMAP_ALLOW_INBOX=yes
export EMAILIBRIUM_TEST_IMAP_PASSWORD="$password"
unset password

status=0
{
  echo "# gmail-archive-probe at $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  (cd "$root/backend" && cargo +1.97.0 test --features vectors \
    --test live_gmail_archive_probe live_gmail_archive_probe \
    -- --ignored --nocapture 2>&1)
} >"$out" || status=$?
unset EMAILIBRIUM_TEST_IMAP_PASSWORD

grep -E '^(capabilities|All Mail|Trash|"Archive"|appended|A |B |C|A:|B:|C:|stopped|cleanup|test result)' "$out" || true
echo "exit status: $status; full output: $out"
exit "$status"
