#!/bin/sh

set -eu

# this scripts run tests 

# Get the directory where this script is located
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export MAS_HOME="$(dirname "$SCRIPT_DIR")"

DOCKER_COMPOSE_FILE="$SCRIPT_DIR/docker-compose.yml"



# start the postgres service if not running already
echo "Step 1: Checking PostgreSQL service status..."

# Check if postgres container is running
# NB: use -f so the check works regardless of the current directory
if ! docker compose -f $DOCKER_COMPOSE_FILE ps postgres | grep -q "Up"; then
    echo "PostgreSQL is not running. Starting docker-compose services..."
    docker compose -f $DOCKER_COMPOSE_FILE up -d postgres

    # Wait for PostgreSQL to be ready.
    # NB: this script runs with `set -e`, so the readiness check MUST live in
    # the `until` condition: a standalone `pg_isready` call aborts the whole
    # script on the first "no response" instead of waiting.
    echo "Waiting for PostgreSQL to be ready..."
    MAX_WAIT=300
    WAITED=0
    until docker compose -f $DOCKER_COMPOSE_FILE exec -T postgres pg_isready -U postgres > /dev/null 2>&1; do
        if [ "$WAITED" -ge "$MAX_WAIT" ]; then
            echo "Error: PostgreSQL was not ready after ${MAX_WAIT}s" >&2
            exit 1
        fi
        echo "PostgreSQL not ready yet (waited ${WAITED}s)..."
        sleep 5
        WAITED=$((WAITED + 5))
    done
    echo "PostgreSQL is ready!"
else
    echo "PostgreSQL is already running."
fi

cd "$MAS_HOME/frontend"

# Check if -f flag is present in command line arguments

echo "Installing npm dependencies..."
pnpm install
echo "Step 4/7: Building frontend and static resources..."
pnpm run build-tchap


cd $MAS_HOME

# unit tests
export DATABASE_URL=postgresql://postgres:postgres@localhost:5439/postgres
# NB: when DATABASE_URL is set, sqlx verifies queries at compile time against
# the live database. The syn2mas queries reference temporary tables
# (syn2mas_restore_*, syn2mas__*) which only exist while syn2mas itself runs,
# so compilation would fail with "relation ... does not exist".
# Force offline verification using the committed .sqlx query data instead;
# tests still connect to DATABASE_URL at runtime.
export SQLX_OFFLINE=true
#cargo test --lib handlers
cargo test --workspace
# cargo test -p tchap
