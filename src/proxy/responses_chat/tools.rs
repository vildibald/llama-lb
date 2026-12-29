//! Tools: chats only know functions, so the others become some and are recognised in the answer.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::request::{Result, text, unsupported};

/// The one argument of the function that stands for a custom tool.
const INPUT: &str = "input";

/// What the client calls a function of the chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    pub namespace: Option<String>,
    pub name: String,
    /// Whether it takes any text instead of arguments.
    pub is_custom: bool,
}

/// The name in the chat, which has no namespaces.
pub fn chat_name(namespace: Option<&str>, name: &str) -> String {
    namespace.map_or_else(
        || name.to_owned(),
        |namespace| format!("{namespace}__{name}"),
    )
}

/// The arguments with which the chat calls a custom tool.
pub fn arguments(input: &str) -> String {
    json!({ INPUT: input }).to_string()
}

/// The text for a custom tool. Models that ignore the schema may have written it as it is.
pub fn input(arguments: &str) -> String {
    let parsed = serde_json::from_str::<Value>(arguments).ok();
    let input = parsed.as_ref().and_then(|parsed| parsed[INPUT].as_str());
    input.unwrap_or(arguments).to_owned()
}

/// The functions for the tools of a request, and what they stand for by their name in the chat.
pub fn functions(tools: &[Value]) -> Result<(Vec<Value>, HashMap<String, Tool>)> {
    let mut found = Found::default();
    for (i, tool) in tools.iter().enumerate() {
        let at = format!("tools[{i}]");
        if tool["type"] == "namespace" {
            let namespace = text(tool, "name", &at)?;
            let Some(tools) = tool["tools"].as_array() else {
                return unsupported(format!("`{at}.tools` must be an array"));
            };
            for (i, tool) in tools.iter().enumerate() {
                found.add(tool, Some(namespace), &format!("{at}.tools[{i}]"))?;
            }
        } else {
            found.add(tool, None, &at)?;
        }
    }
    Ok((found.functions, found.tools))
}

#[derive(Default)]
struct Found {
    functions: Vec<Value>,
    tools: HashMap<String, Tool>,
}

impl Found {
    fn add(&mut self, tool: &Value, namespace: Option<&str>, at: &str) -> Result<()> {
        let is_custom = match tool["type"].as_str() {
            Some("function") => false,
            Some("custom") => true,
            _ => {
                return unsupported(format!(
                    "`{at}`: tools of type {} are not supported",
                    tool["type"]
                ));
            }
        };
        let name = text(tool, "name", at)?;
        let chat_name = chat_name(namespace, name);
        let mut function = Map::new();
        function.insert("name".to_owned(), chat_name.clone().into());
        if is_custom {
            function.insert("description".to_owned(), description(tool, at)?.into());
            let parameters = json!({
                "type": "object",
                "properties": {INPUT: {"type": "string"}},
                "required": [INPUT],
                "additionalProperties": false,
            });
            function.insert("parameters".to_owned(), parameters);
        } else {
            for name in ["description", "parameters", "strict"] {
                if let Some(value) = tool.get(name).filter(|value| !value.is_null()) {
                    function.insert(name.to_owned(), value.clone());
                }
            }
        }
        let tool = Tool {
            namespace: namespace.map(str::to_owned),
            name: name.to_owned(),
            is_custom,
        };
        if self.tools.insert(chat_name, tool).is_some() {
            return unsupported(format!("`{at}.name`: there are two tools named {name:?}"));
        }
        self.functions
            .push(json!({"type": "function", "function": function}));
        Ok(())
    }
}

/// Tells the model about the grammar of a custom tool. Nothing enforces it.
fn description(tool: &Value, at: &str) -> Result<String> {
    let mut description = tool["description"].as_str().unwrap_or_default().to_owned();
    let format = &tool["format"];
    match format["type"].as_str() {
        Some("grammar") => {
            let at = format!("{at}.format");
            let (syntax, definition) = (
                text(format, "syntax", &at)?,
                text(format, "definition", &at)?,
            );
            if !description.is_empty() {
                description.push_str("\n\n");
            }
            description.push_str("The input must match this ");
            description.push_str(syntax);
            description.push_str(" grammar:\n");
            description.push_str(definition);
        }
        Some("text") => {}
        None if format.is_null() => {}
        _ => return unsupported(format!("`{at}.format.type` must be text or grammar")),
    }
    Ok(description)
}
