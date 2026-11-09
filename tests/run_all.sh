#!/bin/bash
# Unit + integration tests (no root). Usage: tests/run_all.sh
set -euo pipefail
cd "$(dirname "$0")/.."
cargo test --release
cargo build --release
tests/integration/loopback.sh target/release/udp2nlane
