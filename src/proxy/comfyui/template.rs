//! Workflows of `ComfyUI` with placeholders, which requests in the format of `OpenAI` fill.
//!
//! A placeholder looks like `{{seed}}`, or `{{steps=20}}` with a default. A text that is nothing else
//! becomes a value of the right type, and inside of a longer text it is replaced with text.
//! A file with an empty default, `{{image_2=}}`, is optional: without it, its node disappears.
//! Without a mask, the sampler gets what would have been masked.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use crate::config::Purpose;

/// A workflow in the API format of `ComfyUI`: nodes by their ids.
pub type Graph = Map<String, Value>;

/// Values that are there even when the client names none and the placeholder has no default.
const AUTOMATIC: [&str; 5] = ["prompt", "negative_prompt", "seed", "n", "model"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placeholder<'a> {
    pub name: &'a str,
    pub default: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
enum Piece<'a> {
    Text(&'a str),
    Placeholder(Placeholder<'a>),
}

/// Whether a placeholder of this name stands for a file, in any kind of workflow.
pub fn is_file(name: &str) -> bool {
    is_file_of(Purpose::Edits, name) || is_file_of(Purpose::Videos, name)
}

/// Whether a placeholder of this name stands for a picture to edit or to use as a reference.
pub fn is_reference(name: &str) -> bool {
    let number = name.strip_prefix("image_").map(str::parse::<u32>);
    name == "image" || matches!(number, Some(Ok(2..)))
}

fn is_file_of(purpose: Purpose, name: &str) -> bool {
    match purpose {
        Purpose::Generations => false,
        Purpose::Edits => name == "mask" || is_reference(name),
        Purpose::Videos => matches!(name, "first_frame" | "last_frame"),
    }
}

/// Takes a text apart. The error is the part that is not a placeholder.
fn split(text: &str) -> Result<Vec<Piece<'_>>, &str> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("{{") {
        let (inside, after) = after.split_once("}}").ok_or(rest)?;
        let (name, default) = match inside.split_once('=') {
            Some((name, default)) => (name, Some(default)),
            None => (inside, None),
        };
        let is_name = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
        if name.is_empty() || !name.bytes().all(is_name) {
            return Err(inside);
        }
        if !before.is_empty() {
            pieces.push(Piece::Text(before));
        }
        pieces.push(Piece::Placeholder(Placeholder { name, default }));
        rest = after;
    }
    if !rest.is_empty() {
        pieces.push(Piece::Text(rest));
    }
    Ok(pieces)
}

/// Calls `f` with every text in the inputs of the nodes.
fn texts<'a>(graph: &'a Graph, f: &mut impl FnMut(&'a str)) {
    fn walk<'a>(value: &'a Value, f: &mut impl FnMut(&'a str)) {
        match value {
            Value::String(text) => f(text),
            Value::Array(items) => items.iter().for_each(|item| walk(item, f)),
            Value::Object(fields) => fields.values().for_each(|field| walk(field, f)),
            _ => {}
        }
    }
    for node in graph.values() {
        walk(&node["inputs"], f);
    }
}

/// All placeholders, in the order of the workflow.
pub fn placeholders(graph: &Graph) -> Vec<Placeholder<'_>> {
    let mut found = Vec::new();
    texts(graph, &mut |text| {
        for piece in split(text).unwrap_or_default() {
            if let Piece::Placeholder(placeholder) = piece {
                found.push(placeholder);
            }
        }
    });
    found
}

/// Everything that is wrong with a workflow, for the operator.
pub fn problems(purpose: Purpose, graph: &Graph) -> Vec<String> {
    let is_node = |node: &Value| node["class_type"].is_string() && node["inputs"].is_object();
    if graph.is_empty() || !graph.values().all(is_node) {
        return vec!["not in the API format, use \"Export (API)\" in ComfyUI".to_owned()];
    }
    let mut problems = Vec::new();
    texts(graph, &mut |text| {
        if let Err(part) = split(text) {
            problems.push(format!("{part:?} is not a placeholder"));
        }
    });
    let placeholders = placeholders(graph);
    let has = |name: &str| placeholders.iter().any(|p| p.name == name);
    for Placeholder { name, default } in &placeholders {
        let problem = if is_file_of(purpose, name) {
            continue;
        } else if is_file(name) {
            format!("{{{{{name}}}}} does not belong into this workflow")
        } else if default.is_none() && !AUTOMATIC.contains(name) {
            format!("{{{{{name}}}}} needs a default, such as {{{{{name}=1}}}}")
        } else {
            continue;
        };
        if !problems.contains(&problem) {
            problems.push(problem);
        }
    }
    if has("frames") && !has("fps") {
        problems.push("{{frames}} needs a placeholder {{fps=…}}".to_owned());
    }
    if purpose == Purpose::Edits && !has("image") {
        problems.push("{{image}} is missing".to_owned());
    }
    problems
}

/// A number or a truth value as such, and everything else as a text.
pub fn typed(text: &str) -> Value {
    match serde_json::from_str(text) {
        Ok(value @ (Value::Number(_) | Value::Bool(_))) => value,
        _ => text.into(),
    }
}

/// Puts the values in. The error is the name of the first one that is missing.
///
/// What comes from the values is not searched for placeholders again.
pub fn fill(graph: &Graph, values: &HashMap<String, Value>) -> Result<Graph, String> {
    let mut filled = graph.clone();
    remove_without_file(&mut filled, values);
    for node in filled.values_mut() {
        fill_value(&mut node["inputs"], values)?;
    }
    Ok(filled)
}

/// Removes the nodes of optional files that are not there, and the links to them. A node that has no
/// other link, such as one that scales the picture, disappears too. `SetLatentNoiseMask` needs a mask,
/// so it is skipped without one.
fn remove_without_file(graph: &mut Graph, values: &HashMap<String, Value>) {
    let is_absent = |input: &Value| {
        let pieces = input.as_str().and_then(|text| split(text).ok());
        matches!(
            pieces.as_deref(),
            Some([Piece::Placeholder(Placeholder { name, default: Some("") })])
                if is_file(name) && !values.contains_key(*name)
        )
    };
    let inputs = |node: &Value| node["inputs"].as_object().cloned().unwrap_or_default();
    let mut removed: HashSet<String> = graph
        .iter()
        .filter(|(_, node)| inputs(node).values().any(is_absent))
        .map(|(id, _)| id.clone())
        .collect();
    while !removed.is_empty() {
        graph.retain(|id, _| !removed.contains(id));
        let mut next = HashSet::new();
        let mut skipped = Vec::new();
        for (id, node) in graph.iter_mut() {
            let is_masking = node["class_type"] == "SetLatentNoiseMask";
            let Some(inputs) = node["inputs"].as_object_mut() else {
                continue;
            };
            let before = inputs.len();
            inputs.retain(|_, input| link(input).is_none_or(|to| !removed.contains(to)));
            if inputs.len() == before {
                continue;
            }
            let samples = inputs.get("samples").filter(|input| link(input).is_some());
            if let Some(samples) = samples.filter(|_| is_masking) {
                skipped.push((id.clone(), samples.clone()));
            } else if !inputs.values().any(|input| link(input).is_some()) {
                next.insert(id.clone());
            }
        }
        for (id, samples) in skipped {
            graph.remove(&id);
            let inputs = graph
                .values_mut()
                .filter_map(|n| n["inputs"].as_object_mut());
            for input in inputs.flat_map(Map::values_mut) {
                if link(input) == Some(&id) {
                    *input = samples.clone();
                }
            }
        }
        removed = next;
    }
}

/// The node whose output an input takes.
fn link(input: &Value) -> Option<&str> {
    match input.as_array()?.as_slice() {
        [Value::String(id), Value::Number(_)] => Some(id),
        _ => None,
    }
}

fn fill_value(value: &mut Value, values: &HashMap<String, Value>) -> Result<(), String> {
    match value {
        Value::String(text) => {
            let new = fill_text(text, values)?;
            *value = new;
        }
        Value::Array(items) => {
            for item in items {
                fill_value(item, values)?;
            }
        }
        Value::Object(fields) => {
            for field in fields.values_mut() {
                fill_value(field, values)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn fill_text(text: &str, values: &HashMap<String, Value>) -> Result<Value, String> {
    let value_of = |placeholder: &Placeholder<'_>| {
        let given = values.get(placeholder.name).cloned();
        given
            .or_else(|| placeholder.default.map(typed))
            .ok_or_else(|| placeholder.name.to_owned())
    };
    // The configuration was checked, so this is only a precaution.
    let pieces = split(text).unwrap_or_else(|_| vec![Piece::Text(text)]);
    if let [Piece::Placeholder(placeholder)] = pieces.as_slice() {
        return value_of(placeholder);
    }
    let mut filled = String::new();
    for piece in &pieces {
        match piece {
            Piece::Text(text) => filled.push_str(text),
            Piece::Placeholder(placeholder) => match value_of(placeholder)? {
                Value::String(text) => filled.push_str(&text),
                other => filled.push_str(&other.to_string()),
            },
        }
    }
    Ok(filled.into())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn graph(inputs: &Value) -> Graph {
        let graph = json!({"1": {"class_type": "Node", "inputs": inputs}});
        graph.as_object().unwrap().clone()
    }

    fn filled(inputs: &Value, values: &Value) -> Result<Value, String> {
        let values = values.as_object().unwrap().clone().into_iter().collect();
        fill(&graph(inputs), &values).map(|mut graph| graph["1"]["inputs"].take())
    }

    #[test]
    fn values_keep_their_type_and_defaults_get_one() {
        let inputs = json!({
            "seed": "{{seed}}", "steps": "{{steps=20}}", "cfg": "{{cfg=1.5}}", "on": "{{on=true}}",
            "name": "{{name=euler}}", "empty": "{{empty=}}", "link": ["4", 0], "fixed": 3,
            "list": ["{{seed}}"],
        });
        assert_eq!(
            filled(&inputs, &json!({"seed": 7})).unwrap(),
            json!({
                "seed": 7, "steps": 20, "cfg": 1.5, "on": true, "name": "euler", "empty": "",
                "link": ["4", 0], "fixed": 3, "list": [7],
            })
        );
        let given = json!({"seed": 7, "steps": 4});
        assert_eq!(filled(&inputs, &given).unwrap()["steps"], 4);
        assert_eq!(filled(&inputs, &json!({})), Err("seed".to_owned()));
    }

    #[test]
    fn placeholders_inside_of_a_text_become_text_once() {
        let inputs = json!({"text": "a photo of {{prompt}}, {{steps=20}} steps {x}"});
        let values = json!({"prompt": "{{seed}} \"größer\""});
        assert_eq!(
            filled(&inputs, &values).unwrap()["text"],
            "a photo of {{seed}} \"größer\", 20 steps {x}"
        );
    }

    #[test]
    fn nodes_of_missing_optional_files_disappear() {
        let node = |inputs: Value| json!({"class_type": "Node", "inputs": inputs});
        let graph = json!({
            "1": node(json!({"image": "{{image}}"})),
            "2": node(json!({"image": "{{image_2=}}"})),
            "3": node(json!({"image": ["2", 0], "megapixels": 1})),
            "4": node(json!({"image": "{{image_3=}}"})),
            "5": node(json!({
                "clip": ["9", 0], "text": "{{style=}}",
                "images.image_1": ["1", 0], "images.image_2": ["3", 0], "images.image_3": ["4", 0],
            })),
        });
        let fill = |values: Value| {
            let values = values.as_object().unwrap().clone().into_iter().collect();
            Value::from(fill(graph.as_object().unwrap(), &values).unwrap())
        };
        assert_eq!(
            fill(json!({"image": "a.png"})),
            json!({
                "1": node(json!({"image": "a.png"})),
                "5": node(json!({
                    "clip": ["9", 0], "text": "", "images.image_1": ["1", 0],
                })),
            })
        );
        let two = fill(json!({"image": "a.png", "image_2": "b.png"}));
        assert_eq!(two["2"]["inputs"]["image"], "b.png");
        assert_eq!(two["5"]["inputs"]["images.image_2"], json!(["3", 0]));
        assert!(two.get("4").is_none());
        assert!(two["5"]["inputs"].get("images.image_3").is_none());
    }

    #[test]
    fn without_a_mask_nothing_is_masked() {
        let node = |kind: &str, inputs: Value| json!({"class_type": kind, "inputs": inputs});
        let sampler = |latent: &str| node("KSampler", json!({"latent_image": [latent, 0]}));
        let graph = json!({
            "1": node("LoadImage", json!({"image": "{{image}}"})),
            "2": node("VAEEncode", json!({"pixels": ["1", 0]})),
            "3": node("LoadImageMask", json!({"image": "{{mask=}}", "channel": "alpha"})),
            "4": node("GrowMask", json!({"mask": ["3", 0], "expand": 8})),
            "5": node("SetLatentNoiseMask", json!({"samples": ["2", 0], "mask": ["4", 0]})),
            "6": sampler("5"),
        });
        let fill = |values: Value| {
            let values = values.as_object().unwrap().clone().into_iter().collect();
            Value::from(fill(graph.as_object().unwrap(), &values).unwrap())
        };
        assert_eq!(
            fill(json!({"image": "a.png"})),
            json!({
                "1": node("LoadImage", json!({"image": "a.png"})),
                "2": node("VAEEncode", json!({"pixels": ["1", 0]})),
                "6": sampler("2"),
            })
        );
        let masked = fill(json!({"image": "a.png", "mask": "m.png"}));
        assert_eq!(masked["3"]["inputs"]["image"], "m.png");
        assert_eq!(masked["6"], sampler("5"));
    }

    #[test]
    fn mistakes_are_named() {
        use Purpose::{Edits, Generations, Videos};
        for (purpose, inputs, expected) in [
            (
                Generations,
                json!({"a": "{{prompt}} {{seed}} {{n}} {{model}}"}),
                "",
            ),
            (
                Generations,
                json!({"a": "{{steps}}"}),
                "{{steps}} needs a default",
            ),
            (
                Generations,
                json!({"a": "{{image}}"}),
                "{{image}} does not belong",
            ),
            (
                Generations,
                json!({"a": "{{Two words}}"}),
                "\"Two words\" is not",
            ),
            (Generations, json!({"a": "{{prompt"}), "\"{{prompt\" is not"),
            (
                Edits,
                json!({"a": "{{image_2}} {{mask}}"}),
                "{{image}} is missing",
            ),
            (Edits, json!({"a": "{{image}} {{image_2}}"}), ""),
            (
                Edits,
                json!({"a": "{{image}} {{image_1}}"}),
                "{{image_1}} needs a default",
            ),
            (
                Videos,
                json!({"a": "{{frames=9}}"}),
                "{{frames}} needs a placeholder",
            ),
            (
                Videos,
                json!({"a": "{{frames=9}} {{fps=8}} {{first_frame}}"}),
                "",
            ),
        ] {
            let problems = problems(purpose, &graph(&inputs));
            assert_eq!(
                problems.len(),
                usize::from(!expected.is_empty()),
                "{problems:?}"
            );
            assert!(problems.concat().contains(expected), "{problems:?}");
        }
        // What ComfyUI saves without "Export (API)".
        let other = json!({"nodes": [], "links": []});
        for graph in [&Graph::new(), other.as_object().unwrap()] {
            assert!(problems(Generations, graph)[0].contains("Export (API)"));
        }
    }
}
