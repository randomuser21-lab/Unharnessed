//! The packaged-asset directory.
//!
//! Assets (`mcp-services.bundled.json`) are generated at build time and shipped
//! beside the executable. The model snapshot loader was removed with the model
//! catalog; only the MCP services asset remains, parsed by the plugins lane.

use std::path::PathBuf;

/// The packaged MCP services asset file name (parsed by the plugins lane).
pub const PACKAGED_MCP_CATALOG_FILE: &str = "mcp-services.bundled.json";

/// Location of the bundled catalog assets.
#[derive(Debug, Clone)]
pub struct BundledAssets {
    dir: PathBuf,
}

impl BundledAssets {
    /// The package directory: `UNHARNESSED_PACKAGE_DIR` when set (the wire-internal
    /// identifier, kept for TS parity), else the executable's directory.
    pub fn package_dir() -> PathBuf {
        std::env::var_os("UNHARNESSED_PACKAGE_DIR")
            .filter(|value| !value.is_empty())
            .map_or_else(
                || uh_types::platform::executable_dir().unwrap_or_default(),
                PathBuf::from,
            )
    }

    /// Assets at the package root ([`BundledAssets::package_dir`]).
    #[must_use]
    pub fn at_package_root() -> Self {
        Self {
            dir: Self::package_dir(),
        }
    }

    /// Assets at an explicit directory (tests, staged installs).
    #[cfg(test)]
    pub(crate) fn from_dir(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The directory the assets are read from.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// Raw bytes of the bundled MCP services snapshot (the plugins lane owns
    /// parsing it).
    #[must_use]
    pub fn read_mcp_services(&self) -> Option<String> {
        crate::mcp::catalog::fetch::read_capped(
            &self.dir.join(PACKAGED_MCP_CATALOG_FILE),
            crate::mcp::catalog::fetch::MAX_CACHE_FILE_BYTES,
        )
        .and_then(|bytes| String::from_utf8(bytes).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_dir_reads_assets() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(PACKAGED_MCP_CATALOG_FILE), "{}").unwrap();
        let assets = BundledAssets::from_dir(dir.path());
        assert!(assets.read_mcp_services().is_some());
        assert_eq!(assets.dir(), dir.path());
    }
}
