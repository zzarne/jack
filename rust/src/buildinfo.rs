//! Build provenance metadata — the single source of truth shared by the CLI
//! banner (`--version` / startup line) and the web `/health` endpoint.
//!
//! The values are captured at *compile* time by `build.rs` (git revision,
//! dirty flag, branch, UTC build timestamp, profile, target, features, rustc
//! version, copyright year) and baked into the binary via `cargo:rustc-env`.
//! Every field degrades to a placeholder rather than failing, so a build
//! without git (or any other capture failure) still renders a sensible banner.

/// Identifying details mirrored from the Python implementation's
/// `jack/version.py` — the Rust port shares jack's authorship, license and
/// home; only the version number is the port's own.
pub const AUTHORS: &str = "Arne Zellentin, Pim Zandbergen";
pub const LICENSE: &str = "GPLv2";
pub const URL: &str = "https://github.com/jack-cli-cd-ripper/jack";
/// Fallback copyright year when the last-commit year cannot be captured.
pub const FALLBACK_COPYRIGHT_YEAR: &str = "2026";

/// Build provenance for the running binary. Serialises to JSON for the web
/// `/health` endpoint; the CLI banner formats the same fields.
#[derive(Clone, Debug, serde::Serialize)]
pub struct BuildInfo {
    /// Package version (e.g. `0.1.0`).
    pub version: String,
    /// Short git revision (e.g. `839aefeb`), or `unknown`.
    pub revision: String,
    /// Whether the tree was dirty (uncommitted tracked changes) at build time.
    pub dirty: bool,
    /// Git branch (or `unknown` / detached).
    pub branch: String,
    /// UTC build timestamp (RFC3339), or `unknown`.
    pub built: String,
    /// Cargo profile (`debug` / `release` / …).
    pub profile: String,
    /// Target triple (e.g. `x86_64-unknown-linux-gnu`).
    pub target: String,
    /// Comma-joined enabled cargo features.
    pub features: String,
    /// rustc version line (semver + host/date).
    pub rustc: String,
    /// Copyright year (year of the last commit).
    pub copyright_year: String,
    /// Authors (mirrored from the Python `jack/version.py`).
    pub authors: String,
    /// SPDX-style license identifier.
    pub license: String,
    /// Project home URL.
    pub url: String,
}

impl BuildInfo {
    /// The revision with a `[+dirty]` suffix when the build came from a dirty
    /// tree (e.g. `839aefeb[+dirty]`), for at-a-glance display.
    pub fn revision_display(&self) -> String {
        if self.dirty {
            format!("{}[+dirty]", self.revision)
        } else {
            self.revision.clone()
        }
    }
}

/// Read the build metadata captured by `build.rs` (compile-time env vars).
pub fn info() -> BuildInfo {
    BuildInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        revision: option_env!("JACK_GIT_REVISION")
            .unwrap_or("unknown")
            .to_string(),
        dirty: option_env!("JACK_GIT_DIRTY") == Some("dirty"),
        branch: option_env!("JACK_GIT_BRANCH")
            .unwrap_or("unknown")
            .to_string(),
        built: option_env!("JACK_BUILD_TIMESTAMP")
            .unwrap_or("unknown")
            .to_string(),
        profile: option_env!("JACK_BUILD_PROFILE")
            .unwrap_or("unknown")
            .to_string(),
        target: option_env!("JACK_BUILD_TARGET")
            .unwrap_or("unknown")
            .to_string(),
        features: option_env!("JACK_FEATURES").unwrap_or("none").to_string(),
        rustc: option_env!("JACK_RUSTC_VERSION")
            .unwrap_or("unknown")
            .to_string(),
        copyright_year: option_env!("JACK_COPYRIGHT_YEAR")
            .unwrap_or(FALLBACK_COPYRIGHT_YEAR)
            .to_string(),
        authors: AUTHORS.to_string(),
        license: LICENSE.to_string(),
        url: URL.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_is_populated() {
        let b = info();
        // version always comes from CARGO_PKG_VERSION
        assert!(!b.version.is_empty());
        // every field renders (degrades to a placeholder, never empty/None)
        assert!(!b.revision.is_empty());
        assert!(!b.branch.is_empty());
        assert!(!b.built.is_empty());
        assert!(!b.profile.is_empty());
        assert!(!b.target.is_empty());
        assert!(!b.features.is_empty());
        assert!(!b.rustc.is_empty());
        assert!(!b.copyright_year.is_empty());
        assert_eq!(b.authors, AUTHORS);
        assert_eq!(b.license, LICENSE);
        assert_eq!(b.url, URL);
    }

    #[test]
    fn revision_display_appends_dirty_suffix() {
        let mut b = info();
        b.revision = "abc12345".to_string();
        b.dirty = false;
        assert_eq!(b.revision_display(), "abc12345");
        b.dirty = true;
        assert_eq!(b.revision_display(), "abc12345[+dirty]");
    }

    #[test]
    fn build_info_serialises_to_json() {
        // the web /health endpoint serialises BuildInfo; make sure it does
        let v = serde_json::to_value(info()).unwrap();
        assert_eq!(v["version"], serde_json::json!(info().version));
        assert!(v["revision"].is_string());
        assert!(v["dirty"].is_boolean());
        assert!(v.get("copyright_year").is_some());
    }
}
