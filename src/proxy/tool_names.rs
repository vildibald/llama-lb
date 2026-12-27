//! Names the function in the tool messages of a chat.

use std::collections::HashMap;

use serde_json::{Map, Value};

/// Sets the missing `name` of every `tool` message to that of the call it answers.
///
/// Many chat templates search the whole history for it otherwise, once per tool message, and a long
/// conversation then exceeds the engine's limit of template steps. Clients may reuse an ID in a
/// later turn, so the nearest call before the message counts. Malformed messages are left for the
/// engine to report.
pub fn fill_in(body: &mut Map<String, Value>) {
    let Some(Value::Array(messages)) = body.get_mut("messages") else {
        return;
    };
    let mut names: HashMap<&str, &str> = HashMap::new();
    for message in messages {
        let Value::Object(message) = message else {
            continue;
        };
        match message.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                let message: &Map<String, Value> = message;
                let calls = message.get("tool_calls").and_then(Value::as_array);
                names.extend(calls.into_iter().flatten().filter_map(|call| {
                    Some((call["id"].as_str()?, call["function"]["name"].as_str()?))
                }));
            }
            Some("tool") if message.get("name").is_none_or(Value::is_null) => {
                let name = message
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .and_then(|id| names.get(id).copied());
                if let Some(name) = name {
                    message.insert("name".to_owned(), name.into());
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn filled_in(messages: &Value) -> Value {
        let mut body = json!({ "messages": messages });
        fill_in(body.as_object_mut().unwrap());
        body["messages"].take()
    }

    fn calls(calls: &[(&str, &str)]) -> Value {
        let calls: Vec<Value> = calls
            .iter()
            .map(|(id, name)| {
                json!({"id": id, "type": "function", "function": {"name": name, "arguments": "{}"}})
            })
            .collect();
        json!({"role": "assistant", "content": null, "tool_calls": calls})
    }

    #[test]
    fn names_the_function_of_each_call() {
        let messages = filled_in(&json!([
            {"role": "user", "content": "hi"},
            calls(&[("1", "read"), ("2", "write")]),
            {"role": "tool", "tool_call_id": "2", "content": "b"},
            {"role": "tool", "tool_call_id": "1", "content": "a", "name": null},
        ]));
        assert_eq!(
            messages[2],
            json!({"role": "tool", "tool_call_id": "2", "content": "b", "name": "write"})
        );
        assert_eq!(messages[3]["name"], "read");
    }

    #[test]
    fn a_reused_id_means_the_nearest_call_before_it() {
        let result = json!({"role": "tool", "tool_call_id": "1", "content": ""});
        let messages = filled_in(&json!([
            calls(&[("1", "read")]),
            result,
            calls(&[("1", "write")]),
            result,
        ]));
        assert_eq!(messages[1]["name"], "read");
        assert_eq!(messages[3]["name"], "write");
    }

    #[test]
    fn leaves_everything_else_alone() {
        for messages in [
            json!([{"role": "user", "content": "hi"}]),
            // A name of the client, an unknown ID, a call that comes later, and no ID.
            json!([
                calls(&[("1", "read")]),
                {"role": "tool", "tool_call_id": "1", "name": "mine"},
                {"role": "tool", "tool_call_id": "2"},
                {"role": "tool"},
                {"role": "user", "tool_call_id": "1"},
                calls(&[("2", "write")]),
            ]),
            // Malformed.
            json!([
                1,
                {},
                {"role": "assistant", "tool_calls": "x"},
                {"role": "assistant", "tool_calls": [1, {"id": "1"}, {"id": "1", "function": "x"}]},
                {"role": "tool", "tool_call_id": "1"},
                {"role": "tool", "tool_call_id": 1},
            ]),
            json!("hi"),
            json!(null),
        ] {
            assert_eq!(filled_in(&messages), messages);
        }

        let mut body = Map::new();
        fill_in(&mut body);
        assert!(body.is_empty());
    }
}
