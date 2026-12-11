//! Pure schema-fence decision rules for `catalogd --reader`.
//!
//! A reader never migrates the catalog. On startup and on each periodic poll it
//! checks `PRAGMA user_version` and `catalog_meta` against the pinned version
//! and the initial `catalog_id` observed at boot.

use crate::{CATALOG_SCHEMA_GENERATION, CATALOG_SCHEMA_VERSION};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaFenceState {
    pub expected_version: i64,
    pub expected_generation: &'static str,
    pub initial_catalog_id: Option<String>,
}

impl Default for SchemaFenceState {
    fn default() -> Self {
        Self {
            expected_version: CATALOG_SCHEMA_VERSION,
            expected_generation: CATALOG_SCHEMA_GENERATION,
            initial_catalog_id: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedCatalogMeta {
    pub user_version: i64,
    pub meta_schema_version: i64,
    pub catalog_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FenceVerdict {
    Compatible,
    SchemaMismatch { reason: String },
    CatalogIdentityChanged { expected: String, observed: String },
}

impl SchemaFenceState {
    pub fn evaluate(&self, observed: &ObservedCatalogMeta) -> FenceVerdict {
        if observed.user_version != self.expected_version {
            return FenceVerdict::SchemaMismatch {
                reason: format!(
                    "PRAGMA user_version={} does not match expected {}",
                    observed.user_version, self.expected_version
                ),
            };
        }
        if observed.meta_schema_version != self.expected_version {
            return FenceVerdict::SchemaMismatch {
                reason: format!(
                    "catalog_meta.schema_version={} does not match expected {}",
                    observed.meta_schema_version, self.expected_version
                ),
            };
        }
        if observed.catalog_id.is_empty() {
            return FenceVerdict::SchemaMismatch {
                reason: "catalog_meta.catalog_id is empty".to_string(),
            };
        }
        if let Some(expected_id) = &self.initial_catalog_id {
            if expected_id != &observed.catalog_id {
                return FenceVerdict::CatalogIdentityChanged {
                    expected: expected_id.clone(),
                    observed: observed.catalog_id.clone(),
                };
            }
        }
        FenceVerdict::Compatible
    }

    pub fn pin_catalog_id(&mut self, catalog_id: String) {
        if self.initial_catalog_id.is_none() {
            self.initial_catalog_id = Some(catalog_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fence_detects_version_and_identity_drift() {
        let mut fence = SchemaFenceState::default();
        let ok = ObservedCatalogMeta {
            user_version: CATALOG_SCHEMA_VERSION,
            meta_schema_version: CATALOG_SCHEMA_VERSION,
            catalog_id: "cat-1".to_string(),
        };
        assert_eq!(fence.evaluate(&ok), FenceVerdict::Compatible);
        fence.pin_catalog_id("cat-1".to_string());
        assert_eq!(fence.evaluate(&ok), FenceVerdict::Compatible);

        let drifted_version = ObservedCatalogMeta {
            user_version: CATALOG_SCHEMA_VERSION + 1,
            ..ok.clone()
        };
        assert!(matches!(
            fence.evaluate(&drifted_version),
            FenceVerdict::SchemaMismatch { .. }
        ));

        let rotated_catalog = ObservedCatalogMeta {
            catalog_id: "cat-2".to_string(),
            ..ok
        };
        assert_eq!(
            fence.evaluate(&rotated_catalog),
            FenceVerdict::CatalogIdentityChanged {
                expected: "cat-1".to_string(),
                observed: "cat-2".to_string(),
            }
        );
    }
}
