#!/usr/bin/env bash
# Local PostgreSQL and Redis for development and tests.
#
# Runs the already installed server binaries as the current user. All data,
# sockets, pid files and logs live in ./.dev-db inside the project. It needs
# no root, no system service and no docker.
#
#   ./dev-db.sh [start]   start both servers (creates them on first run)
#   ./dev-db.sh stop      stop both servers
#   ./dev-db.sh status    show whether each server is running
#   ./dev-db.sh env       print DATABASE_URL, MILD_TEST_DATABASE_URL, REDIS_URL
#   ./dev-db.sh url NAME  print one URL: postgres | postgres-test | redis
#   ./dev-db.sh psql      open psql on the dev database
#   ./dev-db.sh reset     stop both servers and delete ./.dev-db
#
# Settings (environment): MILD_DEV_DB_DIR, MILD_PG_PORT (54329), MILD_REDIS_PORT (63799)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
STATE="${MILD_DEV_DB_DIR:-$ROOT/.dev-db}"
PG_PORT="${MILD_PG_PORT:-54329}"
REDIS_PORT="${MILD_REDIS_PORT:-63799}"
HOST=127.0.0.1

PG_DATA="$STATE/postgres/data"
PG_SOCKET_DIR="$STATE/postgres/run"
PG_LOG="$STATE/postgres/postgres.log"
PG_USER=postgres
PG_DB=mild_notify
PG_TEST_DB=mild_notify_test

REDIS_DIR="$STATE/redis"
REDIS_PID="$REDIS_DIR/redis.pid"
REDIS_LOG="$REDIS_DIR/redis.log"

# Clients talk to our server over TCP, not a socket from the environment.
export PGHOST="$HOST" PGPORT="$PG_PORT" PGUSER="$PG_USER"

log() { printf 'dev-db: %s\n' "$*" >&2; }
die() { log "error: $*"; exit 1; }

pg_bin() {
    local dir="${PG_BINDIR:-}"
    if [[ -z "$dir" ]] && command -v pg_config >/dev/null; then dir="$(pg_config --bindir)"; fi
    if [[ -n "$dir" && -x "$dir/$1" ]]; then echo "$dir/$1"; return; fi
    command -v "$1" || die "PostgreSQL program '$1' not found (set PG_BINDIR)"
}

url() {
    case "$1" in
        postgres) echo "postgres://$PG_USER@$HOST:$PG_PORT/$PG_DB" ;;
        postgres-test) echo "postgres://$PG_USER@$HOST:$PG_PORT/$PG_TEST_DB" ;;
        redis) echo "redis://$HOST:$REDIS_PORT" ;;
        *) die "unknown url '$1' (postgres | postgres-test | redis)" ;;
    esac
}

# Running means answering on our port, not just a pid file: after a reboot
# the old pid can belong to another process.
pg_running() { "$(pg_bin pg_isready)" -q -h "$HOST" -p "$PG_PORT" >/dev/null 2>&1; }

# A postmaster.pid whose pid is not a PostgreSQL server for this data
# folder was left by a crash or reboot. PostgreSQL refuses to start while
# that pid is alive (even as another program), so remove it.
remove_stale_pid_file() {
    local pid_file="$PG_DATA/postmaster.pid" pid cmdline
    [[ -f "$pid_file" ]] || return 0
    pid="$(head -n 1 "$pid_file")"
    cmdline="$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null || true)"
    if [[ "$cmdline" == *postgres* && "$cmdline" == *"$PG_DATA"* ]]; then
        return 0 # a real server for this folder (maybe still starting)
    fi
    log "removing stale $pid_file (pid $pid is ${cmdline:+"'${cmdline%% *}', "}not our PostgreSQL)"
    rm -f "$pid_file"
}
redis_running() { redis-cli -h "$HOST" -p "$REDIS_PORT" ping 2>/dev/null | grep -q PONG; }

start_pg() {
    mkdir -p "$PG_SOCKET_DIR"
    if [[ ! -f "$PG_DATA/PG_VERSION" ]]; then
        log "creating PostgreSQL cluster in $PG_DATA"
        # trust: only reachable from 127.0.0.1 and the socket in .dev-db.
        "$(pg_bin initdb)" -D "$PG_DATA" -U "$PG_USER" --auth=trust -E UTF8 --no-locale >"$STATE/postgres/initdb.log" 2>&1 \
            || { cat "$STATE/postgres/initdb.log" >&2; die "initdb failed"; }
    fi
    if pg_running; then
        log "PostgreSQL already running on $HOST:$PG_PORT"
    else
        remove_stale_pid_file
        log "starting PostgreSQL on $HOST:$PG_PORT (log: $PG_LOG)"
        "$(pg_bin pg_ctl)" -D "$PG_DATA" -l "$PG_LOG" -w -t 30 \
            -o "-p $PG_PORT -c listen_addresses=$HOST -c unix_socket_directories='$PG_SOCKET_DIR'" start >/dev/null \
            || { tail -n 20 "$PG_LOG" >&2; die "PostgreSQL did not start"; }
        pg_running || { tail -n 20 "$PG_LOG" >&2; die "PostgreSQL started but does not answer on $HOST:$PG_PORT"; }
    fi
    local db
    for db in "$PG_DB" "$PG_TEST_DB"; do
        if [[ -z "$("$(pg_bin psql)" -d postgres -tAc "SELECT 1 FROM pg_database WHERE datname = '$db'")" ]]; then
            "$(pg_bin createdb)" "$db" || die "could not create database $db"
            log "created database $db"
        fi
    done
}

start_redis() {
    mkdir -p "$REDIS_DIR"
    if redis_running; then
        log "Redis already running on $HOST:$REDIS_PORT"
        return
    fi
    log "starting Redis on $HOST:$REDIS_PORT (log: $REDIS_LOG)"
    redis-server --bind "$HOST" --port "$REDIS_PORT" --dir "$REDIS_DIR" \
        --daemonize yes --pidfile "$REDIS_PID" --logfile "$REDIS_LOG" \
        --save 60 1 --appendonly no
    local i
    for i in $(seq 50); do redis_running && return; sleep 0.1; done
    tail -n 20 "$REDIS_LOG" >&2
    die "Redis did not start"
}

stop_all() {
    if [[ -f "$PG_DATA/PG_VERSION" ]] && "$(pg_bin pg_ctl)" -D "$PG_DATA" status >/dev/null 2>&1; then
        "$(pg_bin pg_ctl)" -D "$PG_DATA" -m fast -w stop >/dev/null
        log "PostgreSQL stopped"
    else
        log "PostgreSQL not running"
    fi
    if redis_running; then
        redis-cli -h "$HOST" -p "$REDIS_PORT" shutdown >/dev/null 2>&1 || true
        for _ in $(seq 50); do redis_running || break; sleep 0.1; done
        log "Redis stopped"
    else
        log "Redis not running"
    fi
}

print_env() {
    echo "DATABASE_URL=$(url postgres)"
    echo "MILD_TEST_DATABASE_URL=$(url postgres-test)"
    echo "REDIS_URL=$(url redis)"
}

case "${1:-start}" in
    start)
        mkdir -p "$STATE/postgres"
        start_pg
        start_redis
        print_env
        ;;
    stop) stop_all ;;
    status)
        if pg_running; then echo "postgres: running  $(url postgres)"; else echo "postgres: stopped"; fi
        if redis_running; then echo "redis:    running  $(url redis)"; else echo "redis:    stopped"; fi
        ;;
    env) print_env ;;
    url) url "${2:?usage: $0 url postgres|postgres-test|redis}" ;;
    psql) shift; exec "$(pg_bin psql)" -d "$PG_DB" "$@" ;;
    reset)
        stop_all
        rm -rf "$STATE"
        log "removed $STATE"
        ;;
    *) die "unknown command '$1' (start | stop | status | env | url | psql | reset)" ;;
esac
