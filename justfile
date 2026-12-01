# Run inside edom's dev shell: `nix develop ../edom -c just <recipe>`, with edom
# checked out beside this repository.
# An edom checkout, for its spec checker (EDOM names another).
edom := env_var_or_default("EDOM", "../edom")

default: check

check: fmt-check lint test check-spec

test:
    cargo nextest run --no-fail-fast
    cargo test --doc

lint:
    cargo clippy --all-targets -- -D warnings

fmt:
    cargo fmt

fmt-check:
    cargo fmt -- --check

# The spec's rules against the tests that check them, with edom's checker; edom's own
# rules may be named in `spec:` comments too.
check-spec:
    python3 {{edom}}/scripts/check-spec.py --root . --refs {{edom}} -q
