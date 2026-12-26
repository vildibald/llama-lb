//! Finds another reasoning effort when a model rejects the requested one.

use std::{
    collections::HashMap,
    iter::once,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use reqwest::StatusCode;
use serde_json::{Map, Value, json};

/// From the least to the most effort.
pub const LEVELS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// An object in the body, if any, and the field in it.
type Field = (Option<&'static str>, &'static str);

/// Where Anthropic clients put the effort.
const ANTHROPIC: Field = (Some("output_config"), "effort");
const THINKING: &str = "thinking";

/// Where clients put the effort.
const FIELDS: [Field; 4] = [
    (None, "reasoning_effort"),
    (Some("reasoning"), "effort"),
    ANTHROPIC,
    (Some("chat_template_kwargs"), "reasoning_effort"),
];

/// How long a refusal is remembered. An engine can be restarted with another model.
const MEMORY: Duration = Duration::from_hours(1);

/// Something to ask the model for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Step {
    Level(&'static str),
    /// The Anthropic API has no effort `none`, but a switch for thinking.
    ThinkingOff,
}

impl Step {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Level(level) => level,
            Self::ThinkingOff => LEVELS[0],
        }
    }
}

/// The effort a client asked for.
#[derive(Debug, PartialEq, Eq)]
pub struct Effort {
    /// Every field with a level. Some clients set two, and they have to agree.
    fields: Vec<Field>,
    /// Index in `LEVELS`, of the first field.
    level: usize,
    /// The parts of the body that a step can change, as the client sent them.
    original: Vec<(&'static str, Option<Value>)>,
}

impl Effort {
    /// `None` without an effort, or with one that is no known level.
    pub fn of(body: &Map<String, Value>) -> Option<Self> {
        let found: Vec<_> = FIELDS
            .into_iter()
            .filter_map(|field| Some((field, level(body, field)?)))
            .collect();
        let &(_, level) = found.first()?;
        let fields: Vec<_> = found.into_iter().map(|(field, _)| field).collect();
        let original = fields
            .iter()
            .map(|&(parent, name)| parent.unwrap_or(name))
            .chain([THINKING])
            .map(|key| (key, body.get(key).cloned()))
            .collect();
        Some(Self {
            fields,
            level,
            original,
        })
    }

    pub const fn requested(&self) -> Step {
        Step::Level(LEVELS[self.level])
    }

    /// What to try: the requested level, the higher ones, nearest first, and then the lower ones.
    fn steps(&self) -> impl Iterator<Item = Step> {
        let is_anthropic = self.fields.contains(&ANTHROPIC);
        let off = (is_anthropic && self.level == 0).then_some(Step::ThinkingOff);
        let higher = LEVELS.into_iter().skip(self.level + 1);
        let lower = LEVELS.into_iter().take(self.level).rev();
        let others = higher.chain(lower).map(move |level| {
            if is_anthropic && level == LEVELS[0] {
                Step::ThinkingOff
            } else {
                Step::Level(level)
            }
        });
        once(self.requested()).chain(off).chain(others)
    }

    pub fn apply(&self, body: &mut Map<String, Value>, step: Step) {
        self.restore(body);
        if step == self.requested() {
            return;
        }
        for &(parent, name) in &self.fields {
            let object = match parent {
                Some(parent) => body.get_mut(parent).and_then(Value::as_object_mut),
                None => Some(&mut *body),
            };
            let Some(object) = object else { continue };
            match step {
                Step::Level(level) => object.insert(name.to_owned(), level.into()),
                // Engines refuse an effort next to disabled thinking.
                Step::ThinkingOff => object.remove(name),
            };
        }
        if step == Step::ThinkingOff {
            body.insert(THINKING.to_owned(), json!({"type": "disabled"}));
        }
    }

    /// Makes the body what the client sent.
    pub fn restore(&self, body: &mut Map<String, Value>) {
        for (key, value) in &self.original {
            match value {
                Some(value) => body.insert((*key).to_owned(), value.clone()),
                None => body.remove(*key),
            };
        }
    }
}

/// The index in `LEVELS` of what a field has.
fn level(body: &Map<String, Value>, (parent, name): Field) -> Option<usize> {
    let object = match parent {
        Some(parent) => body.get(parent)?.as_object()?,
        None => body,
    };
    let requested = object.get(name)?.as_str()?;
    LEVELS.iter().position(|&level| level == requested)
}

/// Whether a status can mean that the effort was rejected; the body then has to be looked at.
pub const fn may_be_rejection(status: StatusCode) -> bool {
    matches!(status.as_u16(), 400 | 422)
}

/// Whether an error is about the effort. OpenAI errors name the field in `param`, Anthropic errors
/// only in the message.
pub fn is_rejection(error: &[u8], step: Step) -> bool {
    let Ok(body) = serde_json::from_slice::<Value>(error) else {
        return false;
    };
    ["param", "message"].into_iter().any(|name| {
        body["error"][name].as_str().is_some_and(|text| {
            text.contains("effort") || (step == Step::ThinkingOff && text.contains(THINKING))
        })
    })
}

#[derive(PartialEq, Eq, Hash)]
struct Refusal {
    url: String,
    model: String,
    /// All of them, because an engine can refuse a level in one field and take it in another.
    fields: Vec<Field>,
    step: Step,
}

impl Refusal {
    fn new((url, model): (&str, &str), effort: &Effort, step: Step) -> Self {
        Self {
            url: url.to_owned(),
            model: model.to_owned(),
            fields: effort.fields.clone(),
            step,
        }
    }
}

/// What the models refused lately, so that they are not asked for it every time.
#[derive(Default)]
pub struct Refusals(Mutex<HashMap<Refusal, Instant>>);

impl Refusals {
    /// The steps in the order to try them. Refused ones come last instead of never, because the
    /// engine may have changed.
    pub fn order(&self, target: (&str, &str), effort: &Effort, now: Instant) -> Vec<Step> {
        let refusals = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut steps, refused): (Vec<_>, Vec<_>) = effort.steps().partition(|&step| {
            refusals
                .get(&Refusal::new(target, effort, step))
                .is_none_or(|&at| now.saturating_duration_since(at) >= MEMORY)
        });
        steps.extend(refused);
        steps
    }

    /// Remembers what was refused before a step was accepted.
    pub fn learn(
        &self,
        target: (&str, &str),
        effort: &Effort,
        refused: &[Step],
        accepted: Step,
        now: Instant,
    ) {
        let mut refusals = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        refusals.remove(&Refusal::new(target, effort, accepted));
        for &step in refused {
            refusals.insert(Refusal::new(target, effort, step), now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: (&str, &str) = ("http://a/v1/messages", "model-a");

    fn body(value: Value) -> Map<String, Value> {
        serde_json::from_value(value).unwrap()
    }

    fn openai(level: &str) -> Effort {
        Effort::of(&body(json!({"reasoning_effort": level}))).unwrap()
    }

    fn anthropic(level: &str) -> Effort {
        Effort::of(&body(json!({"output_config": {"effort": level}}))).unwrap()
    }

    fn names(steps: impl IntoIterator<Item = Step>) -> Vec<&'static str> {
        steps
            .into_iter()
            .map(|step| match step {
                Step::Level(level) => level,
                Step::ThinkingOff => "off",
            })
            .collect()
    }

    #[test]
    fn goes_up_first_and_then_down() {
        for (effort, expected) in [
            (
                openai("medium"),
                ["medium", "high", "xhigh", "max", "low", "minimal", "none"].as_slice(),
            ),
            (
                openai("max"),
                &["max", "xhigh", "high", "medium", "low", "minimal", "none"],
            ),
            (
                anthropic("max"),
                &["max", "xhigh", "high", "medium", "low", "minimal", "off"],
            ),
            (
                anthropic("none"),
                &[
                    "none", "off", "minimal", "low", "medium", "high", "xhigh", "max",
                ],
            ),
        ] {
            assert_eq!(names(effort.steps()), expected);
        }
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
            let effort = Effort::of(&changed).unwrap();
            effort.apply(&mut changed, Step::Level("max"));
            let expected = original.to_string().replace("low", "max");
            assert_eq!(Value::Object(changed.clone()).to_string(), expected);
            effort.restore(&mut changed);
            assert_eq!(Value::Object(changed), original);
        }
    }

    #[test]
    fn changes_all_fields_together() {
        let original = json!({
            "reasoning_effort": "medium",
            "chat_template_kwargs": {"reasoning_effort": "medium", "x": 1},
        });
        let mut changed = body(original.clone());
        let effort = Effort::of(&changed).unwrap();
        effort.apply(&mut changed, Step::Level("high"));
        let expected = original.to_string().replace("medium", "high");
        assert_eq!(Value::Object(changed.clone()).to_string(), expected);
        effort.restore(&mut changed);
        assert_eq!(Value::Object(changed), original);

        // The first try is what the client sent, even if its fields differ.
        let original = body(json!({"reasoning_effort": "low", "reasoning": {"effort": "max"}}));
        let mut changed = original.clone();
        let effort = Effort::of(&changed).unwrap();
        effort.apply(&mut changed, effort.requested());
        assert_eq!(changed, original);
    }

    #[test]
    fn turning_thinking_off_replaces_the_effort_and_can_be_undone() {
        for original in [
            json!({"output_config": {"effort": "none", "format": {}}}),
            json!({"output_config": {"effort": "none", "format": {}}, "thinking": {"type": "adaptive"}}),
        ] {
            let mut changed = body(original.clone());
            let effort = Effort::of(&changed).unwrap();
            effort.apply(&mut changed, Step::ThinkingOff);
            let off = json!({"output_config": {"format": {}}, "thinking": {"type": "disabled"}});
            assert_eq!(Value::Object(changed.clone()), off);

            // The next step starts from the client's body, not from this one.
            effort.apply(&mut changed, Step::Level("low"));
            assert_eq!(changed["output_config"]["effort"], "low");
            assert_eq!(changed.get("thinking"), original.get("thinking"));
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
            assert_eq!(Effort::of(&body(other.clone())), None, "{other}");
        }
    }

    #[test]
    fn recognizes_the_errors_of_both_formats() {
        let error = |message: &str, param: Value| {
            json!({"error": {"message": message, "param": param}}).to_string()
        };
        let (level, off) = (Step::Level("max"), Step::ThinkingOff);
        for (error, step, expected) in [
            (error("unsupported", "reasoning_effort".into()), level, true),
            (
                error("output_config.effort: must be …", Value::Null),
                level,
                true,
            ),
            (error("too many tokens", Value::Null), level, false),
            (error("too many tokens", Value::Null), off, false),
            // Only about the step when the step is about thinking.
            (error("thinking: always on", Value::Null), off, true),
            (error("thinking: budget too low", Value::Null), level, false),
            ("effort".to_owned(), level, false),
        ] {
            assert_eq!(is_rejection(error.as_bytes(), step), expected, "{error}");
        }
    }

    #[test]
    fn refused_steps_come_last_until_they_are_forgotten() {
        let refusals = Refusals::default();
        let effort = openai("medium");
        let now = Instant::now();
        let order = |target, effort: &Effort, now| names(refusals.order(target, effort, now));
        let refused = [Step::Level("medium"), Step::Level("high")];
        refusals.learn(TARGET, &effort, &refused, Step::Level("xhigh"), now);
        let learned = ["xhigh", "max", "low", "minimal", "none", "medium", "high"];
        assert_eq!(order(TARGET, &effort, now), learned);
        // It also helps requests for another level.
        assert_eq!(order(TARGET, &openai("high"), now)[0], "xhigh");

        // Other models, endpoints and fields have not refused anything.
        for target in [(TARGET.0, "model-b"), ("http://b", TARGET.1)] {
            assert_eq!(order(target, &effort, now)[0], "medium");
        }
        assert_eq!(order(TARGET, &anthropic("medium"), now)[0], "medium");
        let both = json!({
            "reasoning_effort": "medium",
            "chat_template_kwargs": {"reasoning_effort": "medium"},
        });
        let both = Effort::of(&body(both)).unwrap();
        assert_eq!(order(TARGET, &both, now)[0], "medium");

        assert_eq!(order(TARGET, &effort, now + MEMORY)[0], "medium");
        refusals.learn(TARGET, &effort, &[], Step::Level("medium"), now);
        assert_eq!(order(TARGET, &effort, now)[0], "medium");
    }
}
