# Crow's commands. `just` lists them. Details: AGENTS.md and docs/testing.md.

# List the recipes
default:
    @just --list

# Fetch Zed's GPUI into vendor/zed (first build, or after scripts/fetch-gpui.sh or a patch changes)
setup:
    ./scripts/fetch-gpui.sh

# Run Crow from the terminal (debug build)
dev *args:
    cargo run -p crow-app -- {{args}}

# Build target/bundle/Crow.app and open it: the app for hand checks
app:
    ./scripts/bundle.sh --open

# Build the app, copy it to /Applications and install the `crow` command
install:
    ./scripts/bundle.sh --install

# Format the code
fmt:
    cargo fmt

# Clippy, as CI runs it (workspace, and the fuzz build)
lint:
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy -p crow-app --features fuzz --all-targets -- -D warnings

# Unit and GPUI keystroke tests (includes fuzz_smoke)
test *args:
    cargo test --workspace {{args}}

# The same tests under a private TMPDIR; fails on leftover fixtures
test-temp:
    ./scripts/check-test-temp.sh

# Before every commit: format check, clippy, tests
check:
    cargo fmt --check
    just lint
    cargo test --workspace

# Regenerate docs/keys.md and docs/configuration.md after a keymap or config-default change
docs:
    CROW_UPDATE_DOCS=1 cargo test -p crow-app keys_doc
    CROW_UPDATE_DOCS=1 cargo test -p crow-core --test docs

# 100k-folder bench (makes the fixture the first time). Compare with main, not with old numbers
bench:
    test -d target/fixture-100k || cargo run --release -p crow-app -- --make-fixture target/fixture-100k 100000
    cargo run --release -p crow-app -- --bench target/fixture-100k

# Build the website into target/site; `just site --serve` serves it on :8765
site *args:
    ./scripts/site.sh {{args}}

# Build the release .dmg (never tags, pushes or publishes); `just release --no-tag` skips the tag check
release *args:
    ./scripts/release.sh {{args}}

# Delete build leftovers Cargo left in target/ without forcing a recompile (`--dry-run` reports only)
clean-target *args:
    ./scripts/clean-target.py {{args}}
