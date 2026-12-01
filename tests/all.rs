//! The crate's integration tests, one module per file, linked into one test binary
//! (`autotests = false` in Cargo.toml): one link and one binary on disk instead of
//! one per file (decision 0153). Run one file's tests with a filter on its module,
//! `cargo test -p <crate> --test all -- <file>::`.

mod direnv;
mod envrc;
mod facade;
mod mode_line;

/// The packages these tests run with: this one and those it needs (decision 0182).
pub(crate) fn packages() -> Vec<edom_api::package::NativePackage> {
    vec![edom_envrc::package(), edom_lsp::package()]
}
