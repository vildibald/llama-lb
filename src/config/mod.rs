//! Configuration: the YAML file, its model and validation.

mod model;
mod secret;
mod validate;
mod yaml;

pub use model::*;
pub use secret::Secret;
pub use yaml::load;
