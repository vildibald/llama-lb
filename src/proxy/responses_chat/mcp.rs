//! The hosted `mcp` tool: tools of other MCP servers, which the gateway calls.
//!
//! The items are the only state. The list of a server's tools is in an `mcp_list_tools`, and each
//! call in an `mcp_call`. A call that needs an approval is an `mcp_approval_request` first; the
//! client answers with an `mcp_approval_response`, and the `mcp_call` that follows uses it up.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::{
    request::{Result, text, unsupported},
    tools::{Tool, ToolKind},
};
use crate::proxy::{forward::new_id, mcp_client::Error};

/// Longer names of functions are refused by many engines.
const MAX_NAME: usize = 64;

pub fn is_tool(tool: &Value) -> bool {
    tool["type"] == "mcp"
}

pub fn is_item(item: &Value) -> bool {
    let kind = item["type"].as_str();
    kind.is_some_and(|kind| kind.starts_with("mcp_"))
}

/// A call as the model wants it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCall {
    /// The `server_label`.
    pub server: String,
    pub tool: String,
    pub arguments: String,
}

impl McpCall {
    fn read(item: &Value, at: &str) -> Result<Self> {
        Ok(Self {
            server: text(item, "server_label", at)?.to_owned(),
            tool: text(item, "name", at)?.to_owned(),
            arguments: text(item, "arguments", at)?.to_owned(),
        })
    }
}

/// The object in the arguments, if there is one. Models may leave empty ones out.
pub fn object(arguments: &str) -> Option<Map<String, Value>> {
    if arguments.trim().is_empty() {
        return Some(Map::new());
    }
    serde_json::from_str(arguments).ok()
}

/// Some tools of a server.
struct Filter {
    names: Option<Vec<String>>,
    is_read_only: Option<bool>,
}

impl Filter {
    /// Reads a list of names, or an object with names and a hint.
    fn read(value: &Value, at: &str) -> Result<Self> {
        let names = |value: &Value| -> Result<Vec<String>> {
            let names = value.as_array().into_iter().flatten().map(Value::as_str);
            match names.map(|name| name.map(str::to_owned)).collect() {
                Some(names) if value.is_array() => Ok(names),
                _ => unsupported(format!("`{at}` must have an array of names")),
            }
        };
        let mut filter = Self {
            names: None,
            is_read_only: None,
        };
        let Some(fields) = value.as_object() else {
            filter.names = Some(names(value)?);
            return Ok(filter);
        };
        for (field, value) in fields.iter().filter(|(_, value)| !value.is_null()) {
            match (field.as_str(), value) {
                ("tool_names", names_) => filter.names = Some(names(names_)?),
                ("read_only", Value::Bool(is)) => filter.is_read_only = Some(*is),
                _ => return unsupported(format!("`{at}.{field}` is not supported")),
            }
        }
        Ok(filter)
    }

    fn matches(&self, tool: &Value) -> bool {
        let is_read_only = tool["annotations"]["readOnlyHint"] == true;
        let names = self.names.as_ref();
        names.is_none_or(|names| names.iter().any(|name| tool["name"] == **name))
            && self
                .is_read_only
                .is_none_or(|wanted| wanted == is_read_only)
    }
}

/// Which calls the client wants to approve.
struct Approval {
    always: Option<Filter>,
    never: Option<Filter>,
}

impl Approval {
    fn read(value: &Value, at: &str) -> Result<Self> {
        let everything = || Filter {
            names: None,
            is_read_only: None,
        };
        let (mut always, mut never) = (None, None);
        match value {
            Value::Null => {}
            _ if value == "always" => {}
            _ if value == "never" => never = Some(everything()),
            Value::Object(fields) => {
                for (field, value) in fields.iter().filter(|(_, value)| !value.is_null()) {
                    let filter = Some(Filter::read(value, &format!("{at}.{field}"))?);
                    match field.as_str() {
                        "always" => always = filter,
                        "never" => never = filter,
                        _ => return unsupported(format!("`{at}.{field}` is not supported")),
                    }
                }
            }
            _ => return unsupported(format!("`{at}` must be always, never or an object")),
        }
        Ok(Self { always, never })
    }

    /// A tool that is in none of the filters needs one, because that is the default.
    fn is_needed(&self, tool: &Value) -> bool {
        let is_in = |filter: &Option<Filter>| filter.as_ref().is_some_and(|f| f.matches(tool));
        is_in(&self.always) || !is_in(&self.never)
    }
}

/// How a client has set up a server.
pub struct Options {
    pub label: String,
    allowed: Option<Filter>,
    approval: Approval,
}

impl Options {
    pub fn read(tool: &Value, at: &str) -> Result<Self> {
        let label = text(tool, "server_label", at)?;
        if !tool["connector_id"].is_null() {
            return unsupported(format!(
                "`{at}.connector_id`: there are no connectors here, only MCP servers"
            ));
        }
        let allowed = &tool["allowed_tools"];
        let allowed = (!allowed.is_null())
            .then(|| Filter::read(allowed, &format!("{at}.allowed_tools")))
            .transpose()?;
        let approval = format!("{at}.require_approval");
        Ok(Self {
            label: label.to_owned(),
            allowed,
            approval: Approval::read(&tool["require_approval"], &approval)?,
        })
    }

    fn allows(&self, tool: &Value) -> bool {
        self.allowed.as_ref().is_none_or(|f| f.matches(tool))
    }
}

/// The tools of a server as the history has them, or nothing if they are to be listed.
pub fn listed<'a>(request: &'a Map<String, Value>, label: &str) -> Option<&'a Vec<Value>> {
    let items = request.get("input").and_then(Value::as_array)?;
    let mut lists = items.iter().rev().filter(|item| {
        item["type"] == "mcp_list_tools" && item["server_label"] == label && item["error"].is_null()
    });
    lists.next()?["tools"].as_array()
}

/// The functions for the tools of a server, with what they stand for.
pub fn functions(
    server: &Options,
    listed: &[Value],
    taken: &HashMap<String, Tool>,
) -> Vec<(String, Tool, Value)> {
    let mut found: Vec<(String, Tool, Value)> = Vec::new();
    for tool in listed.iter().filter(|tool| server.allows(tool)) {
        let Some(name) = tool["name"].as_str() else {
            continue;
        };
        let is_taken = |name: &str| {
            taken.contains_key(name) || found.iter().any(|(other, ..)| other.as_str() == name)
        };
        let chat_name = free_name(&server.label, name, is_taken);
        let mut parameters = tool["input_schema"].clone();
        if !parameters.is_object() {
            parameters = json!({"type": "object"});
        }
        // Some templates go through them without a check.
        if parameters["properties"].is_null() {
            parameters["properties"] = json!({});
        }
        let mut function = json!({"name": chat_name, "parameters": parameters});
        if let Some(description) = tool["description"].as_str() {
            function["description"] = description.into();
        }
        let kind = ToolKind::Mcp {
            needs_approval: server.approval.is_needed(tool),
        };
        let tool = Tool {
            namespace: Some(server.label.clone()),
            name: name.to_owned(),
            kind,
        };
        let function = json!({"type": "function", "function": function});
        found.push((chat_name, tool, function));
    }
    found
}

/// The name in the chat, without what engines refuse.
fn chat_name(label: &str, tool: &str) -> String {
    let name = format!("{label}__{tool}");
    let is_legal = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let name = name.chars().map(|c| if is_legal(c) { c } else { '_' });
    name.take(MAX_NAME).collect()
}

fn free_name(label: &str, tool: &str, is_taken: impl Fn(&str) -> bool) -> String {
    let name = chat_name(label, tool);
    let numbered = (2..).map(|n| {
        let end = format!("_{n}");
        // All characters have one byte.
        format!("{}{end}", &name[..name.len().min(MAX_NAME - end.len())])
    });
    let mut names = std::iter::once(name.clone()).chain(numbered);
    names.find(|name| !is_taken(name)).unwrap_or(name)
}

/// The name of the function of a call in the history. Its tool may be gone.
pub fn name_of(call: &McpCall, tools: &HashMap<String, Tool>) -> String {
    let mut tools = tools.iter();
    let found = tools.find(|(_, tool)| {
        matches!(tool.kind, ToolKind::Mcp { .. })
            && tool.namespace.as_ref() == Some(&call.server)
            && tool.name == call.tool
    });
    found.map_or_else(
        || chat_name(&call.server, &call.tool),
        |(name, _)| name.clone(),
    )
}

/// What the history tells about calls that need an approval.
pub struct History<'a> {
    /// By the id of the request.
    decisions: HashMap<&'a str, &'a Value>,
    calls: HashMap<&'a str, &'a Value>,
    requests: HashMap<&'a str, McpCall>,
}

impl<'a> History<'a> {
    pub fn new(items: &'a [Value]) -> Result<Self> {
        let mut history = Self {
            decisions: HashMap::new(),
            calls: HashMap::new(),
            requests: HashMap::new(),
        };
        for (i, item) in items.iter().enumerate() {
            let at = format!("input[{i}]");
            match item["type"].as_str() {
                Some("mcp_approval_request") => {
                    let id = text(item, "id", &at)?;
                    history.requests.insert(id, McpCall::read(item, &at)?);
                }
                Some("mcp_approval_response") => {
                    let id = text(item, "approval_request_id", &at)?;
                    if !item["approve"].is_boolean() {
                        return unsupported(format!("`{at}.approve` must be true or false"));
                    }
                    if !history.requests.contains_key(id) {
                        return unsupported(format!(
                            "`{at}.approval_request_id`: there is no request {id:?} before it"
                        ));
                    }
                    // The first one counts.
                    history.decisions.entry(id).or_insert(item);
                }
                Some("mcp_call") => {
                    if let Some(id) = item["approval_request_id"].as_str() {
                        history.calls.insert(id, item);
                    }
                }
                _ => {}
            }
        }
        Ok(history)
    }

    /// The calls that the user has approved and that have not been run.
    fn approved(&self) -> impl Iterator<Item = (&'a str, &McpCall)> {
        let ids = self.requests.iter().map(|(id, call)| (*id, call));
        ids.filter(|(id, _)| {
            let is_approved = self.decisions.get(id).is_some_and(|d| d["approve"] == true);
            is_approved && !self.calls.contains_key(id)
        })
    }

    /// Whether the call is told together with its request.
    pub fn is_told(&self, call: &Value) -> bool {
        let id = call["approval_request_id"].as_str();
        id.is_some_and(|id| self.requests.contains_key(id))
    }

    /// The call of an `mcp_approval_request` and what the model gets to know about it.
    pub fn request(&self, item: &Value) -> Option<(&McpCall, String)> {
        let id = item["id"].as_str()?;
        let told = match (self.calls.get(id), self.decisions.get(id)) {
            (Some(call), _) => told(call),
            (None, Some(decision)) if decision["approve"] == true => NOT_RUN.to_owned(),
            (None, Some(decision)) => {
                let mut told = "The user refused this call.".to_owned();
                if let Some(reason) = decision["reason"].as_str().filter(|r| !r.is_empty()) {
                    told.push_str(" The reason: ");
                    told.push_str(reason);
                }
                told
            }
            (None, None) => "The user has not approved this call.".to_owned(),
        };
        Some((self.requests.get(id)?, told))
    }
}

/// The call of an `mcp_call`.
pub fn call(item: &Value, at: &str) -> Result<McpCall> {
    McpCall::read(item, at)
}

const NOT_RUN: &str = "This call was not run. Answer with what is known.";

/// What the model gets to know about a call.
pub fn told(item: &Value) -> String {
    let error = &item["error"];
    if item["status"] == "failed" || !error.is_null() {
        let why = [error, &error["message"], &error["content"][0]["text"]];
        let why = why.into_iter().find_map(Value::as_str);
        return why.map_or_else(
            || "The call failed.".to_owned(),
            |why| format!("The call failed: {why}"),
        );
    }
    match item["output"].as_str() {
        Some("") => "The tool returned nothing.".to_owned(),
        Some(output) => output.to_owned(),
        None => NOT_RUN.to_owned(),
    }
}

/// Finds the calls to be run before the model is asked, with the ids of their requests, in the
/// order in which the model wanted them. `Err` in one tells why it is not to be run after all.
///
/// # Errors
///
/// If the client has not sent the tool that runs an approved call.
pub fn approved(request: &Map<String, Value>) -> Result<Vec<Approved>> {
    let items = request.get("input").and_then(Value::as_array);
    let items = items.map_or(&[][..], Vec::as_slice);
    let history = History::new(items)?;
    let mut found = Vec::new();
    for (id, call) in history.approved() {
        let tools = request.get("tools").and_then(Value::as_array);
        let tools = tools.into_iter().flatten();
        let mut tools = tools.filter(|tool| is_tool(tool));
        let Some(tool) = tools.find(|tool| tool["server_label"] == *call.server) else {
            return unsupported(format!(
                "the approved call {id:?} needs an `mcp` tool with the server_label {:?}",
                call.server
            ));
        };
        let options = Options::read(tool, "tools")?;
        let listed = listed(request, &call.server).into_iter().flatten();
        let mut listed = listed.filter(|tool| options.allows(tool));
        found.push(Approved {
            id: id.to_owned(),
            is_allowed: listed.any(|tool| tool["name"] == *call.tool),
            call: call.clone(),
        });
    }
    let place = |id: &str| items.iter().position(|item| item["id"] == id);
    found.sort_by_key(|approved| place(&approved.id));
    Ok(found)
}

pub struct Approved {
    /// Of the `mcp_approval_request`.
    pub id: String,
    pub call: McpCall,
    /// Whether the tool is still among those that the client allows.
    pub is_allowed: bool,
}

/// The labels of the servers whose tools are to be listed.
pub fn unlisted(request: &Map<String, Value>) -> Vec<String> {
    let tools = request.get("tools").and_then(Value::as_array);
    let labels = tools.into_iter().flatten().filter(|tool| is_tool(tool));
    labels
        .filter_map(|tool| tool["server_label"].as_str())
        .filter(|label| listed(request, label).is_none())
        .map(str::to_owned)
        .collect()
}

/// Puts items at the end of a request's input.
pub fn append(request: &mut Map<String, Value>, more: impl IntoIterator<Item = Value>) {
    let mut input = match request.get_mut("input").map(Value::take) {
        Some(Value::Array(items)) => items,
        Some(text @ Value::String(_)) => vec![json!({"role": "user", "content": text})],
        _ => Vec::new(),
    };
    input.extend(more);
    request.insert("input".to_owned(), input.into());
}

/// Removes what clients log in with to servers. It must not be stored, and not be in a response.
pub fn without_credentials(request: &mut Value) {
    let tools = request.get_mut("tools").and_then(Value::as_array_mut);
    for tool in tools.into_iter().flatten().filter(|tool| is_tool(tool)) {
        if let Some(tool) = tool.as_object_mut() {
            tool.shift_remove("authorization");
            tool.shift_remove("headers");
        }
    }
}

pub fn list_item(label: &str, tools: &[Value]) -> Value {
    json!({
        "id": new_id("mcpl_"), "type": "mcp_list_tools", "server_label": label, "tools": tools,
        "error": null,
    })
}

pub fn started(id: &Value, call: &McpCall) -> Value {
    json!({
        "id": id, "type": "mcp_call", "status": "in_progress", "approval_request_id": null,
        "arguments": call.arguments, "error": null, "name": call.tool, "output": null,
        "server_label": call.server,
    })
}

/// Without a result, the call was not run.
pub fn finished(
    id: &Value,
    call: &McpCall,
    result: Option<std::result::Result<String, Error>>,
) -> Value {
    let mut item = started(id, call);
    item["status"] = match result {
        Some(Ok(output)) => {
            item["output"] = output.into();
            "completed"
        }
        Some(Err(error)) => {
            item["error"] = match error {
                Error::Tool(text) => json!({
                    "type": "mcp_tool_execution_error",
                    "content": [{"type": "text", "text": text}],
                }),
                Error::Refused { code, .. } => {
                    json!({"type": "mcp_protocol_error", "code": code, "message": error.to_string()})
                }
                error => json!({"type": "http_error", "message": error.to_string()}),
            };
            "failed"
        }
        None => "incomplete",
    }
    .into();
    item
}

pub fn approval_request(call: &McpCall) -> Value {
    json!({
        "id": new_id("mcpr_"), "type": "mcp_approval_request", "arguments": call.arguments,
        "name": call.tool, "server_label": call.server,
    })
}
