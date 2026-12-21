//! Finds another reasoning effort when a model rejects the requested one.

use reqwest::StatusCode;
use serde_json::{Map, Value};

/// From the least to the most effort.
const LEVELS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Where clients put the effort: an object in the body, if any, and the field.
const FIELDS: [(Option<&str>, &str); 4] = [
    (None, "reasoning_effort"),
    (Some("reasoning"), "effort"),
    (Some("output_config"), "effort"),
    (Some("chat_template_kwargs"), "reasoning_effort"),
];

/// The effort a client asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Effort {
    field: (Option<&'static str>, &'static str),
    /// Index in `LEVELS`.
    level: usize,
}

impl Effort {
    /// `None` without an effort, or with one that is no known level.
    pub fn requested(body: &Map<String, Value>) -> Option<Self> {
        FIELDS.into_iter().find_map(|field| {
            let (parent, name) = field;
            let object = match parent {
                Some(parent) => body.get(parent)?.as_object()?,
                None => body,
            };
            let requested = object.get(name)?.as_str()?;
            let level = LEVELS.iter().position(|&level| level == requested)?;
            Some(Self { field, level })
        })
    }

    /// The levels to try instead: the higher ones, nearest first, and then the lower ones.
    pub fn alternatives(self) -> impl Iterator<Item = &'static str> {
        let higher = LEVELS.into_iter().skip(self.level + 1);
        let lower = LEVELS.into_iter().take(self.level).rev();
        higher.chain(lower)
    }

    pub fn set(self, body: &mut Map<String, Value>, level: &str) {
        let (parent, name) = self.field;
        let object = match parent {
            Some(parent) => body.get_mut(parent).and_then(Value::as_object_mut),
            None => Some(body),
        };
        if let Some(object) = object {
            object.insert(name.to_owned(), level.into());
        }
    }

    /// Puts the client's level back.
    pub fn restore(self, body: &mut Map<String, Value>) {
        self.set(body, LEVELS[self.level]);
    }
}

/// Whether a status can mean that the effort was rejected; the body then has to be looked at.
pub const fn may_be_rejection(status: StatusCode) -> bool {
    matches!(status.as_u16(), 400 | 422)
}

/// Whether an error is about the effort. OpenAI errors name the field in `param`, Anthropic errors
/// only in the message.
pub fn is_rejection(error: &[u8]) -> bool {
    let Ok(body) = serde_json::from_slice::<Value>(error) else {
        return false;
    };
    ["param", "message"].into_iter().any(|name| {
        body["error"][name]
            .as_str()
            .is_some_and(|text| text.contains("effort"))
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn body(value: Value) -> Map<String, Value> {
        serde_json::from_value(value).unwrap()
    }

    fn alternatives(level: &str) -> Vec<&'static str> {
        let effort = Effort::requested(&body(json!({"reasoning_effort": level})));
        effort.unwrap().alternatives().collect()
    }

    #[test]
    fn goes_up_first_and_then_down() {
        assert_eq!(
            alternatives("medium"),
            ["high", "xhigh", "max", "low", "minimal", "none"]
        );
        assert_eq!(
            alternatives("max"),
            ["xhigh", "high", "medium", "low", "minimal", "none"]
        );
        assert_eq!(alternatives("none")[0], "minimal");
    }

    #[test]
    fn finds_and_changes_the_field_of_every_format() {
        for original in [
            json!({"reasoning_effort": "low"}),
            json!({"reasoning": {"effort": "low", "summary": "auto"}}),
            json!({"output_config": {"effort": "low", "format": {}}}),
            json!({"chat_template_kwargs": {"reasoning_effort": "low", "x": 1}}),
        ] {
            let mut changed = body(original.clone());
            let effort = Effort::requested(&changed).unwrap();
            effort.set(&mut changed, "max");
            let expected = original.to_string().replace("low", "max");
            assert_eq!(Value::Object(changed.clone()).to_string(), expected);
            effort.restore(&mut changed);
            assert_eq!(Value::Object(changed), original);
        }
    }

    #[test]
    fn leaves_other_bodies_alone() {
        for other in [
            json!({}),
            json!({"reasoning_effort": null}),
            json!({"reasoning_effort": "extreme"}),
            json!({"reasoning": "low"}),
            json!({"output_config": {}}),
        ] {
            assert_eq!(Effort::requested(&body(other.clone())), None, "{other}");
        }
    }

    #[test]
    fn recognizes_the_errors_of_both_formats() {
        for (error, expected) in [
            (
                json!({"error": {"message": "unsupported", "param": "reasoning_effort"}}),
                true,
            ),
            (
                json!({"type": "error", "error": {"message": "output_config.effort: must be …"}}),
                true,
            ),
            (
                json!({"error": {"message": "too many tokens", "param": null}}),
                false,
            ),
            (json!("effort"), false),
        ] {
            assert_eq!(is_rejection(error.to_string().as_bytes()), expected);
        }
        assert!(!is_rejection(b"effort"));
    }
}
