//! Configuration: the YAML file, its model and validation, and the stored changes on top.

mod merge;
mod model;
mod secret;
mod validate;
mod yaml;

pub use merge::{Merged, Origin, merge, secret_owner};
pub use model::*;
pub use secret::Secret;
pub use yaml::load;
