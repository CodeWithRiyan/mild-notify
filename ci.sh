#!/usr/bin/env bash
# CI: format, lint, the full test suite twice (SQLite, PostgreSQL), doc tests,
# and the API documentation.
#
#   ./ci.sh            (or: bash ci.sh, sh ci.sh)
#
# Everything is also written to target/ci.log; on failure the last lines say
# which step failed.
#
# MILD_TEST_DATABASE_URL (from the environment, or else from ./.env) picks the
# databases:
#   unset or empty        SQLite run: sqlite::memory:
#                         PostgreSQL run: local server from ./dev-db.sh (started if needed)
#   sqlite:...            SQLite run uses that file (tests run one at a time,
#                         since they share it); PostgreSQL run as above
#   postgres://...        PostgreSQL run uses that server; SQLite run in memory
# `sh ci.sh` runs dash on Ubuntu, which has no pipefail or arrays: re-run
# under bash. (POSIX syntax until here.)
if [ -z "${BASH_VERSION:-}" ]; then
    exec bash "$0" "$@"
fi
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

case "${1:-}" in
    -h | --help)
        sed -n '2,/^set -euo/p' "$0" | sed -n 's/^# \{0,1\}//p'
        exit 0
        ;;
    "") ;;
    *)
        echo "ci: unknown argument $1 (try --help)" >&2
        exit 2
        ;;
esac

# Keep a copy of everything for reporting problems.
mkdir -p target
LOG=target/ci.log
exec > >(tee "$LOG") 2>&1
CURRENT_STEP="setup"
trap 'status=$?; if [ $status -ne 0 ]; then printf "\nci: FAILED at step: %s (exit %s)\nci: full log: %s\n" "$CURRENT_STEP" "$status" "$PWD/$LOG"; fi' EXIT

VAR=MILD_TEST_DATABASE_URL

# The live provider tests are built (--all-features) but never call the real
# APIs from CI: they run only with MILD_LIVE_TESTS=1 (see tests/live/README.md).
unset MILD_LIVE_TESTS MILD_LIVE_TEST

# insta: a changed or new snapshot fails instead of being written.
# Review changes locally with `cargo insta review` (or INSTA_UPDATE=always).
export INSTA_UPDATE=no

step() {
    CURRENT_STEP="$*"
    printf '\n==> %s\n' "$*"
}
die() { printf 'ci: error: %s\n' "$*" >&2; exit 1; }
# Hide the password in URLs we print.
redact() { sed -E 's#(://[^:/@]+):[^@]*@#\1:***@#' <<<"$1"; }

# Read one KEY=value from .env without running the file as a script.
dotenv_value() {
    [[ -f .env ]] || return 0
    sed -nE "s/^[[:space:]]*(export[[:space:]]+)?$1[[:space:]]*=[[:space:]]*(.*)$/\2/p" .env |
        tail -n 1 | sed -E "s/[[:space:]]+#.*$//; s/^\"(.*)\"$/\1/; s/^'(.*)'$/\1/"
}

url="${!VAR:-}"
source_of_url="environment"
if [[ -z "$url" ]]; then
    url="$(dotenv_value "$VAR")"
    source_of_url=".env"
fi
url="$(xargs <<<"$url")" # trim

sqlite_url="sqlite::memory:"
sqlite_args=()
pg_url=""
case "$url" in
    "")
        source_of_url="default"
        ;;
    sqlite:*)
        sqlite_url="$url"
        if [[ "$url" != *":memory:"* && "$url" != *"mode=memory"* ]]; then
            # Tests run from the crate folder, so anchor a relative file path
            # at the project root, where .env lives.
            if [[ "$url" =~ ^sqlite:(//)?([^/?][^?]*)(\?.*)?$ ]]; then
                sqlite_url="sqlite:$PWD/${BASH_REMATCH[2]}${BASH_REMATCH[3]}"
            fi
            # The tests share one file, so run them one at a time.
            sqlite_args=(--test-threads 1)
        fi
        ;;
    postgres://* | postgresql://*)
        pg_url="$url"
        ;;
    *)
        die "$VAR from $source_of_url is neither sqlite: nor postgres:// ($(redact "$url"))"
        ;;
esac

if [[ -z "$pg_url" ]]; then
    step "starting local PostgreSQL (./dev-db.sh)"
    ./dev-db.sh start >/dev/null
    pg_url="$(./dev-db.sh url postgres-test)"
fi

echo "$VAR from $source_of_url"
echo "  SQLite:     $(redact "$sqlite_url") ${sqlite_args[*]}"
echo "  PostgreSQL: $(redact "$pg_url")"

CURRENT_STEP="checking the PostgreSQL connection"
# Fail now, not after a 30 s timeout in every PostgreSQL test.
if command -v psql >/dev/null && ! PGCONNECT_TIMEOUT=5 psql "$pg_url" -tAc 'SELECT 1' >/dev/null 2>&1; then
    die "cannot connect to $(redact "$pg_url") (is it running? ./dev-db.sh status)"
fi

step "cargo fmt --check"
cargo fmt --all --check

step "cargo clippy (all features)"
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

step "cargo check (default features)"
cargo check --workspace --all-targets --locked

step "tests on SQLite"
env "$VAR=$sqlite_url" cargo nextest run --workspace --all-features --locked --no-fail-fast "${sqlite_args[@]}"

step "tests on PostgreSQL"
env "$VAR=$pg_url" cargo nextest run --workspace --all-features --locked --no-fail-fast

step "doc tests"
cargo test --workspace --all-features --locked --doc

step "API documentation (broken links and missing docs fail)"
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked

if [[ -f deny.toml ]]; then
    step "cargo deny"
    cargo deny check
fi

printf '\nci: all checks passed (SQLite and PostgreSQL)\n'
