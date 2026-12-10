pub(crate) use crate::internal_core::{StableKeyId, StableKeyInterner};

#[cfg(all(test, feature = "engine"))]
pub(crate) use crate::internal_core::{stable_key_for_test, test_stable_key_interner};
