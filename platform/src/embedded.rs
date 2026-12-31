//! Bridge to the built-in `machina-catalog` crate shipped inside the binary.

use std::path::PathBuf;

use machina_catalog::MaterialiseError;

use crate::error::PlatformError;

/// Writes the embedded catalog to `<cache>/machina/catalog-<hash>/` and
/// returns that directory.
///
/// # Errors
///
/// Returns an error when there is no user cache directory or writing
/// the tree fails.
pub fn materialise_embedded() -> Result<PathBuf, PlatformError> {
    machina_catalog::materialise_embedded().map_err(|err| match err {
        MaterialiseError::NoCacheDir => PlatformError::NoCacheDir,
        MaterialiseError::Io { path, source } => {
            PlatformError::Io { path, source }
        }
    })
}

/// Returns the canonical `"<crate version> <catalog hash>"` stamp used to
/// verify whether an installed system catalog matches this binary.
#[must_use]
pub fn catalog_version_stamp() -> String {
    machina_catalog::version_stamp()
}
