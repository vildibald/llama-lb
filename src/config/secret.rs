use std::fmt;

use serde::{Deserialize, Serialize, Serializer};

/// A credential. `Debug` and `Serialize` show at most its last 4 characters, so it cannot end up
/// in logs, `config check` or an API response.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    #[cfg(test)]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn masked(&self) -> String {
        let chars: Vec<char> = self.0.chars().collect();
        // Four characters of a short secret would be a large part of it.
        if chars.len() < 16 {
            return "****".to_owned();
        }
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("****{tail}")
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.masked())
    }
}

impl Serialize for Secret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.masked())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_only_the_tail_of_a_long_secret() {
        let long = Secret::new("sk-or-v1-0123456789abcdef");
        assert_eq!(format!("{long:?}"), "****cdef");
        assert_eq!(serde_json::to_string(&long).unwrap(), "\"****cdef\"");
        assert_eq!(long.expose(), "sk-or-v1-0123456789abcdef");
    }

    #[test]
    fn hides_a_short_secret_completely() {
        assert_eq!(Secret::new("hunter2").masked(), "****");
    }
}
