//! Configuration: the YAML file, its model and validation, and the stored changes on top.

mod merge;
mod model;
mod secret;
mod validate;
mod yaml;

#[cfg(test)]
pub use merge::Origins;
pub use merge::{Entity, Merged, Origin, merge, secret_owner};
pub use model::*;
pub use secret::Secret;
pub use yaml::load;

#[cfg(test)]
pub mod testing {
    /// Model A on a1 (4 slots) and a2 (2 slots), model B on b1 (4 slots).
    pub fn config() -> super::Config {
        super::yaml::parse(include_str!("../../tests/fixtures/config.yaml"), |_| None).unwrap()
    }
}
