mod lower;
mod plain;
mod values;

#[doc(hidden)]
pub use lower::lower_ts_mir;
pub(crate) use lower::lower_ts_value_mir;
pub(crate) use values::{
    BodyShape, Bytes, ClassShape, INHERITED, ITERATED, NAMES, Role, SPREAD, SPREAD_ARGUMENT,
    ValueMir,
};
