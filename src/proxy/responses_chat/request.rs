//! Requests: from `/v1/responses` to `/v1/chat/completions`.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::{
    code::{self, PYTHON},
    computer::{self, COMPUTER, Screen},
    file_search::{self, FILE_SEARCH},
    images::{self, Gallery, IMAGE_GENERATION},
    mcp::{self, History, McpCall},
    tools::{self, Functions, Hosted, Tool, ToolKind},
};
use crate::proxy::tool_names;

/// What a chat has no counterpart for, or a mistake of the client.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Unsupported(String);

pub(super) type Result<T> = std::result::Result<T, Unsupported>;

pub(super) fn unsupported<T>(what: impl Into<String>) -> Result<T> {
    Err(Unsupported(what.into()))
}

/// Fields that do not reach the engine: they are translated below, or have no influence on the text.
const OWN_FIELDS: [&str; 20] = [
    "input",
    "instructions",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "text",
    "reasoning",
    "max_output_tokens",
    "top_logprobs",
    "include",
    "stream_options",
    "store",
    "background",
    "metadata",
    "truncation",
    "service_tier",
    "safety_identifier",
    "prompt_cache_retention",
    // Limits the tools that run here.
    "max_tool_calls",
    "context_management",
];

/// Translates a request without state. Other fields, like `temperature` and those of single engines,
/// are passed on.
///
/// # Errors
///
/// For everything that would be lost otherwise.
pub fn to_chat(request: &Map<String, Value>, hosted: &Hosted) -> Result<Map<String, Value>> {
    if present(request, "context_management").is_some() {
        return unsupported("`context_management` is not supported");
    }
    let mut chat: Map<String, Value> = request
        .iter()
        .filter(|(name, _)| !OWN_FIELDS.contains(&name.as_str()))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let functions = tools::functions(request, hosted)?;
    // They can only be run with their servers.
    mcp::approved(request)?;
    let messages = messages(request, &functions)?;
    chat.insert("messages".to_owned(), messages.into());
    if request.get("stream") == Some(&Value::Bool(true)) {
        let options = json!({"include_usage": true});
        chat.insert("stream_options".to_owned(), options);
    }
    if let Some(limit) = present(request, "max_output_tokens") {
        // The newer `max_completion_tokens` is not known everywhere.
        chat.insert("max_tokens".to_owned(), limit.clone());
    }
    if let Some(effort) = present(request, "reasoning").and_then(|r| r.get("effort"))
        && !effort.is_null()
    {
        chat.insert("reasoning_effort".to_owned(), effort.clone());
    }
    if let Some(format) = present(request, "text").and_then(|text| text.get("format"))
        && let Some(format) = response_format(format)?
    {
        chat.insert("response_format".to_owned(), format);
    }
    logprobs(request, &mut chat);
    tools(request, functions, &mut chat)?;
    tool_names::fill_in(&mut chat);
    Ok(chat)
}

/// A field that is set. Clients send null for the default.
fn present<'a>(object: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    object.get(name).filter(|value| !value.is_null())
}

pub(super) fn text<'a>(value: &'a Value, name: &str, at: &str) -> Result<&'a str> {
    value[name]
        .as_str()
        .ok_or_else(|| Unsupported(format!("`{at}.{name}` must be a string")))
}

fn response_format(format: &Value) -> Result<Option<Value>> {
    match format["type"].as_str() {
        None if format.is_null() => Ok(None),
        Some("text") => Ok(None),
        Some("json_object") => Ok(Some(json!({"type": "json_object"}))),
        Some("json_schema") => {
            let mut schema = format.as_object().cloned().unwrap_or_default();
            schema.remove("type");
            schema.retain(|_, value| !value.is_null());
            Ok(Some(json!({"type": "json_schema", "json_schema": schema})))
        }
        _ => unsupported("`text.format.type` must be text, json_object or json_schema"),
    }
}

fn logprobs(request: &Map<String, Value>, chat: &mut Map<String, Value>) {
    let included = present(request, "include").and_then(Value::as_array);
    let is_included =
        included.is_some_and(|include| include.iter().any(|i| i == "message.output_text.logprobs"));
    let top = present(request, "top_logprobs").filter(|top| **top != 0);
    if is_included || top.is_some() {
        chat.insert("logprobs".to_owned(), true.into());
    }
    if let Some(top) = top {
        chat.insert("top_logprobs".to_owned(), top.clone());
    }
}

fn tools(
    request: &Map<String, Value>,
    mut functions: Functions,
    chat: &mut Map<String, Value>,
) -> Result<()> {
    let choice = match present(request, "tool_choice") {
        None => None,
        Some(choice @ Value::String(_)) => Some(choice.clone()),
        Some(choice) if tools::hosted(choice).is_some() => {
            let allowed = json!({"tools": [choice]});
            let name = allowed_names(&allowed, &functions)?.pop();
            Some(json!({"type": "function", "function": {"name": name}}))
        }
        Some(choice) if mcp::is_tool(choice) => {
            let mut allowed = mcp_names(choice, "tool_choice", &functions)?;
            functions
                .list
                .retain(|function| allowed.contains(&function["function"]["name"]));
            Some(match (allowed.pop(), allowed.is_empty()) {
                (Some(name), true) => json!({"type": "function", "function": {"name": name}}),
                (Some(_), false) => "required".into(),
                // They are listed after this check.
                (None, _) => "auto".into(),
            })
        }
        Some(choice) => match choice["type"].as_str() {
            Some("function" | "custom") => {
                let name = named(choice, "tool_choice")?;
                Some(json!({"type": "function", "function": {"name": name}}))
            }
            Some("allowed_tools") => {
                let allowed = allowed_names(choice, &functions)?;
                functions
                    .list
                    .retain(|function| allowed.contains(&function["function"]["name"]));
                Some(choice.get("mode").cloned().unwrap_or_else(|| "auto".into()))
            }
            _ => {
                return unsupported(format!(
                    "`tool_choice` of type {} is not supported",
                    choice["type"]
                ));
            }
        },
    };
    if functions.list.is_empty() {
        // Engines refuse these fields without tools, but clients send the defaults anyway.
        if let Some(choice) = choice.filter(|choice| *choice != "auto" && *choice != "none") {
            chat.insert("tool_choice".to_owned(), choice);
        }
        return Ok(());
    }
    chat.insert("tools".to_owned(), functions.list.into());
    if let Some(choice) = choice {
        chat.insert("tool_choice".to_owned(), choice);
    }
    if let Some(parallel) = present(request, "parallel_tool_calls") {
        chat.insert("parallel_tool_calls".to_owned(), parallel.clone());
    }
    Ok(())
}

/// The name that a call or a choice has in the chat.
fn named(value: &Value, at: &str) -> Result<String> {
    let name = text(value, "name", at)?;
    Ok(tools::chat_name(value["namespace"].as_str(), name))
}

/// The names of the functions that the choice leaves to the model.
fn allowed_names(choice: &Value, functions: &Functions) -> Result<Vec<Value>> {
    let Some(tools) = choice["tools"].as_array() else {
        return unsupported("`tool_choice.tools` must be an array");
    };
    let mut names = Vec::new();
    for tool in tools {
        if mcp::is_tool(tool) {
            names.extend(mcp_names(tool, "tool_choice.tools", functions)?);
            continue;
        }
        let name = Value::from(match tools::hosted(tool) {
            Some(name) => name.to_owned(),
            None => named(tool, "tool_choice.tools")?,
        });
        let mut functions = functions.list.iter();
        if !functions.any(|f| f["function"]["name"] == name) {
            return unsupported(format!("`tool_choice.tools`: there is no tool {name}"));
        }
        names.push(name);
    }
    Ok(names)
}

/// The names of the functions for one or all tools of an MCP server, or none if they have not been
/// listed yet.
fn mcp_names(choice: &Value, at: &str, functions: &Functions) -> Result<Vec<Value>> {
    let label = text(choice, "server_label", at)?;
    let is_chosen = |tool: &Tool| {
        matches!(tool.kind, ToolKind::Mcp { .. })
            && tool.namespace.as_deref() == Some(label)
            && (choice["name"].is_null() || choice["name"] == *tool.name)
    };
    let names = functions.list.iter().map(|f| &f["function"]["name"]);
    let names: Vec<_> = names
        .filter(|name| {
            let tool = name.as_str().and_then(|name| functions.tools.get(name));
            tool.is_some_and(is_chosen)
        })
        .cloned()
        .collect();
    if names.is_empty() && !functions.unlisted.iter().any(|unlisted| unlisted == label) {
        let tool = choice["name"].as_str().unwrap_or("any tool");
        return unsupported(format!("`{at}`: the server {label:?} does not have {tool}"));
    }
    Ok(names)
}

/// What it takes to tell the model about the tools that engines do not know.
struct Known<'a> {
    gallery: Gallery<'a>,
    history: History<'a>,
    /// By their name in the chat.
    tools: &'a HashMap<String, Tool>,
    /// As the model has seen it before the current item.
    screen: Screen,
    items: &'a [Value],
}

/// The parts of one turn of the model, which are several items in Responses.
#[derive(Default)]
struct Turn {
    reasoning: String,
    content: String,
    calls: Vec<Value>,
    /// The results of calls that did not go to the client.
    results: Vec<Value>,
}

impl Turn {
    /// Whether text that follows belongs to the next turn.
    const fn is_over(&self) -> bool {
        if self.calls.is_empty() {
            !self.content.is_empty()
        } else {
            // Calls of the client still wait for their results.
            self.calls.len() == self.results.len()
        }
    }

    /// Adds the `i`th item if it comes from a tool that engines do not know.
    fn add_own(&mut self, kind: &str, item: &Value, i: usize, known: &Known<'_>) -> Result<()> {
        let at = format!("input[{i}]");
        match kind {
            "computer_call" => {
                let id = text(item, "call_id", &at)?;
                let mut items = known.items.iter();
                let has_output = items
                    .any(|item| item["type"] == "computer_call_output" && item["call_id"] == id);
                self.add_actions(id, known.screen.arguments(item), has_output);
            }
            "web_search_call" => self.add_search(item, i),
            "file_search_call" => {
                let arguments = tools::search_arguments(file_search::searched(item));
                let told = file_search::told(item);
                self.add_hosted(item, format!("fs_{i}"), FILE_SEARCH, &arguments, &told);
            }
            "code_interpreter_call" => {
                let arguments = code::arguments(item);
                let told = code::told(item);
                self.add_hosted(item, format!("ci_{i}"), PYTHON, &arguments, &told);
            }
            "image_generation_call" => self.add_picture(item, i, &known.gallery),
            "mcp_call" if !known.history.is_told(item) => {
                let call = mcp::call(item, &at)?;
                let name = mcp::name_of(&call, known.tools);
                self.add_mcp(item, i, &name, &call, &mcp::told(item));
            }
            "mcp_approval_request" => {
                if let Some((call, told)) = known.history.request(item) {
                    self.add_mcp(item, i, &mcp::name_of(call, known.tools), call, &told);
                }
            }
            // The functions come from the list, and the rest is told with the request.
            "mcp_list_tools" | "mcp_approval_response" | "mcp_call" => {}
            kind => {
                return unsupported(format!("`{at}`: items of type {kind:?} are not supported"));
            }
        }
        Ok(())
    }

    /// Adds the `i`th item, which is a search that did not go to the client.
    fn add_search(&mut self, item: &Value, i: usize) {
        let arguments = tools::search_arguments(searched(&item["action"]));
        let id = format!("ws_{i}");
        self.add_hosted(
            item,
            id,
            tools::WEB_SEARCH,
            &arguments,
            &search_results(item),
        );
    }

    /// Adds the `i`th item, which is a picture that was made here.
    fn add_picture(&mut self, item: &Value, i: usize, gallery: &Gallery<'_>) {
        let (id, told) = (format!("ig_{i}"), gallery.told(item, i));
        let arguments = images::arguments(item);
        self.add_hosted(item, id, IMAGE_GENERATION, &arguments, &told);
    }

    /// Adds the `i`th item, which is a call of an MCP server's tool.
    fn add_mcp(&mut self, item: &Value, i: usize, name: &str, call: &McpCall, told: &str) {
        // Templates may read them as an object.
        let arguments = mcp::object(&call.arguments).unwrap_or_default();
        let arguments = Value::from(arguments).to_string();
        self.add_hosted(item, format!("mcp_{i}"), name, &arguments, told);
    }

    fn add_hosted(&mut self, item: &Value, id: String, name: &str, arguments: &str, told: &str) {
        // Some clients leave the id out.
        let id = item["id"].as_str().map_or(id, str::to_owned);
        self.calls.push(json!({
            "id": id, "type": "function", "function": {"name": name, "arguments": arguments},
        }));
        self.results
            .push(json!({"role": "tool", "tool_call_id": id, "content": told}));
    }

    /// Adds actions on the client's computer. The screenshot comes after the last one.
    fn add_actions(&mut self, id: &str, mut actions: Vec<String>, has_output: bool) {
        if actions.is_empty() && has_output {
            actions.push(json!({"action": "screenshot"}).to_string());
        }
        let count = actions.len();
        for (i, arguments) in actions.into_iter().enumerate() {
            let is_last = i + 1 == count;
            let id = if is_last {
                id.to_owned()
            } else {
                format!("{id}_{i}")
            };
            self.calls.push(json!({
                "id": id, "type": "function",
                "function": {"name": COMPUTER, "arguments": arguments},
            }));
            let told = match (has_output, is_last) {
                (true, true) => continue,
                (true, false) => "Done.",
                // Some clients only do the first of several.
                (false, _) => "This was not done.",
            };
            self.results
                .push(json!({"role": "tool", "tool_call_id": id, "content": told}));
        }
    }

    fn finish(&mut self, messages: &mut Vec<Value>) {
        let turn = std::mem::take(self);
        // Reasoning that led to nothing was cut off.
        if turn.content.is_empty() && turn.calls.is_empty() {
            return;
        }
        let mut message = Map::new();
        message.insert("role".to_owned(), "assistant".into());
        let content = (!turn.content.is_empty()).then_some(turn.content);
        message.insert("content".to_owned(), content.into());
        if !turn.reasoning.is_empty() {
            message.insert("reasoning_content".to_owned(), turn.reasoning.into());
        }
        if !turn.calls.is_empty() {
            message.insert("tool_calls".to_owned(), turn.calls.into());
        }
        messages.push(message.into());
        messages.extend(turn.results);
    }
}

fn add_line(text: &mut String, more: &str) {
    if !text.is_empty() && !more.is_empty() {
        text.push('\n');
    }
    text.push_str(more);
}

fn messages(request: &Map<String, Value>, functions: &Functions) -> Result<Vec<Value>> {
    // Many templates take one system message only, and only as the first.
    let mut system: Vec<String> = Vec::new();
    match present(request, "instructions") {
        None => {}
        Some(Value::String(text)) => system.extend((!text.is_empty()).then(|| text.clone())),
        Some(_) => return unsupported("`instructions` must be a string"),
    }
    let mut messages = Vec::new();
    let mut turn = Turn::default();
    let whole;
    let items = match present(request, "input") {
        None => &[][..],
        Some(text @ Value::String(_)) => {
            whole = [json!({"role": "user", "content": text})];
            &whole[..]
        }
        Some(Value::Array(items)) => items,
        Some(_) => return unsupported("`input` must be a string or an array"),
    };
    let mut known = Known {
        gallery: Gallery::new(request),
        history: History::new(items)?,
        tools: &functions.tools,
        screen: Screen::new(functions.computer),
        items,
    };
    for (i, item) in items.iter().enumerate() {
        let at = format!("input[{i}]");
        let kind = match item {
            Value::String(text) => {
                turn.finish(&mut messages);
                messages.push(json!({"role": "user", "content": text}));
                continue;
            }
            _ if item["type"].is_null() && item["role"].is_string() => "message",
            _ => text(item, "type", &at)?,
        };
        match kind {
            "message" => match text(item, "role", &at)? {
                "assistant" => {
                    let content = plain(&item["content"], &format!("{at}.content"))?;
                    // Text after a call has to stay in front of the result of the call.
                    if turn.is_over() {
                        turn.finish(&mut messages);
                    }
                    add_line(&mut turn.content, &content);
                }
                "system" | "developer" => {
                    let content = plain(&item["content"], &format!("{at}.content"))?;
                    turn.finish(&mut messages);
                    if messages.is_empty() {
                        system.push(content);
                    } else {
                        messages.push(json!({"role": "system", "content": content}));
                    }
                }
                "user" => {
                    let content = content(&item["content"], &format!("{at}.content"))?;
                    turn.finish(&mut messages);
                    messages.push(json!({"role": "user", "content": content}));
                }
                role => return unsupported(format!("`{at}.role`: unknown role {role:?}")),
            },
            "reasoning" => {
                if turn.is_over() {
                    turn.finish(&mut messages);
                }
                add_line(&mut turn.reasoning, &reasoning(item));
            }
            "function_call" | "custom_tool_call" => {
                let arguments = if kind == "custom_tool_call" {
                    tools::arguments(text(item, "input", &at)?)
                } else {
                    text(item, "arguments", &at)?.to_owned()
                };
                turn.calls.push(json!({
                    "id": text(item, "call_id", &at)?,
                    "type": "function",
                    "function": {"name": named(item, &at)?, "arguments": arguments},
                }));
            }
            "function_call_output" | "custom_tool_call_output" | "computer_call_output" => {
                turn.finish(&mut messages);
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": text(item, "call_id", &at)?,
                    "content": output(item, functions, &at)?,
                }));
            }
            kind => turn.add_own(kind, item, i, &known)?,
        }
        known.screen.see(item);
    }
    turn.finish(&mut messages);
    if !system.is_empty() {
        messages.insert(0, json!({"role": "system", "content": system.join("\n\n")}));
    }
    if messages.is_empty() {
        return unsupported("`input` is missing");
    }
    Ok(messages)
}

/// The content of a tool message.
fn output(item: &Value, functions: &Functions, at: &str) -> Result<Value> {
    if item["type"] == "computer_call_output" {
        let picture = computer::screenshot(item, functions.computer, at)?;
        return Ok(json!([part(&picture, &format!("{at}.output"))?]));
    }
    content(&item["output"], &format!("{at}.output"))
}

/// What a search was for. Pages that a provider opened count too.
fn searched(action: &Value) -> &str {
    [
        &action["query"],
        &action["queries"][0],
        &action["url"],
        &action["pattern"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .unwrap_or_default()
}

/// What the model gets to know about a search.
fn search_results(item: &Value) -> String {
    match item["status"].as_str() {
        Some("failed") => return "The search failed.".to_owned(),
        Some("incomplete") => {
            return "This search was not run. Answer with what is known.".to_owned();
        }
        _ => {}
    }
    let Some(results) = item["results"].as_array() else {
        return "The results are no longer available.".to_owned();
    };
    if results.is_empty() {
        return "Nothing was found.".to_owned();
    }
    let field = |result: &Value, name: &str| result[name].as_str().unwrap_or_default().to_owned();
    let results = results.iter().enumerate().map(|(i, result)| {
        let mut text = format!("{}. {}", i + 1, field(result, "title"));
        add_line(&mut text, &field(result, "url"));
        add_line(&mut text, &field(result, "snippet"));
        text
    });
    results.collect::<Vec<_>>().join("\n\n")
}

/// The text of a reasoning item. What a provider encrypted means nothing to another model.
fn reasoning(item: &Value) -> String {
    let joined = |field: &str| {
        let parts = item[field].as_array().into_iter().flatten();
        let texts: Vec<_> = parts.filter_map(|part| part["text"].as_str()).collect();
        texts.join("\n")
    };
    let content = joined("content");
    if content.is_empty() {
        joined("summary")
    } else {
        content
    }
}

/// Content of a role that only writes text.
fn plain(content: &Value, at: &str) -> Result<String> {
    if let Some(text) = content.as_str() {
        return Ok(text.to_owned());
    }
    let Some(parts) = content.as_array() else {
        return unsupported(format!("`{at}` must be a string or an array"));
    };
    let mut joined = String::new();
    for (i, part) in parts.iter().enumerate() {
        let at = format!("{at}[{i}]");
        let more = match part["type"].as_str() {
            Some("input_text" | "output_text" | "text") => text(part, "text", &at)?,
            Some("refusal") => text(part, "refusal", &at)?,
            _ => return unsupported_part(part, &at),
        };
        add_line(&mut joined, more);
    }
    Ok(joined)
}

/// Content that may have pictures and the like.
fn content(content: &Value, at: &str) -> Result<Value> {
    if content.is_string() {
        return Ok(content.clone());
    }
    let Some(parts) = content.as_array() else {
        return unsupported(format!("`{at}` must be a string or an array"));
    };
    let mut parts = parts
        .iter()
        .enumerate()
        .map(|(i, content)| part(content, &format!("{at}[{i}]")))
        .collect::<Result<Vec<_>>>()?;
    // Every engine takes a string.
    if let [part] = &mut parts[..]
        && part["type"] == "text"
    {
        return Ok(part["text"].take());
    }
    if parts.is_empty() {
        return Ok("".into());
    }
    Ok(parts.into())
}

fn part(part: &Value, at: &str) -> Result<Value> {
    match part["type"].as_str() {
        Some("input_text" | "output_text" | "text") => {
            Ok(json!({"type": "text", "text": text(part, "text", at)?}))
        }
        Some("input_image") if part["image_url"].is_string() => {
            let mut image = json!({"url": part["image_url"]});
            match part["detail"].as_str() {
                // Chats do not know this one.
                Some("original") => image["detail"] = "high".into(),
                Some(detail) => image["detail"] = detail.into(),
                None => {}
            }
            Ok(json!({"type": "image_url", "image_url": image}))
        }
        Some("input_audio") if part["input_audio"].is_object() => {
            Ok(json!({"type": "input_audio", "input_audio": part["input_audio"]}))
        }
        Some("input_video") if part["video_url"].is_string() => {
            Ok(json!({"type": "video_url", "video_url": {"url": part["video_url"]}}))
        }
        _ => unsupported_part(part, at),
    }
}

fn unsupported_part<T>(part: &Value, at: &str) -> Result<T> {
    if !part["file_id"].is_null() {
        return unsupported(format!(
            "`{at}.file_id`: uploaded files are not supported here"
        ));
    }
    unsupported(format!(
        "`{at}`: content of type {} is not supported here",
        part["type"]
    ))
}
