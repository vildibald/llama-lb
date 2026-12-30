//! Python code that the model writes, which runs in the sandbox of the gateway.

use serde_json::{Map, Value, json};

use super::tools::argument;

/// The function that stands for the tool. Models know it by this name.
pub const PYTHON: &str = "python";
const CODE: &str = "code";

/// How much of an output the model gets to know, in bytes. The client gets all.
const MAX_TOLD: usize = 20_000;

pub fn is_tool(tool: &Value) -> bool {
    tool["type"] == "code_interpreter"
}

pub fn is_item(item: &Value) -> bool {
    item["type"] == "code_interpreter_call"
}

/// The tool of a request.
pub fn tool(request: &Map<String, Value>) -> Option<&Value> {
    let tools = request.get("tools").and_then(Value::as_array);
    tools.into_iter().flatten().find(|tool| is_tool(tool))
}

/// The container in which the model ran code before.
pub fn last_container(request: &Map<String, Value>) -> Option<&str> {
    let items = request.get("input").and_then(Value::as_array);
    let mut items = items.into_iter().flatten().rev();
    items.find(|item| is_item(item))?["container_id"].as_str()
}

/// A file that the code has written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Made {
    pub id: String,
    /// Relative to `/mnt/data`.
    pub path: String,
}

/// What came out of code, also if it has an error.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub logs: String,
    /// Data URLs.
    pub images: Vec<String>,
    pub files: Vec<Made>,
}

impl Output {
    /// Adds something that does not come from the code.
    pub fn note(&mut self, note: &str) {
        if !self.logs.is_empty() && !self.logs.ends_with('\n') {
            self.logs.push('\n');
        }
        self.logs.push('[');
        self.logs.push_str(note);
        self.logs.push(']');
    }
}

/// What the gateway did with code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Executed {
    /// Where the code ran.
    pub container: String,
    /// Or why the sandbox failed.
    pub output: Result<Output, String>,
}

pub fn function() -> Value {
    json!({"type": "function", "function": {
        "name": PYTHON,
        "description": "Runs Python code in a sandbox and returns what it prints, the value of the \
            last expression and errors. Variables and files stay for the next call. NumPy, pandas, \
            SciPy, scikit-learn, SymPy, Matplotlib, Pillow, openpyxl, python-docx and pypdf are \
            installed. There is no internet access, and nothing can be installed. Code that runs \
            for too long is stopped. The files of the user are in /mnt/data; list it if you do not \
            know their names. The user sees figures of Matplotlib, but no other output. To give \
            the user a file, write it to /mnt/data and link it in the answer like \
            [report.csv](sandbox:/mnt/data/report.csv).",
        "parameters": {
            "type": "object",
            "properties": {CODE: {"type": "string", "description": "The Python code to run"}},
            "required": [CODE],
            "additionalProperties": false,
        },
    }})
}

/// The code of a call. Small models like to write it like in a chat.
pub fn written(arguments: &str) -> String {
    let code = argument(arguments, CODE);
    let trimmed = code.trim();
    let fenced = trimmed.strip_prefix("```");
    let fenced = fenced.and_then(|code| code.strip_suffix("```"));
    // The first line names the language.
    let fenced = fenced.and_then(|code| code.split_once('\n'));
    fenced.map_or_else(|| code.clone(), |(_, code)| code.to_owned())
}

pub fn arguments(item: &Value) -> String {
    json!({ CODE: item["code"].as_str().unwrap_or_default() }).to_string()
}

pub fn started(id: &Value, container: &str) -> Value {
    json!({
        "id": id, "type": "code_interpreter_call", "status": "in_progress",
        "container_id": container, "code": "", "outputs": null,
    })
}

/// The next request needs the outputs, so they are always there. Without any, the code did not run.
pub fn finished(
    id: &Value,
    code: &str,
    container: &str,
    output: Option<&Result<Output, String>>,
) -> Value {
    let (status, outputs) = match output {
        None => ("incomplete", Value::Null),
        Some(Err(why)) => ("failed", json!([{"type": "logs", "logs": why}])),
        Some(Ok(output)) => {
            let logs = Some(&output.logs).filter(|logs| !logs.is_empty());
            let logs = logs.map(|logs| json!({"type": "logs", "logs": logs}));
            let images = output.images.iter();
            let images = images.map(|url| json!({"type": "image", "url": url}));
            ("completed", logs.into_iter().chain(images).collect())
        }
    };
    json!({
        "id": id, "type": "code_interpreter_call", "status": status, "container_id": container,
        "code": code, "outputs": outputs,
    })
}

/// What the model gets to know about a call.
pub fn told(item: &Value) -> String {
    let outputs = item["outputs"].as_array().map_or(&[][..], Vec::as_slice);
    let logs = outputs.iter().filter_map(|output| output["logs"].as_str());
    let logs = shortened(&logs.collect::<Vec<_>>().join("\n"), MAX_TOLD);
    match item["status"].as_str() {
        Some("failed") => return format!("The sandbox failed: {logs}"),
        Some("incomplete") => {
            return "This code was not run. Answer with what is known.".to_owned();
        }
        _ if item["outputs"].is_null() => return "The output is no longer available.".to_owned(),
        _ => {}
    }
    let pictures = outputs.iter().filter(|output| output["type"] == "image");
    match (logs.is_empty(), pictures.count()) {
        (true, 0) => "The code ran without any output.".to_owned(),
        (false, 0) => logs,
        (_, count) => {
            let mut output = Output {
                logs,
                ..Output::default()
            };
            output.note(&format!("The user sees the figures: {count}"));
            output.logs
        }
    }
}

/// The beginning and the end of a text that is too long.
pub fn shortened(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let start = &text[..text.floor_char_boundary(max / 2)];
    let end = &text[text.ceil_char_boundary(text.len() - max / 2)..];
    let left_out = text.len() - start.len() - end.len();
    format!("{start}\n[... {left_out} bytes left out ...]\n{end}")
}
