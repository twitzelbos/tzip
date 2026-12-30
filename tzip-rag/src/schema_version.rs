//! Shared schema+version validation for `tzip.*` sidecars.
//!
//! Lives in its own top-level leaf module because both the store-side
//! writers and the query-side readers need the same `expected = v1`
//! constant and `(schema, version)` validator — threading it through
//! either `store` or `query` would complete a module cycle
//! (query depends on store, classify/cluster depend on query, store
//! writers depend on classify/cluster — which closes the loop). #301.

use thiserror::Error;

/// Supported sidecar schema version. Readers refuse anything else
/// with a clear error, so a future `v2` doesn't silently misread
/// through a `v1` reader.
pub const SIDECAR_SCHEMA_VERSION: &str = "v1";

/// Failure modes when a sidecar's `tzip.schema` / `tzip.version`
/// doesn't match what the reader supports. Kept out of the Parquet/
/// LanceDB error enums so callers can tell "wrong schema" apart from
/// "Parquet decode failure".
#[derive(Debug, Error)]
pub enum SchemaVersionError {
    #[error(
        "sidecar `{path}` is missing `tzip.schema` metadata — \
         not a tzip-produced sidecar, or written by a tool that \
         stripped file-level kv metadata"
    )]
    MissingSchema { path: String },
    #[error(
        "sidecar `{path}` has `tzip.schema={found}`, expected `{expected}`"
    )]
    WrongSchema {
        path: String,
        expected: &'static str,
        found: String,
    },
    #[error(
        "sidecar `{path}` is missing `tzip.version` metadata — \
         cannot verify it's compatible with this reader"
    )]
    MissingVersion { path: String },
    #[error(
        "sidecar `{path}` was written with `tzip.version={found}` but \
         this reader supports `{expected}` — upgrade tzip to read it"
    )]
    WrongVersion {
        path: String,
        expected: &'static str,
        found: String,
    },
}

/// Validate `tzip.schema` + `tzip.version` keys from an iterator of
/// (key, value) pairs. Used by every parquet-sidecar reader before
/// touching row data. `path` is for error reporting only — pass the
/// sidecar entry name (e.g. `".tzip/vectors.v1.parquet"`).
pub fn check_schema_version<'a, I, S1, S2>(
    kv: I,
    expected_schema: &'static str,
    path: &str,
) -> Result<(), SchemaVersionError>
where
    I: IntoIterator<Item = (S1, S2)>,
    S1: AsRef<str> + 'a,
    S2: AsRef<str> + 'a,
{
    let mut schema: Option<String> = None;
    let mut version: Option<String> = None;
    for (k, v) in kv {
        match k.as_ref() {
            "tzip.schema" => schema = Some(v.as_ref().to_string()),
            "tzip.version" => version = Some(v.as_ref().to_string()),
            _ => {}
        }
    }
    match schema {
        None => return Err(SchemaVersionError::MissingSchema { path: path.to_string() }),
        Some(s) if s != expected_schema => {
            return Err(SchemaVersionError::WrongSchema {
                path: path.to_string(),
                expected: expected_schema,
                found: s,
            });
        }
        Some(_) => {}
    }
    match version {
        None => Err(SchemaVersionError::MissingVersion { path: path.to_string() }),
        Some(v) if v != SIDECAR_SCHEMA_VERSION => Err(SchemaVersionError::WrongVersion {
            path: path.to_string(),
            expected: SIDECAR_SCHEMA_VERSION,
            found: v,
        }),
        Some(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kv_pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn accepts_correct_schema_and_version() {
        let kv = kv_pairs(&[("tzip.schema", "tzip-vectors"), ("tzip.version", "v1")]);
        check_schema_version(kv, "tzip-vectors", ".tzip/vectors.v1.parquet").unwrap();
    }

    #[test]
    fn rejects_missing_schema() {
        let kv = kv_pairs(&[("tzip.version", "v1")]);
        let err = check_schema_version(kv, "tzip-vectors", "foo").unwrap_err();
        assert!(matches!(err, SchemaVersionError::MissingSchema { .. }));
    }

    #[test]
    fn rejects_wrong_schema() {
        let kv = kv_pairs(&[("tzip.schema", "tzip-cluster"), ("tzip.version", "v1")]);
        let err = check_schema_version(kv, "tzip-vectors", "foo").unwrap_err();
        assert!(matches!(err, SchemaVersionError::WrongSchema { .. }));
    }

    #[test]
    fn rejects_future_version() {
        let kv = kv_pairs(&[("tzip.schema", "tzip-vectors"), ("tzip.version", "v2")]);
        let err = check_schema_version(kv, "tzip-vectors", "foo").unwrap_err();
        assert!(matches!(err, SchemaVersionError::WrongVersion { .. }));
    }

    #[test]
    fn rejects_missing_version() {
        let kv = kv_pairs(&[("tzip.schema", "tzip-vectors")]);
        let err = check_schema_version(kv, "tzip-vectors", "foo").unwrap_err();
        assert!(matches!(err, SchemaVersionError::MissingVersion { .. }));
    }
}
