//! Pure helpers for emulating stateful Responses API requests.
//!
//! The upstream Responses endpoint is stateless. These functions keep the JSON
//! transformations needed by a gateway separate from storage, HTTP, and event
//! streaming so that `forward.rs` can decide how to use them.

use serde_json::{Map, Value, json};

/// A malformed Responses request, response, or terminal event.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("`input` must be a string or an array")]
    InvalidInput,
    #[error("`{field}` must be {expectation}")]
    InvalidField {
        field: &'static str,
        expectation: &'static str,
    },
    #[error("`previous_response_id` and `conversation` cannot both be set")]
    ConflictingState,
    #[error("`background: true` requires `store: true`")]
    BackgroundRequiresStore,
    #[error("`background: true` cannot be combined with `stream: true`")]
    BackgroundStreaming,
    #[error("response is not a JSON object")]
    InvalidResponse,
    #[error("response has no `output` array")]
    MissingOutput,
    #[error("terminal event has no `response` object")]
    MissingTerminalResponse,
    #[error("Responses output item `{item_type}` cannot be replayed: {reason}")]
    InvalidOutputItem { item_type: String, reason: String },
    #[error(
        "`item_reference` input items are not supported because the gateway cannot resolve them"
    )]
    UnsupportedItemReference,
}

/// The state-related fields of a Responses request.
///
/// `store` follows the Responses API default of `true`; `background` follows
/// its default of `false`. The forwarding layer preserves the legacy stateless
/// pass-through for initial requests that omit or null `store`; explicit storage,
/// background work, and continuations opt into gateway persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatefulRequest {
    pub previous_response_id: Option<String>,
    pub conversation_id: Option<String>,
    pub store: bool,
    pub background: bool,
}

impl StatefulRequest {
    /// Whether this request refers to an earlier response or conversation.
    #[must_use]
    pub const fn is_continuation(&self) -> bool {
        self.previous_response_id.is_some() || self.conversation_id.is_some()
    }
}

/// A Responses SSE event that ends a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalEvent {
    Completed,
    Failed,
    Incomplete,
    Cancelled,
}

impl TerminalEvent {
    /// Identifies a terminal event from its JSON `type` field.
    #[must_use]
    pub fn of(event: &Value) -> Option<Self> {
        match event.get("type")?.as_str()? {
            "response.completed" => Some(Self::Completed),
            "response.failed" => Some(Self::Failed),
            "response.incomplete" => Some(Self::Incomplete),
            "response.cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// The wire representation of this event type.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "response.completed",
            Self::Failed => "response.failed",
            Self::Incomplete => "response.incomplete",
            Self::Cancelled => "response.cancelled",
        }
    }
}

/// Normalizes a Responses `input` value into valid input-item objects.
///
/// A top-level string is shorthand for one user message. Strings inside an
/// array are normalized the same way; other non-object items are rejected
/// because they are not valid Responses input items. Known object items are
/// deeply validated against the published `ConversationInputItem` union but
/// returned unchanged, preserving easy messages and authoritative resource
/// variants. This conservative form is also used by direct Conversation
/// writes; use [`normalize_response_input`] for the broader Responses media
/// union.
///
/// # Errors
///
/// Returns [`Error::InvalidInput`] for unsupported input shapes or items.
pub fn normalize_input(input: &Value) -> Result<Vec<Value>, Error> {
    normalize_input_with_context(input, ReplayContext::Conversation)
}

/// Normalizes input for the broader Responses media-input union.
///
/// This is separate from [`normalize_input`], which is also used by direct
/// Conversation writes and therefore retains the conservative Conversation
/// input union.
///
/// # Errors
///
/// Returns [`Error::InvalidInput`] for unsupported input shapes or item types.
pub fn normalize_response_input(input: &Value) -> Result<Vec<Value>, Error> {
    normalize_input_with_context(input, ReplayContext::Responses)
}

fn normalize_input_with_context(
    input: &Value,
    context: ReplayContext,
) -> Result<Vec<Value>, Error> {
    match input {
        Value::String(_) => Ok(vec![input_item(input, context)?]),
        Value::Array(items) => items.iter().map(|item| input_item(item, context)).collect(),
        _ => Err(Error::InvalidInput),
    }
}

fn input_item(item: &Value, context: ReplayContext) -> Result<Value, Error> {
    match item {
        Value::String(text) => Ok(json!({"role": "user", "content": text})),
        Value::Object(object) => {
            let item_type = replay_item_type(object).map_err(|_| Error::InvalidInput)?;
            if !is_replay_item(item_type, context) {
                return Err(Error::InvalidInput);
            }
            if item_type == "message" {
                validate_input_message(object).map_err(|_| Error::InvalidInput)?;
            }
            // The output converter already validates the required fields and
            // nested content for each known item family. Validation is not the
            // same as conversion: retain the caller's JSON verbatim, including
            // authoritative resource fields and input-only variants.
            output_item_to_input_with_context(item, context).map_err(|_| Error::InvalidInput)?;
            Ok(item.clone())
        }
        _ => Err(Error::InvalidInput),
    }
}

/// Distinguishes input/easy messages from authoritative output messages before
/// using the output converter's structural checks. Output content is not a
/// valid easy-input part, and an output message must carry its resource fields.
fn validate_input_message(object: &Map<String, Value>) -> Result<(), Error> {
    let Some(Value::Array(parts)) = object.get("content") else {
        return Ok(());
    };
    let has_output = parts.iter().any(|part| {
        matches!(
            part.get("type").and_then(Value::as_str),
            Some("output_text" | "refusal")
        )
    });
    if has_output {
        if object.get("role").and_then(Value::as_str) != Some("assistant")
            || object.get("id").is_none_or(Value::is_null)
            || object.get("status").is_none_or(Value::is_null)
        {
            return Err(Error::InvalidInput);
        }
        // This also rejects mixed input/output parts and validates output
        // annotations and log probabilities rather than silently projecting them.
        return convert_output_message(object).map(|_| ());
    }
    if parts.iter().any(|part| {
        matches!(
            part.get("type").and_then(Value::as_str),
            Some("output_image" | "output_audio" | "output_file")
        )
    }) {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplayContext {
    Conversation,
    Responses,
}

/// Converts one Responses output item into a replayable input item.
///
/// Conversion is deliberately conservative. Message content is projected onto
/// the input content schema, output-only metadata is removed, and audio and
/// image fields are translated to their input representations. Reasoning and
/// hosted tool items retain only fields accepted by the corresponding input
/// schema. Refusal-bearing output messages are preserved when they satisfy the
/// published output-message input schema; other refusal contexts are rejected
/// rather than silently changing their meaning. Unknown item types and malformed
/// structures are errors; they are never forwarded unchanged.
///
/// # Errors
///
/// Returns [`Error::InvalidOutputItem`] for an unsupported item or content part,
/// or for a missing or incorrectly typed required field.
pub fn output_item_to_input(item: &Value) -> Result<Value, Error> {
    output_item_to_input_with_context(item, ReplayContext::Conversation)
}

/// Converts an item for the Responses audio input union. This is separate from
/// the conservative conversation helper because the two published unions have
/// different audio and item-family requirements.
pub fn output_item_to_response_input(item: &Value) -> Result<Value, Error> {
    output_item_to_input_with_context(item, ReplayContext::Responses)
}

fn replay_item_type(object: &Map<String, Value>) -> Result<&str, Error> {
    match present_field(object, "type") {
        Some(value) => value
            .as_str()
            .ok_or_else(|| output_error("<missing>", "item `type` must be a string")),
        None if !object.contains_key("type")
            && present_field(object, "role").is_some()
            && present_field(object, "content").is_some() =>
        {
            // `normalize_input` deliberately creates easy-input messages without
            // a discriminator. They are valid replay items too.
            Ok("message")
        }
        None if (!object.contains_key("type") || object.get("type") == Some(&Value::Null))
            && present_field(object, "id").is_some() =>
        {
            // Item references also have an optional, nullable type in the input schema.
            Ok("item_reference")
        }
        None => Err(output_error("<missing>", "item `type` must be a string")),
    }
}

fn output_item_to_input_with_context(item: &Value, context: ReplayContext) -> Result<Value, Error> {
    let mut object = item
        .as_object()
        .ok_or_else(|| output_error("<non-object>", "item must be a JSON object"))?
        .clone();
    let item_type = replay_item_type(&object)?.to_owned();
    // Some engines serialize an optional output status as JSON null. It has
    // the same meaning as an omitted status for these replayable item types.
    if matches!(
        item_type.as_str(),
        "message" | "reasoning" | "function_call"
    ) && object.get("status").is_some_and(Value::is_null)
    {
        object.remove("status");
    }
    let converted = match item_type.as_str() {
        "message" => convert_message(&object, context),
        "reasoning" => convert_reasoning(&object),
        _ => {
            let schema = structured_schema(&item_type)
                .ok_or_else(|| output_error(&item_type, "unsupported output item type"))?;
            convert_structured_item(&object, &item_type, &schema, context)
        }
    }?;
    if !is_replay_item(&item_type, context) {
        return Err(output_error(
            &item_type,
            "variant is not present in the selected replay input union",
        ));
    }
    Ok(converted)
}

/// The public conversation replay helpers have no caller-supplied context. Use
/// the standard `ConversationInputItem` union here rather than claiming that
/// Responses-only configuration, clock, video, multi-agent, or tool-audio items
/// can always be replayed. `output_item_to_response_input` is the explicit
/// `ResponsesAudioInputItem` context; ambiguous callers remain conservative.
fn is_standard_conversation_item(item_type: &str) -> bool {
    matches!(
        item_type,
        "message"
            | "file_search_call"
            | "computer_call"
            | "computer_call_output"
            | "web_search_call"
            | "function_call"
            | "function_call_output"
            | "tool_search_call"
            | "tool_search_output"
            | "additional_tools"
            | "reasoning"
            | "compaction"
            | "image_generation_call"
            | "code_interpreter_call"
            | "shell_call"
            | "shell_call_output"
            | "apply_patch_call"
            | "apply_patch_call_output"
            | "mcp_list_tools"
            | "mcp_approval_request"
            | "mcp_approval_response"
            | "mcp_call"
            | "custom_tool_call_output"
            | "custom_tool_call"
            | "compaction_trigger"
            | "item_reference"
            | "program"
            | "program_output"
    )
}

fn is_replay_item(item_type: &str, context: ReplayContext) -> bool {
    if is_standard_conversation_item(item_type) {
        return true;
    }
    context == ReplayContext::Responses
        && matches!(
            item_type,
            "configuration_update"
                | "reasoning_deadline"
                | "current_time_reminder"
                | "clock_call"
                | "clock_call_output"
                | "video_metadata_call"
                | "video_metadata_call_output"
                | "video_read_call"
                | "video_read_call_output"
        )
}

/// Converts a sequence of output items without changing its length or order.
///
/// # Errors
///
/// Returns the first [`Error::InvalidOutputItem`] encountered. No partial result
/// is returned, so a malformed item cannot be silently omitted from a replay.
pub fn output_to_input_items(items: &[Value]) -> Result<Vec<Value>, Error> {
    output_to_input_items_with_context(items, ReplayContext::Conversation)
}

/// Converts a sequence using the Responses audio input union.
pub fn output_to_response_input_items(items: &[Value]) -> Result<Vec<Value>, Error> {
    output_to_input_items_with_context(items, ReplayContext::Responses)
}

fn output_to_input_items_with_context(
    items: &[Value],
    context: ReplayContext,
) -> Result<Vec<Value>, Error> {
    let converted = items
        .iter()
        .map(|item| match context {
            ReplayContext::Conversation => output_item_to_input(item),
            ReplayContext::Responses => output_item_to_response_input(item),
        })
        .collect::<Result<Vec<_>, _>>()?;
    ensure_compaction_trigger_final(&converted)?;
    Ok(converted)
}

fn ensure_compaction_trigger_final(items: &[Value]) -> Result<(), Error> {
    if let Some(index) = items
        .iter()
        .position(|item| item.get("type").and_then(Value::as_str) == Some("compaction_trigger"))
        && index + 1 != items.len()
    {
        return Err(output_error(
            "compaction_trigger",
            "must be the final input item",
        ));
    }
    Ok(())
}

fn output_error(item_type: &str, reason: impl Into<String>) -> Error {
    Error::InvalidOutputItem {
        item_type: item_type.to_owned(),
        reason: reason.into(),
    }
}

fn present_field<'a>(object: &'a Map<String, Value>, field: &str) -> Option<&'a Value> {
    object.get(field).filter(|value| !value.is_null())
}

fn required_string<'a>(
    object: &'a Map<String, Value>,
    field: &str,
    item_type: &str,
) -> Result<&'a str, Error> {
    present_field(object, field)
        .and_then(Value::as_str)
        .ok_or_else(|| output_error(item_type, format!("`{field}` must be a string")))
}

fn required_array<'a>(
    object: &'a Map<String, Value>,
    field: &str,
    item_type: &str,
) -> Result<&'a [Value], Error> {
    present_field(object, field)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| output_error(item_type, format!("`{field}` must be an array")))
}

#[derive(Clone, Copy)]
enum FieldKind {
    String,
    Array,
    Object,
    Boolean,
    Number,
    StringOrArray,
    ObjectOrString,
    NullableString,
    NullableArray,
    NullableObject,
    NullableNumber,
}

impl FieldKind {
    fn matches(self, value: &Value) -> bool {
        match self {
            Self::String => value.is_string(),
            Self::Array => value.is_array(),
            Self::Object => value.is_object(),
            Self::Boolean => value.is_boolean(),
            Self::Number => value.is_number(),
            Self::StringOrArray => value.is_string() || value.is_array(),
            Self::ObjectOrString => value.is_object() || value.is_string(),
            Self::NullableString => value.is_null() || value.is_string(),
            Self::NullableArray => value.is_null() || value.is_array(),
            Self::NullableObject => value.is_null() || value.is_object(),
            Self::NullableNumber => value.is_null() || value.is_number(),
        }
    }

    const fn allows_null(self) -> bool {
        matches!(
            self,
            Self::NullableString
                | Self::NullableArray
                | Self::NullableObject
                | Self::NullableNumber
        )
    }

    const fn expectation(self) -> &'static str {
        match self {
            Self::String => "a string",
            Self::Array => "an array",
            Self::Object => "an object",
            Self::Boolean => "a boolean",
            Self::Number => "a number",
            Self::StringOrArray => "a string or an array",
            Self::ObjectOrString => "an object or a string",
            Self::NullableString => "a string or null",
            Self::NullableArray => "an array or null",
            Self::NullableObject => "an object or null",
            Self::NullableNumber => "a number or null",
        }
    }
}

struct ItemSchema {
    fields: &'static [(&'static str, FieldKind)],
    required: &'static [&'static str],
}

fn project_fields(object: &Map<String, Value>, fields: &[&str]) -> Map<String, Value> {
    object
        .iter()
        .filter(|(key, _)| fields.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn project_schema(object: &Map<String, Value>, schema: &ItemSchema) -> Map<String, Value> {
    object
        .iter()
        .filter(|(key, value)| {
            schema.fields.iter().any(|(field, kind)| {
                key.as_str() == *field && (!value.is_null() || kind.allows_null())
            })
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn validate_schema(
    object: &Map<String, Value>,
    item_type: &str,
    schema: &ItemSchema,
) -> Result<(), Error> {
    for &(field, kind) in schema.fields {
        match object.get(field) {
            Some(Value::Null) if !kind.allows_null() => {
                let reason = if schema.required.contains(&field) {
                    format!("missing required `{field}`")
                } else {
                    format!("`{field}` must not be null")
                };
                return Err(output_error(item_type, reason));
            }
            Some(value) if !kind.matches(value) => {
                return Err(output_error(
                    item_type,
                    format!("`{field}` must be {}", kind.expectation()),
                ));
            }
            None if schema.required.contains(&field) => {
                return Err(output_error(
                    item_type,
                    format!("missing required `{field}`"),
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn convert_message(
    object: &Map<String, Value>,
    replay_context: ReplayContext,
) -> Result<Value, Error> {
    const ITEM_TYPE: &str = "message";
    validate_optional_string(object, "id", ITEM_TYPE, false)?;
    validate_string_enum(
        object,
        "status",
        ITEM_TYPE,
        &["in_progress", "completed", "incomplete"],
    )?;
    let role = required_string(object, "role", ITEM_TYPE)?;
    if !matches!(role, "user" | "assistant" | "system" | "developer") {
        return Err(output_error(
            ITEM_TYPE,
            "`role` is not a supported message role",
        ));
    }
    if let Some(phase) = present_field(object, "phase")
        && !matches!(phase.as_str(), Some("commentary" | "final_answer"))
    {
        return Err(output_error(ITEM_TYPE, "`phase` has an unsupported value"));
    }
    let content = present_field(object, "content")
        .ok_or_else(|| output_error(ITEM_TYPE, "missing required `content`"))?;
    let has_refusal = content.as_array().is_some_and(|parts| {
        parts
            .iter()
            .any(|part| part.get("type").and_then(Value::as_str) == Some("refusal"))
    });
    if has_refusal {
        return convert_output_message(object);
    }
    let content = match content {
        Value::String(_) => content.clone(),
        Value::Array(parts) => Value::Array(
            parts
                .iter()
                .enumerate()
                .map(|(index, part)| {
                    convert_content_part(
                        part,
                        &format!("message.content[{index}]"),
                        replay_context == ReplayContext::Responses && role == "user",
                        replay_context == ReplayContext::Responses && role == "user",
                        replay_context == ReplayContext::Responses && role == "user",
                    )
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        _ => {
            return Err(output_error(
                ITEM_TYPE,
                "`content` must be a string or an array",
            ));
        }
    };
    let mut converted = project_fields(object, &["type", "role", "content", "phase"]);
    converted.insert("content".to_owned(), content);
    if role != "assistant" {
        project_agent(object, ITEM_TYPE, &mut converted)?;
    }
    Ok(Value::Object(converted))
}

fn convert_refusal_part(object: &Map<String, Value>, location: &str) -> Result<Value, Error> {
    required_string(object, "refusal", location)?;
    Err(output_error(
        location,
        "refusal content requires a complete assistant output message for lossless replay",
    ))
}

fn required_integer_value<'a>(
    object: &'a Map<String, Value>,
    field: &str,
    location: &str,
) -> Result<&'a Value, Error> {
    let value = required_tool_value(object, field, location)?;
    if value.as_i64().is_some() || value.as_u64().is_some() {
        Ok(value)
    } else {
        Err(output_error(
            location,
            format!("`{field}` must be an integer"),
        ))
    }
}

fn validate_annotation(value: &Value, location: &str) -> Result<(), Error> {
    let annotation = value
        .as_object()
        .ok_or_else(|| output_error(location, "annotation must be an object"))?;
    match required_string(annotation, "type", location)? {
        "file_citation" => {
            required_string(annotation, "file_id", location)?;
            required_integer_value(annotation, "index", location)?;
            required_string(annotation, "filename", location)?;
        }
        "url_citation" => {
            required_string(annotation, "url", location)?;
            required_integer_value(annotation, "start_index", location)?;
            required_integer_value(annotation, "end_index", location)?;
            required_string(annotation, "title", location)?;
        }
        "container_file_citation" => {
            required_string(annotation, "container_id", location)?;
            required_string(annotation, "file_id", location)?;
            required_integer_value(annotation, "start_index", location)?;
            required_integer_value(annotation, "end_index", location)?;
            required_string(annotation, "filename", location)?;
        }
        "file_path" => {
            required_string(annotation, "file_id", location)?;
            required_integer_value(annotation, "index", location)?;
        }
        annotation_type => {
            return Err(output_error(
                location,
                format!("`type` has an unsupported annotation value `{annotation_type}`"),
            ));
        }
    }
    Ok(())
}

fn validate_integer_array(value: &Value, location: &str) -> Result<(), Error> {
    let values = value
        .as_array()
        .ok_or_else(|| output_error(location, "`bytes` must be an array"))?;
    for (index, value) in values.iter().enumerate() {
        if value.as_i64().is_none() && value.as_u64().is_none() {
            return Err(output_error(
                location,
                format!("`bytes[{index}]` must be an integer"),
            ));
        }
    }
    Ok(())
}

fn validate_top_logprob(value: &Value, location: &str) -> Result<(), Error> {
    let logprob = value
        .as_object()
        .ok_or_else(|| output_error(location, "top log probability must be an object"))?;
    required_string(logprob, "token", location)?;
    if !required_tool_value(logprob, "logprob", location)?.is_number() {
        return Err(output_error(location, "`logprob` must be a number"));
    }
    validate_integer_array(required_tool_value(logprob, "bytes", location)?, location)
}

fn validate_logprob(value: &Value, location: &str) -> Result<(), Error> {
    let logprob = value
        .as_object()
        .ok_or_else(|| output_error(location, "log probability must be an object"))?;
    required_string(logprob, "token", location)?;
    if !required_tool_value(logprob, "logprob", location)?.is_number() {
        return Err(output_error(location, "`logprob` must be a number"));
    }
    validate_integer_array(required_tool_value(logprob, "bytes", location)?, location)?;
    for (index, top) in required_array(logprob, "top_logprobs", location)?
        .iter()
        .enumerate()
    {
        validate_top_logprob(top, &format!("{location}.top_logprobs[{index}]"))?;
    }
    Ok(())
}

fn convert_output_message(object: &Map<String, Value>) -> Result<Value, Error> {
    const ITEM_TYPE: &str = "message";
    if object.get("type").and_then(Value::as_str) != Some("message") {
        return Err(output_error(
            ITEM_TYPE,
            "refusal content requires a typed output message",
        ));
    }
    if present_field(object, "id").is_none() || present_field(object, "status").is_none() {
        return Err(output_error(
            ITEM_TYPE,
            "refusal content requires a complete assistant output message with `id` and `status`",
        ));
    }
    required_string(object, "id", ITEM_TYPE)?;
    let role = required_string(object, "role", ITEM_TYPE)?;
    if role != "assistant" {
        return Err(output_error(
            ITEM_TYPE,
            "refusal content is only replayable in an assistant output message",
        ));
    }
    let status = required_string(object, "status", ITEM_TYPE)?;
    if !matches!(status, "in_progress" | "completed" | "incomplete") {
        return Err(output_error(ITEM_TYPE, "`status` has an unsupported value"));
    }
    if let Some(phase) = present_field(object, "phase")
        && !matches!(phase.as_str(), Some("commentary" | "final_answer"))
    {
        return Err(output_error(ITEM_TYPE, "`phase` has an unsupported value"));
    }
    let content = present_field(object, "content")
        .and_then(Value::as_array)
        .ok_or_else(|| output_error(ITEM_TYPE, "`content` must be an array"))?;
    for (index, part) in content.iter().enumerate() {
        let location = format!("message.content[{index}]");
        let part = part
            .as_object()
            .ok_or_else(|| output_error(&location, "content part must be an object"))?;
        match part.get("type").and_then(Value::as_str) {
            Some("output_text") => {
                required_string(part, "text", &location)?;
                // OutputMessage preserves these parts verbatim, so validate the
                // complete element shapes rather than silently dropping metadata.
                for (index, annotation) in required_array(part, "annotations", &location)?
                    .iter()
                    .enumerate()
                {
                    validate_annotation(annotation, &format!("{location}.annotations[{index}]"))?;
                }
                for (index, logprob) in required_array(part, "logprobs", &location)?
                    .iter()
                    .enumerate()
                {
                    validate_logprob(logprob, &format!("{location}.logprobs[{index}]"))?;
                }
            }
            Some("refusal") => {
                required_string(part, "refusal", &location)?;
            }
            _ => {
                return Err(output_error(
                    &location,
                    "output message content must be `output_text` or `refusal`",
                ));
            }
        }
    }
    let mut converted = project_fields(
        object,
        &["type", "id", "role", "content", "phase", "status"],
    );
    project_agent(object, ITEM_TYPE, &mut converted)?;
    Ok(Value::Object(converted))
}

fn convert_content_part(
    part: &Value,
    location: &str,
    allow_audio: bool,
    param_schema: bool,
    allow_video_reference: bool,
) -> Result<Value, Error> {
    let object = part
        .as_object()
        .ok_or_else(|| output_error(location, "content part must be an object"))?;
    let part_type = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| output_error(location, "content part `type` must be a string"))?;
    match part_type {
        "output_text" | "input_text" => {
            convert_text_part(object, "input_text", location, param_schema)
        }
        "output_image" | "input_image" => convert_image_part(object, location, param_schema),
        "input_video_reference" if allow_video_reference => {
            convert_video_reference_part(object, location, param_schema)
        }
        "input_video_reference" => Err(output_error(
            location,
            "video references require a Responses user-message context",
        )),
        "input_audio" if allow_audio => convert_audio_part(object, location, param_schema),
        "output_audio" => Err(output_error(
            location,
            "output_audio is not valid in a Responses input message or tool output",
        )),
        "input_audio" => Err(output_error(
            location,
            "audio requires a Responses user-message or tool-output context",
        )),
        "output_file" | "input_file" => convert_file_part(object, location, param_schema),
        "refusal" => convert_refusal_part(object, location),
        _ => Err(output_error(
            location,
            format!("unsupported content type `{part_type}`"),
        )),
    }
}

fn convert_function_output_part(
    part: &Value,
    location: &str,
    allow_audio: bool,
) -> Result<Value, Error> {
    if !allow_audio
        && matches!(
            part.get("type").and_then(Value::as_str),
            Some("input_audio" | "output_audio")
        )
    {
        return Err(output_error(
            location,
            "function call output audio is not valid in ConversationInputItem",
        ));
    }
    // Function outputs use the parameter content schemas in both unions, but
    // video references are valid only in Responses user messages.
    convert_content_part(part, location, allow_audio, true, false)
}

fn convert_video_reference_part(
    object: &Map<String, Value>,
    location: &str,
    param_schema: bool,
) -> Result<Value, Error> {
    if object.keys().any(|field| {
        !matches!(
            field.as_str(),
            "type" | "execution" | "video_id" | "file_id" | "prompt_cache_breakpoint"
        )
    }) {
        return Err(output_error(
            location,
            "video reference contains an unsupported field",
        ));
    }
    let execution = required_string(object, "execution", location)?;
    if !matches!(execution, "client" | "server") {
        return Err(output_error(
            location,
            "`execution` must be `client` or `server`",
        ));
    }
    let (required, forbidden) = if execution == "server" {
        ("file_id", "video_id")
    } else {
        ("video_id", "file_id")
    };
    if object.contains_key(forbidden) {
        return Err(output_error(
            location,
            format!("`{forbidden}` is not valid for `{execution}` execution"),
        ));
    }
    let source = required_string(object, required, location)?;
    if source.is_empty() {
        return Err(output_error(
            location,
            format!("`{required}` must be a non-empty string"),
        ));
    }
    if source.len() > 64 {
        return Err(output_error(
            location,
            format!("`{required}` must be at most 64 UTF-8 bytes"),
        ));
    }
    if execution == "server"
        && !source.strip_prefix("file").is_some_and(|suffix| {
            suffix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        })
    {
        return Err(output_error(
            location,
            "server `file_id` must match `^file[a-zA-Z0-9_-]*$`",
        ));
    }
    let mut converted = Map::new();
    converted.insert("type".to_owned(), "input_video_reference".into());
    converted.insert("execution".to_owned(), execution.into());
    converted.insert(required.to_owned(), source.into());
    copy_prompt_cache_breakpoint(object, &mut converted, location, param_schema)?;
    Ok(Value::Object(converted))
}

fn convert_agent_content_part(part: &Value, location: &str) -> Result<Value, Error> {
    let object = part
        .as_object()
        .ok_or_else(|| output_error(location, "agent message content part must be an object"))?;
    let part_type = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| output_error(location, "content part `type` must be a string"))?;
    match part_type {
        "input_text" | "output_text" | "text" | "summary_text" | "reasoning_text" => {
            convert_text_part(object, "input_text", location, false)
        }
        "refusal" => convert_refusal_part(object, location),
        "input_image" | "computer_screenshot" => convert_image_part(object, location, false),
        "encrypted_content" => {
            let encrypted = required_string(object, "encrypted_content", location)?;
            Ok(json!({"type": "encrypted_content", "encrypted_content": encrypted}))
        }
        "input_file" => Err(output_error(
            location,
            "agent message input_file content has no lossless input equivalent",
        )),
        _ => Err(output_error(
            location,
            format!("unsupported agent message content type `{part_type}`"),
        )),
    }
}

fn convert_multi_agent_output_part(part: &Value, location: &str) -> Result<Value, Error> {
    let object = part
        .as_object()
        .ok_or_else(|| output_error(location, "multi-agent output part must be an object"))?;
    let part_type = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| output_error(location, "output part `type` must be a string"))?;
    if part_type != "output_text" {
        return Err(output_error(
            location,
            format!("expected `output_text`, found `{part_type}`"),
        ));
    }
    convert_text_part(object, "output_text", location, false)
}

fn validate_prompt_cache_breakpoint(value: &Value, location: &str) -> Result<(), Error> {
    if value.is_null() {
        return Ok(());
    }
    let breakpoint = value.as_object().ok_or_else(|| {
        output_error(
            location,
            "`prompt_cache_breakpoint` must be an object or null",
        )
    })?;
    let mode = required_string(breakpoint, "mode", location)?;
    if mode != "explicit" {
        return Err(output_error(
            location,
            "`prompt_cache_breakpoint.mode` must be `explicit`",
        ));
    }
    if let Some(ttl) = breakpoint.get("ttl") {
        let ttl = ttl.as_str().ok_or_else(|| {
            output_error(location, "`prompt_cache_breakpoint.ttl` must be a string")
        })?;
        if !matches!(ttl, "30m" | "12h") {
            return Err(output_error(
                location,
                "`prompt_cache_breakpoint.ttl` must be `30m` or `12h`",
            ));
        }
    }
    Ok(())
}

fn copy_prompt_cache_breakpoint(
    object: &Map<String, Value>,
    converted: &mut Map<String, Value>,
    location: &str,
    param_schema: bool,
) -> Result<(), Error> {
    if let Some(value) = object.get("prompt_cache_breakpoint") {
        if value.is_null() && !param_schema {
            return Err(output_error(
                location,
                "`prompt_cache_breakpoint` must be an object",
            ));
        }
        validate_prompt_cache_breakpoint(value, location)?;
        converted.insert("prompt_cache_breakpoint".to_owned(), value.clone());
    }
    Ok(())
}

fn convert_text_part(
    object: &Map<String, Value>,
    input_type: &str,
    location: &str,
    param_schema: bool,
) -> Result<Value, Error> {
    let text = required_string(object, "text", location)?;
    let mut converted = Map::new();
    converted.insert("type".to_owned(), input_type.into());
    converted.insert("text".to_owned(), text.into());
    copy_prompt_cache_breakpoint(object, &mut converted, location, param_schema)?;
    Ok(Value::Object(converted))
}

fn convert_image_part(
    object: &Map<String, Value>,
    location: &str,
    param_schema: bool,
) -> Result<Value, Error> {
    let image_url = present_field(object, "image_url");
    let legacy_url = present_field(object, "url");
    if image_url.is_some() && legacy_url.is_some() {
        return Err(output_error(
            location,
            "image has both `image_url` and output-only `url` sources",
        ));
    }
    let image_url = image_url.or(legacy_url);
    let file_id = present_field(object, "file_id");
    let mut converted = Map::new();
    converted.insert("type".to_owned(), "input_image".into());
    match (image_url, file_id) {
        (Some(_), Some(_)) => {
            return Err(output_error(
                location,
                "image must have exactly one of `image_url` or `file_id`",
            ));
        }
        (Some(value), None) => {
            if value.as_str().is_none_or(str::is_empty) {
                return Err(output_error(
                    location,
                    "`image_url` must be a non-empty string",
                ));
            }
            converted.insert("image_url".to_owned(), value.clone());
        }
        (None, Some(value)) => {
            if value.as_str().is_none_or(str::is_empty) {
                return Err(output_error(
                    location,
                    "`file_id` must be a non-empty string",
                ));
            }
            converted.insert("file_id".to_owned(), value.clone());
        }
        (None, None) => {
            return Err(output_error(
                location,
                "image has no replayable `image_url` or `file_id` source",
            ));
        }
    }
    if let Some(detail) = object.get("detail") {
        if detail.is_null() {
            if !param_schema {
                return Err(output_error(location, "`detail` must be a string"));
            }
            // The parameter form of input_image explicitly permits a null detail.
            converted.insert("detail".to_owned(), Value::Null);
        } else {
            let detail = detail
                .as_str()
                .ok_or_else(|| output_error(location, "`detail` must be a string or null"))?;
            if !matches!(detail, "auto" | "low" | "high" | "original") {
                return Err(output_error(location, "`detail` has an unsupported value"));
            }
            converted.insert("detail".to_owned(), detail.into());
        }
    }
    if !converted.contains_key("detail") {
        // Only an omitted detail gets the API default; an explicit null is data.
        converted.insert("detail".to_owned(), "auto".into());
    }
    copy_prompt_cache_breakpoint(object, &mut converted, location, param_schema)?;
    Ok(Value::Object(converted))
}

#[allow(clippy::too_many_lines)]
fn convert_audio_part(
    object: &Map<String, Value>,
    location: &str,
    param_schema: bool,
) -> Result<Value, Error> {
    if object.contains_key("audio_url") && object.contains_key("file_id") {
        return Err(output_error(
            location,
            "audio must have exactly one of `audio_url` or `file_id`",
        ));
    }
    for field in ["audio_url", "file_id"] {
        if object.get(field) == Some(&Value::Null) {
            return Err(output_error(
                location,
                format!("`{field}` must be a string"),
            ));
        }
    }
    if let Some(nested) = present_field(object, "input_audio") {
        if object.contains_key("data")
            || object.contains_key("audio_url")
            || object.contains_key("file_id")
        {
            return Err(output_error(
                location,
                "audio has conflicting inline and nested sources",
            ));
        }
        let nested = nested
            .as_object()
            .ok_or_else(|| output_error(location, "`input_audio` must be an object"))?;
        if present_field(nested, "audio_url").is_some()
            || present_field(nested, "file_id").is_some()
        {
            return convert_audio_part(nested, location, param_schema);
        }
        let data = required_string(nested, "data", location)?;
        let format = required_string(nested, "format", location)?;
        let converted = inline_audio(data, format, location)?;
        let Value::Object(mut converted) = converted else {
            unreachable!("inline audio conversion returns an object")
        };
        copy_prompt_cache_breakpoint(object, &mut converted, location, param_schema)?;
        return Ok(Value::Object(converted));
    }

    let audio_url = present_field(object, "audio_url");
    let file_id = present_field(object, "file_id");
    if audio_url.is_some() || file_id.is_some() {
        if object.contains_key("data") || (audio_url.is_some() && file_id.is_some()) {
            return Err(output_error(
                location,
                "audio must have exactly one replayable source",
            ));
        }
        let (field, value) = match (audio_url, file_id) {
            (Some(value), None) => ("audio_url", value),
            (None, Some(value)) => ("file_id", value),
            _ => unreachable!("the source presence was checked above"),
        };
        let source = value
            .as_str()
            .filter(|source| !source.is_empty())
            .ok_or_else(|| {
                output_error(location, format!("`{field}` must be a non-empty string"))
            })?;
        if field == "audio_url" && !source.starts_with("data:audio/") {
            return Err(output_error(
                location,
                "`audio_url` must be an inline audio data URL",
            ));
        }
        let expected_format = if field == "audio_url" {
            Some(
                audio_format_for_data_url(source)
                    .ok_or_else(|| output_error(location, "unsupported inline audio data URL"))?,
            )
        } else {
            None
        };
        if expected_format == Some("audio/pcm") && present_field(object, "format").is_none() {
            return Err(output_error(
                location,
                "raw PCM audio requires a format object",
            ));
        }
        let mut converted = Map::new();
        converted.insert("type".to_owned(), "input_audio".into());
        converted.insert(field.to_owned(), value.clone());
        if let Some(format) = object.get("format") {
            let format = normalize_audio_format(format, location)?;
            if let Some(expected) = expected_format
                && format.get("type").and_then(Value::as_str) != Some(expected)
            {
                return Err(output_error(
                    location,
                    "audio `format` does not match `audio_url`",
                ));
            }
            converted.insert("format".to_owned(), format);
        }
        copy_prompt_cache_breakpoint(object, &mut converted, location, param_schema)?;
        return Ok(Value::Object(converted));
    }

    let data = required_string(object, "data", location)?;
    let format = required_string(object, "format", location)?;
    let converted = inline_audio(data, format, location)?;
    let Value::Object(mut converted) = converted else {
        unreachable!("inline audio conversion returns an object")
    };
    copy_prompt_cache_breakpoint(object, &mut converted, location, param_schema)?;
    Ok(Value::Object(converted))
}

fn audio_format_for_data_url(url: &str) -> Option<&'static str> {
    let (media, payload) = url.split_once(";base64,")?;
    if payload.is_empty() {
        return None;
    }
    let mime = media.strip_prefix("data:")?.split(';').next()?;
    match mime {
        "audio/pcm" => Some("audio/pcm"),
        "audio/wav" | "audio/wave" | "audio/x-wav" => Some("audio/wav"),
        "audio/mpeg" | "audio/mp3" => Some("audio/mpeg"),
        "audio/m4a" | "audio/x-m4a" | "audio/mp4" => Some("audio/mp4"),
        "audio/webm" => Some("audio/webm"),
        "audio/ogg" => Some("audio/ogg"),
        _ => None,
    }
}

fn normalize_audio_format(value: &Value, location: &str) -> Result<Value, Error> {
    match value {
        Value::Object(format) => {
            if format
                .keys()
                .any(|field| !matches!(field.as_str(), "type" | "sample_rate"))
            {
                return Err(output_error(
                    location,
                    "audio `format` contains an unsupported field",
                ));
            }
            let format_type = required_string(format, "type", location)?;
            let sample_rate = format.get("sample_rate");
            match format_type {
                "audio/pcm" => {
                    let Some(sample_rate) = sample_rate else {
                        return Err(output_error(
                            location,
                            "raw PCM audio requires `format.sample_rate`",
                        ));
                    };
                    let valid = sample_rate
                        .as_u64()
                        .is_some_and(|rate| (8_000..=48_000).contains(&rate))
                        || sample_rate
                            .as_i64()
                            .is_some_and(|rate| (8_000..=48_000).contains(&rate));
                    if !valid {
                        return Err(output_error(
                            location,
                            "raw PCM `format.sample_rate` must be an integer from 8000 through 48000",
                        ));
                    }
                }
                "audio/wav" | "audio/mpeg" | "audio/mp4" | "audio/webm" | "audio/ogg" => {
                    if sample_rate.is_some() {
                        return Err(output_error(
                            location,
                            "encoded audio `format` must omit `sample_rate`",
                        ));
                    }
                }
                _ => {
                    return Err(output_error(
                        location,
                        "audio `format.type` has an unsupported value",
                    ));
                }
            }
            Ok(value.clone())
        }
        Value::String(format) => {
            let format_type = match format.as_str() {
                "wav" | "audio/wav" => "audio/wav",
                "mp3" | "mpeg" | "audio/mpeg" => "audio/mpeg",
                _ => {
                    return Err(output_error(
                        location,
                        "audio `format` must be an object or a supported legacy string",
                    ));
                }
            };
            Ok(json!({"type": format_type}))
        }
        _ => Err(output_error(
            location,
            "audio `format` must be an object or a supported legacy string",
        )),
    }
}

fn inline_audio(data: &str, format: &str, location: &str) -> Result<Value, Error> {
    let mime = match format {
        "wav" | "audio/wav" => "audio/wav",
        "mp3" | "mpeg" | "audio/mpeg" => "audio/mpeg",
        _ => {
            return Err(output_error(
                location,
                "inline audio `format` must be `mp3` or `wav`",
            ));
        }
    };
    let format = normalize_audio_format(&json!(format), location)?;
    Ok(json!({
        "type": "input_audio",
        "audio_url": format!("data:{mime};base64,{data}"),
        "format": format
    }))
}

fn convert_file_part(
    object: &Map<String, Value>,
    location: &str,
    param_schema: bool,
) -> Result<Value, Error> {
    // InputFileContent makes these fields non-nullable; InputFileContentParam
    // explicitly permits null. Do not silently discard either kind of null.
    for field in ["file_data", "file_url", "filename"] {
        if object.get(field) == Some(&Value::Null) && !param_schema {
            return Err(output_error(
                location,
                format!("`{field}` must be a string"),
            ));
        }
    }
    let file_id = present_field(object, "file_id");
    let file_data = present_field(object, "file_data");
    let file_url = present_field(object, "file_url");
    let source_count = [file_id, file_data, file_url].into_iter().flatten().count();
    if source_count != 1 {
        return Err(output_error(
            location,
            "file must have exactly one of `file_id`, `file_data`, or `file_url`",
        ));
    }
    let mut converted = Map::new();
    converted.insert("type".to_owned(), "input_file".into());
    for (field, value) in [
        ("file_id", file_id),
        ("file_data", file_data),
        ("file_url", file_url),
    ] {
        if let Some(value) = value {
            if value.as_str().is_none_or(str::is_empty) {
                return Err(output_error(
                    location,
                    format!("`{field}` must be a non-empty string"),
                ));
            }
            converted.insert(field.to_owned(), value.clone());
        } else if object.contains_key(field) && (param_schema || field == "file_id") {
            converted.insert(field.to_owned(), Value::Null);
        }
    }
    if let Some(filename) = object.get("filename") {
        if filename.is_null() {
            converted.insert("filename".to_owned(), Value::Null);
        } else {
            let filename = filename
                .as_str()
                .ok_or_else(|| output_error(location, "`filename` must be a string"))?;
            converted.insert("filename".to_owned(), filename.into());
        }
    }
    if let Some(detail) = object.get("detail") {
        let detail = detail
            .as_str()
            .ok_or_else(|| output_error(location, "`detail` must be a string"))?;
        if !matches!(detail, "auto" | "low" | "high") {
            return Err(output_error(location, "`detail` has an unsupported value"));
        }
        converted.insert("detail".to_owned(), detail.into());
    }
    copy_prompt_cache_breakpoint(object, &mut converted, location, param_schema)?;
    Ok(Value::Object(converted))
}

fn convert_reasoning(object: &Map<String, Value>) -> Result<Value, Error> {
    const ITEM_TYPE: &str = "reasoning";
    let schema = ItemSchema {
        fields: &[
            ("type", FieldKind::String),
            ("id", FieldKind::String),
            ("summary", FieldKind::Array),
            ("content", FieldKind::Array),
            ("encrypted_content", FieldKind::NullableString),
            ("status", FieldKind::String),
        ],
        required: &["id", "summary"],
    };
    validate_schema(object, ITEM_TYPE, &schema)?;
    validate_special_item(object, ITEM_TYPE)?;
    let mut converted = project_schema(object, &schema);
    project_agent(object, ITEM_TYPE, &mut converted)?;
    if let Some(summary) = present_field(object, "summary") {
        converted.insert(
            "summary".to_owned(),
            convert_reasoning_parts(summary, ITEM_TYPE, "summary", "summary_text")?,
        );
    }
    if let Some(content) = present_field(object, "content") {
        converted.insert(
            "content".to_owned(),
            convert_reasoning_parts(content, ITEM_TYPE, "content", "reasoning_text")?,
        );
    }
    Ok(Value::Object(converted))
}

fn convert_reasoning_parts(
    value: &Value,
    item_type: &str,
    field: &str,
    expected_type: &str,
) -> Result<Value, Error> {
    let parts = value
        .as_array()
        .ok_or_else(|| output_error(item_type, format!("`{field}` must be an array")))?;
    let mut converted = Vec::with_capacity(parts.len());
    for (index, part) in parts.iter().enumerate() {
        let location = format!("reasoning.{field}[{index}]");
        let object = part
            .as_object()
            .ok_or_else(|| output_error(&location, "reasoning part must be an object"))?;
        let part_type = object
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| output_error(&location, "reasoning part `type` must be a string"))?;
        if part_type != expected_type {
            return Err(output_error(
                &location,
                format!("expected `{expected_type}`, found `{part_type}`"),
            ));
        }
        let text = required_string(object, "text", &location)?;
        converted.push(json!({"type": expected_type, "text": text}));
    }
    Ok(Value::Array(converted))
}

fn project_agent(
    object: &Map<String, Value>,
    item_type: &str,
    converted: &mut Map<String, Value>,
) -> Result<(), Error> {
    if let Some(agent) = object.get("agent") {
        if agent.is_null() {
            converted.insert("agent".to_owned(), Value::Null);
            return Ok(());
        }
        let agent_object = agent
            .as_object()
            .ok_or_else(|| output_error(item_type, "`agent` must be an object"))?;
        required_string(agent_object, "agent_name", item_type)?;
        converted.insert("agent".to_owned(), agent.clone());
    }
    Ok(())
}

fn convert_structured_item(
    object: &Map<String, Value>,
    item_type: &str,
    schema: &ItemSchema,
    replay_context: ReplayContext,
) -> Result<Value, Error> {
    validate_schema(object, item_type, schema)?;
    let mut converted = project_schema(object, schema);
    project_agent(object, item_type, &mut converted)?;
    match item_type {
        "function_call_output" | "custom_tool_call_output" => {
            if let Some(Value::Array(parts)) = object.get("output") {
                let parts = parts
                    .iter()
                    .enumerate()
                    .map(|(index, part)| {
                        let location = format!("{item_type}.output[{index}]");
                        if item_type == "function_call_output" {
                            convert_function_output_part(
                                part,
                                &location,
                                replay_context == ReplayContext::Responses,
                            )
                        } else {
                            convert_content_part(
                                part,
                                &location,
                                replay_context == ReplayContext::Responses,
                                replay_context == ReplayContext::Responses,
                                false,
                            )
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                converted.insert("output".to_owned(), Value::Array(parts));
            }
        }
        "agent_message" => {
            let content = required_array(object, "content", item_type)?
                .iter()
                .enumerate()
                .map(|(index, part)| {
                    convert_agent_content_part(part, &format!("agent_message.content[{index}]"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            converted.insert("content".to_owned(), Value::Array(content));
        }
        "multi_agent_call_output" => {
            let output = required_array(object, "output", item_type)?
                .iter()
                .enumerate()
                .map(|(index, part)| {
                    convert_multi_agent_output_part(
                        part,
                        &format!("multi_agent_call_output.output[{index}]"),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            converted.insert("output".to_owned(), Value::Array(output));
        }
        "file_search_call" => {
            for (index, query) in required_array(object, "queries", item_type)?
                .iter()
                .enumerate()
            {
                if !query.is_string() {
                    return Err(output_error(
                        item_type,
                        format!("`queries[{index}]` must be a string"),
                    ));
                }
            }
        }
        "additional_tools" => {
            if required_string(object, "role", item_type)? != "developer" {
                return Err(output_error(
                    item_type,
                    "`role` must be `developer` for replay",
                ));
            }
            for (index, tool) in required_array(object, "tools", item_type)?
                .iter()
                .enumerate()
            {
                validate_tool_definition(tool, &format!("additional_tools.tools[{index}]"), false)?;
            }
        }
        _ => {}
    }
    if item_type == "custom_tool_call_output" {
        validate_custom_tool_output_status(object, &mut converted, replay_context)?;
    }
    validate_special_item(object, item_type)?;
    Ok(Value::Object(converted))
}

fn validate_string_enum(
    object: &Map<String, Value>,
    field: &str,
    item_type: &str,
    allowed: &[&str],
) -> Result<(), Error> {
    if let Some(value) = object.get(field) {
        let value = value
            .as_str()
            .ok_or_else(|| output_error(item_type, format!("`{field}` must be a string")))?;
        if !allowed.contains(&value) {
            return Err(output_error(
                item_type,
                format!("`{field}` has an unsupported value `{value}`"),
            ));
        }
    }
    Ok(())
}

fn validate_nullable_string_enum(
    object: &Map<String, Value>,
    field: &str,
    item_type: &str,
    allowed: &[&str],
) -> Result<(), Error> {
    if object.get(field) == Some(&Value::Null) {
        return Ok(());
    }
    validate_string_enum(object, field, item_type, allowed)
}

fn validate_execution(object: &Map<String, Value>, item_type: &str) -> Result<(), Error> {
    validate_string_enum(object, "execution", item_type, &["server", "client"])
}

fn required_tool_value<'a>(
    object: &'a Map<String, Value>,
    field: &str,
    location: &str,
) -> Result<&'a Value, Error> {
    object
        .get(field)
        .filter(|value| !value.is_null())
        .ok_or_else(|| output_error(location, format!("missing required `{field}`")))
}

#[allow(clippy::too_many_lines)]
fn validate_tool_definition(tool: &Value, location: &str, nested: bool) -> Result<(), Error> {
    let tool = tool
        .as_object()
        .ok_or_else(|| output_error(location, "tool must be an object"))?;
    let tool_type = tool
        .get("type")
        .and_then(Value::as_str)
        .filter(|tool_type| !tool_type.is_empty())
        .ok_or_else(|| output_error(location, "tool `type` must be a non-empty string"))?;
    match tool_type {
        "function" => {
            required_string(tool, "name", location)?;
            if !nested {
                for field in ["strict", "parameters"] {
                    if !tool.contains_key(field) {
                        return Err(output_error(
                            location,
                            format!("missing required `{field}`"),
                        ));
                    }
                }
            }
            if let Some(strict) = tool.get("strict")
                && !strict.is_null()
                && !strict.is_boolean()
            {
                return Err(output_error(location, "`strict` must be a boolean or null"));
            }
            if let Some(parameters) = tool.get("parameters")
                && !parameters.is_null()
                && !parameters.is_object()
            {
                return Err(output_error(
                    location,
                    "`parameters` must be an object or null",
                ));
            }
        }
        "file_search" if !nested => {
            let ids = required_tool_value(tool, "vector_store_ids", location)?
                .as_array()
                .ok_or_else(|| output_error(location, "`vector_store_ids` must be an array"))?;
            for (index, id) in ids.iter().enumerate() {
                if !id.is_string() {
                    return Err(output_error(
                        location,
                        format!("`vector_store_ids[{index}]` must be a string"),
                    ));
                }
            }
        }
        "computer_use_preview" if !nested => {
            let environment = required_string(tool, "environment", location)?;
            if !matches!(
                environment,
                "windows" | "mac" | "linux" | "ubuntu" | "browser"
            ) {
                return Err(output_error(
                    location,
                    "`environment` has an unsupported value",
                ));
            }
            for field in ["display_width", "display_height"] {
                required_integer_value(tool, field, location)?;
            }
        }
        "mcp" if !nested => {
            required_string(tool, "server_label", location)?;
        }
        "code_interpreter" if !nested => {
            let container = required_tool_value(tool, "container", location)?;
            if let Some(container) = container.as_object() {
                if required_string(container, "type", location)? != "auto" {
                    return Err(output_error(
                        location,
                        "code interpreter container object `type` must be `auto`",
                    ));
                }
            } else if !container.is_string() {
                return Err(output_error(
                    location,
                    "`container` must be a string or an object",
                ));
            }
        }
        "custom" => {
            required_string(tool, "name", location)?;
        }
        "namespace" if !nested => {
            required_string(tool, "name", location)?;
            required_string(tool, "description", location)?;
            let tools = required_tool_value(tool, "tools", location)?
                .as_array()
                .ok_or_else(|| output_error(location, "`tools` must be an array"))?;
            if tools.is_empty() {
                return Err(output_error(
                    location,
                    "namespace `tools` must not be empty",
                ));
            }
            for (index, nested_tool) in tools.iter().enumerate() {
                let nested_location = format!("tools[{index}]");
                let nested_type =
                    nested_tool
                        .get("type")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            output_error(&nested_location, "nested tool `type` must be a string")
                        })?;
                if !matches!(nested_type, "function" | "custom") {
                    return Err(output_error(
                        &nested_location,
                        "namespace tools must be function or custom tools",
                    ));
                }
                validate_tool_definition(nested_tool, &nested_location, true)?;
            }
        }
        "computer"
        | "web_search"
        | "web_search_2025_08_26"
        | "programmatic_tool_calling"
        | "image_generation"
        | "shell"
        | "tool_search"
        | "web_search_preview"
        | "web_search_preview_2025_03_11"
        | "apply_patch"
            if !nested => {}
        _ if nested => {
            return Err(output_error(location, "unsupported nested tool type"));
        }
        _ => {
            return Err(output_error(
                location,
                format!("unsupported tool type `{tool_type}`"),
            ));
        }
    }
    Ok(())
}

fn validate_tool_search_output(object: &Map<String, Value>, item_type: &str) -> Result<(), Error> {
    for (index, tool) in required_array(object, "tools", item_type)?
        .iter()
        .enumerate()
    {
        validate_tool_definition(tool, &format!("tools[{index}]"), false)?;
    }
    Ok(())
}

fn validate_video_source(object: &Map<String, Value>, item_type: &str) -> Result<(), Error> {
    validate_execution(object, item_type)?;
    let execution = required_string(object, "execution", item_type)?;
    let (required, forbidden) = if execution == "server" {
        ("file_id", "video_id")
    } else {
        ("video_id", "file_id")
    };
    let source = required_string(object, required, item_type)?;
    if source.is_empty() || source.len() > 64 {
        return Err(output_error(
            item_type,
            format!("`{required}` must contain 1 through 64 UTF-8 bytes"),
        ));
    }
    if present_field(object, forbidden).is_some() {
        return Err(output_error(
            item_type,
            format!("`{forbidden}` cannot be set for `{execution}` execution"),
        ));
    }
    Ok(())
}

fn validate_video_read_call(object: &Map<String, Value>) -> Result<(), Error> {
    const ITEM_TYPE: &str = "video_read_call";
    validate_video_source(object, ITEM_TYPE)?;
    if required_string(object, "status", ITEM_TYPE)? != "completed" {
        return Err(output_error(
            ITEM_TYPE,
            "only completed video read calls can be replayed",
        ));
    }
    let mut modalities = Vec::new();
    for (index, modality) in required_array(object, "modalities", ITEM_TYPE)?
        .iter()
        .enumerate()
    {
        let modality = modality.as_str().ok_or_else(|| {
            output_error(ITEM_TYPE, format!("`modalities[{index}]` must be a string"))
        })?;
        if !matches!(modality, "frames" | "audio") || modalities.contains(&modality) {
            return Err(output_error(
                ITEM_TYPE,
                format!("`modalities[{index}]` has an invalid or duplicate value"),
            ));
        }
        modalities.push(modality);
    }
    if modalities.is_empty() {
        return Err(output_error(ITEM_TYPE, "`modalities` must not be empty"));
    }
    if modalities.contains(&"frames") && present_field(object, "frames").is_none() {
        return Err(output_error(
            ITEM_TYPE,
            "`frames` is required when `modalities` contains `frames`",
        ));
    }
    if let Some(frames) = object.get("frames")
        && !frames.is_null()
    {
        let frames = frames
            .as_object()
            .ok_or_else(|| output_error(ITEM_TYPE, "`frames` must be an object or null"))?;
        let fps = required_video_value(frames, "fps", ITEM_TYPE)?
            .as_f64()
            .ok_or_else(|| output_error(ITEM_TYPE, "`frames.fps` must be a number"))?;
        if fps <= 0.0 {
            return Err(output_error(ITEM_TYPE, "`frames.fps` must be positive"));
        }
    }
    if let Some(start) = object.get("start_seconds")
        && start.as_f64().is_none_or(|seconds| seconds < 0.0)
    {
        return Err(output_error(
            ITEM_TYPE,
            "`start_seconds` must be non-negative",
        ));
    }
    if let Some(end) = object.get("end_seconds")
        && end.as_f64().is_none_or(|seconds| seconds <= 0.0)
    {
        return Err(output_error(ITEM_TYPE, "`end_seconds` must be positive"));
    }
    if let Some(compression) = object.get("compression")
        && !compression.is_null()
        && compression
            .as_f64()
            .is_none_or(|value| !(0.0..=1.0).contains(&value))
    {
        return Err(output_error(
            ITEM_TYPE,
            "`compression` must be between 0 and 1 or null",
        ));
    }
    Ok(())
}

fn required_video_value<'a>(
    object: &'a Map<String, Value>,
    field: &str,
    location: &str,
) -> Result<&'a Value, Error> {
    object
        .get(field)
        .filter(|value| !value.is_null())
        .ok_or_else(|| output_error(location, format!("missing required `{field}`")))
}

fn validate_video_metadata_output(object: &Map<String, Value>) -> Result<(), Error> {
    const ITEM_TYPE: &str = "video_metadata_call_output";
    validate_execution(object, ITEM_TYPE)?;
    let execution = present_field(object, "execution").and_then(Value::as_str);
    let output = required_video_value(object, "output", ITEM_TYPE)?;
    if let Some(diagnostic) = output.as_str() {
        if execution != Some("server") || diagnostic.is_empty() {
            return Err(output_error(
                ITEM_TYPE,
                "a diagnostic string is only replayable for a server metadata call",
            ));
        }
        return Ok(());
    }
    let metadata = output
        .as_object()
        .ok_or_else(|| output_error(ITEM_TYPE, "`output` must be an object or a string"))?;
    for field in ["width", "height"] {
        let value = required_video_value(metadata, field, ITEM_TYPE)?
            .as_u64()
            .is_some_and(|value| (1..=u64::from(u32::MAX)).contains(&value));
        if !value {
            return Err(output_error(
                ITEM_TYPE,
                format!("`{field}` must be a positive integer"),
            ));
        }
    }
    if required_video_value(metadata, "duration_seconds", ITEM_TYPE)?
        .as_f64()
        .is_none_or(|duration| duration <= 0.0)
    {
        return Err(output_error(
            ITEM_TYPE,
            "`duration_seconds` must be positive",
        ));
    }
    if !required_video_value(metadata, "has_audio", ITEM_TYPE)?.is_boolean() {
        return Err(output_error(ITEM_TYPE, "`has_audio` must be a boolean"));
    }
    if execution != Some("server") {
        let source_fps = required_video_value(metadata, "source_fps", ITEM_TYPE)?
            .as_f64()
            .ok_or_else(|| output_error(ITEM_TYPE, "`source_fps` must be a number"))?;
        if source_fps <= 0.0 {
            return Err(output_error(ITEM_TYPE, "`source_fps` must be positive"));
        }
    } else if let Some(source_fps) = present_field(metadata, "source_fps")
        && source_fps.as_f64().is_none_or(|fps| fps <= 0.0)
    {
        return Err(output_error(ITEM_TYPE, "`source_fps` must be positive"));
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn validate_video_read_output(object: &Map<String, Value>) -> Result<(), Error> {
    const ITEM_TYPE: &str = "video_read_call_output";
    validate_execution(object, ITEM_TYPE)?;
    if required_string(object, "status", ITEM_TYPE)? != "completed" {
        return Err(output_error(ITEM_TYPE, "`status` must be `completed`"));
    }
    let execution = present_field(object, "execution").and_then(Value::as_str);
    let output = required_video_value(object, "output", ITEM_TYPE)?;
    if let Some(diagnostic) = output.as_str() {
        if diagnostic.is_empty() {
            return Err(output_error(
                ITEM_TYPE,
                "diagnostic output must not be empty",
            ));
        }
        return Ok(());
    }
    let media = output
        .as_object()
        .ok_or_else(|| output_error(ITEM_TYPE, "`output` must be an object or a string"))?;
    let frames = media.get("frames").filter(|value| !value.is_null());
    let audio = media.get("audio").filter(|value| !value.is_null());
    if execution == Some("server")
        && frames.and_then(Value::as_array).is_none_or(Vec::is_empty)
        && audio.and_then(Value::as_object).is_none()
    {
        return Err(output_error(
            ITEM_TYPE,
            "server media output requires at least one frame or an audio object",
        ));
    }
    if let Some(frames) = frames {
        let frames = frames
            .as_array()
            .ok_or_else(|| output_error(ITEM_TYPE, "`output.frames` must be an array"))?;
        for (index, frame) in frames.iter().enumerate() {
            let location = format!("output.frames[{index}]");
            let frame = frame
                .as_object()
                .ok_or_else(|| output_error(&location, "frame must be an object"))?;
            let timestamp = required_video_value(frame, "timestamp_seconds", &location)?
                .as_f64()
                .ok_or_else(|| output_error(&location, "`timestamp_seconds` must be a number"))?;
            if timestamp < 0.0 {
                return Err(output_error(
                    &location,
                    "`timestamp_seconds` must be non-negative",
                ));
            }
            let image_url = required_video_value(frame, "image_url", &location)?
                .as_str()
                .ok_or_else(|| output_error(&location, "`image_url` must be a string"))?;
            let valid_image_url = (image_url.starts_with("data:image/png")
                || image_url.starts_with("data:image/jpeg"))
                && image_url.contains(";base64,");
            if !valid_image_url {
                return Err(output_error(
                    &location,
                    "`image_url` must be an inline PNG or JPEG data URL",
                ));
            }
        }
    }
    if let Some(audio) = audio {
        let audio = audio
            .as_object()
            .ok_or_else(|| output_error(ITEM_TYPE, "`output.audio` must be an object"))?;
        let start = required_video_value(audio, "start_seconds", ITEM_TYPE)?
            .as_f64()
            .ok_or_else(|| output_error(ITEM_TYPE, "`start_seconds` must be a number"))?;
        if start < 0.0 {
            return Err(output_error(
                ITEM_TYPE,
                "`start_seconds` must be non-negative",
            ));
        }
        let audio_url = required_video_value(audio, "audio_url", ITEM_TYPE)?
            .as_str()
            .ok_or_else(|| output_error(ITEM_TYPE, "`audio_url` must be a string"))?;
        let supported_audio_url = [
            "data:audio/pcm",
            "data:audio/wav",
            "data:audio/wave",
            "data:audio/x-wav",
            "data:audio/mp4",
            "data:audio/m4a",
            "data:audio/x-m4a",
        ]
        .iter()
        .any(|prefix| audio_url.starts_with(prefix));
        if !supported_audio_url || !audio_url.contains(";base64,") {
            return Err(output_error(
                ITEM_TYPE,
                "`audio_url` must be a supported inline audio data URL",
            ));
        }
        if (execution == Some("server")) != audio_url.starts_with("data:audio/pcm") {
            return Err(output_error(
                ITEM_TYPE,
                "server reads require PCM audio and client reads require non-PCM audio",
            ));
        }
    }
    if let Some(breakpoint) = media.get("prompt_cache_breakpoint") {
        validate_prompt_cache_breakpoint(breakpoint, ITEM_TYPE)?;
    }
    Ok(())
}

fn validate_optional_string(
    object: &Map<String, Value>,
    field: &str,
    location: &str,
    nullable: bool,
) -> Result<(), Error> {
    match object.get(field) {
        None => Ok(()),
        Some(Value::Null) if nullable => Ok(()),
        Some(value) => value.as_str().map(|_| ()).ok_or_else(|| {
            output_error(
                location,
                if nullable {
                    format!("`{field}` must be a string or null")
                } else {
                    format!("`{field}` must be a string")
                },
            )
        }),
    }
}

fn validate_required_nullable_string(
    object: &Map<String, Value>,
    field: &str,
    location: &str,
) -> Result<(), Error> {
    if !object.contains_key(field) {
        return Err(output_error(
            location,
            format!("missing required `{field}`"),
        ));
    }
    validate_optional_string(object, field, location, true)
}

fn validate_optional_integer(
    object: &Map<String, Value>,
    field: &str,
    location: &str,
    nullable: bool,
) -> Result<(), Error> {
    match object.get(field) {
        None => Ok(()),
        Some(Value::Null) if nullable => Ok(()),
        Some(value) if value.as_i64().is_some() || value.as_u64().is_some() => Ok(()),
        Some(_) => Err(output_error(
            location,
            if nullable {
                format!("`{field}` must be an integer or null")
            } else {
                format!("`{field}` must be an integer")
            },
        )),
    }
}

fn validate_file_search_results(object: &Map<String, Value>, item_type: &str) -> Result<(), Error> {
    let Some(results) = object.get("results") else {
        return Ok(());
    };
    if results.is_null() {
        return Ok(());
    }
    let results = results
        .as_array()
        .ok_or_else(|| output_error(item_type, "`results` must be an array or null"))?;
    for (index, result) in results.iter().enumerate() {
        let location = format!("results[{index}]");
        let result = result
            .as_object()
            .ok_or_else(|| output_error(&location, "file search result must be an object"))?;
        for field in ["file_id", "text", "filename"] {
            validate_optional_string(result, field, &location, false)?;
        }
        if let Some(score) = result.get("score")
            && !score.is_number()
        {
            return Err(output_error(&location, "`score` must be a number"));
        }
        if let Some(attributes) = result.get("attributes")
            && !attributes.is_null()
            && !attributes.is_object()
        {
            return Err(output_error(
                &location,
                "`attributes` must be an object or null",
            ));
        }
    }
    Ok(())
}

fn validate_web_search_action(object: &Map<String, Value>, item_type: &str) -> Result<(), Error> {
    let Some(action) = object.get("action") else {
        return Ok(());
    };
    let action = action
        .as_object()
        .ok_or_else(|| output_error(item_type, "`action` must be an object"))?;
    let action_type = required_string(action, "type", item_type)?;
    match action_type {
        "search" => {
            validate_optional_string(action, "query", item_type, false)?;
            if let Some(queries) = action.get("queries") {
                let queries = queries
                    .as_array()
                    .ok_or_else(|| output_error(item_type, "`action.queries` must be an array"))?;
                for (index, query) in queries.iter().enumerate() {
                    if !query.is_string() {
                        return Err(output_error(
                            item_type,
                            format!("`action.queries[{index}]` must be a string"),
                        ));
                    }
                }
            }
            if let Some(sources) = action.get("sources") {
                let sources = sources
                    .as_array()
                    .ok_or_else(|| output_error(item_type, "`action.sources` must be an array"))?;
                for (index, source) in sources.iter().enumerate() {
                    let location = format!("action.sources[{index}]");
                    let source = source.as_object().ok_or_else(|| {
                        output_error(&location, "web search source must be an object")
                    })?;
                    if required_string(source, "type", &location)? != "url" {
                        return Err(output_error(&location, "source `type` must be `url`"));
                    }
                    required_string(source, "url", &location)?;
                }
            }
        }
        "open_page" => validate_optional_string(action, "url", item_type, true)?,
        "find_in_page" => {
            required_string(action, "pattern", item_type)?;
            validate_optional_string(action, "url", item_type, true)?;
        }
        _ => {
            return Err(output_error(
                item_type,
                format!("`action.type` has an unsupported value `{action_type}`"),
            ));
        }
    }
    Ok(())
}

fn validate_web_search_results(object: &Map<String, Value>, item_type: &str) -> Result<(), Error> {
    let Some(results) = object.get("results") else {
        return Ok(());
    };
    if results.is_null() {
        return Ok(());
    }
    let results = results
        .as_array()
        .ok_or_else(|| output_error(item_type, "`results` must be an array or null"))?;
    for (index, result) in results.iter().enumerate() {
        let location = format!("results[{index}]");
        let result = result
            .as_object()
            .ok_or_else(|| output_error(&location, "web search result must be an object"))?;
        match required_string(result, "type", &location)? {
            "text_result" => {
                for field in ["url", "title", "snippet"] {
                    validate_optional_string(result, field, &location, false)?;
                }
            }
            "image_result" => {
                required_string(result, "image_url", &location)?;
                required_string(result, "source_website_url", &location)?;
                for field in ["thumbnail_url", "caption"] {
                    validate_required_nullable_string(result, field, &location)?;
                }
                for field in [
                    "image_width",
                    "image_height",
                    "thumbnail_width",
                    "thumbnail_height",
                ] {
                    validate_optional_integer(result, field, &location, false)?;
                }
            }
            result_type => {
                return Err(output_error(
                    &location,
                    format!("`type` has an unsupported value `{result_type}`"),
                ));
            }
        }
    }
    Ok(())
}

fn validate_code_interpreter_outputs(
    object: &Map<String, Value>,
    item_type: &str,
) -> Result<(), Error> {
    let Some(outputs) = object.get("outputs") else {
        return Ok(());
    };
    if outputs.is_null() {
        return Ok(());
    }
    let outputs = outputs
        .as_array()
        .ok_or_else(|| output_error(item_type, "`outputs` must be an array or null"))?;
    for (index, output) in outputs.iter().enumerate() {
        let location = format!("outputs[{index}]");
        let output = output
            .as_object()
            .ok_or_else(|| output_error(&location, "code interpreter output must be an object"))?;
        match required_string(output, "type", &location)? {
            "logs" => {
                required_string(output, "logs", &location)?;
            }
            "image" => {
                required_string(output, "url", &location)?;
            }
            output_type => {
                return Err(output_error(
                    &location,
                    format!("`type` has an unsupported value `{output_type}`"),
                ));
            }
        }
    }
    Ok(())
}

fn validate_shell_action(action: &Map<String, Value>, location: &str) -> Result<(), Error> {
    for (index, command) in required_array(action, "commands", location)?
        .iter()
        .enumerate()
    {
        if !command.is_string() {
            return Err(output_error(
                location,
                format!("`commands[{index}]` must be a string"),
            ));
        }
    }
    for field in ["timeout_ms", "max_output_length"] {
        validate_optional_integer(action, field, location, true)?;
    }
    Ok(())
}

fn validate_shell_outputs(object: &Map<String, Value>, item_type: &str) -> Result<(), Error> {
    for (index, chunk) in required_array(object, "output", item_type)?
        .iter()
        .enumerate()
    {
        let location = format!("output[{index}]");
        let chunk = chunk
            .as_object()
            .ok_or_else(|| output_error(&location, "shell output chunk must be an object"))?;
        required_string(chunk, "stdout", &location)?;
        required_string(chunk, "stderr", &location)?;
        let outcome = required_tool_value(chunk, "outcome", &location)?
            .as_object()
            .ok_or_else(|| output_error(&location, "`outcome` must be an object"))?;
        match required_string(outcome, "type", &location)? {
            "timeout" => {}
            "exit" => {
                let exit_code = required_tool_value(outcome, "exit_code", &location)?;
                if exit_code.as_i64().is_none() && exit_code.as_u64().is_none() {
                    return Err(output_error(&location, "`exit_code` must be an integer"));
                }
            }
            outcome_type => {
                return Err(output_error(
                    &location,
                    format!("`outcome.type` has an unsupported value `{outcome_type}`"),
                ));
            }
        }
    }
    Ok(())
}

fn validate_mcp_list_tools(object: &Map<String, Value>, item_type: &str) -> Result<(), Error> {
    for (index, tool) in required_array(object, "tools", item_type)?
        .iter()
        .enumerate()
    {
        let location = format!("tools[{index}]");
        let tool = tool
            .as_object()
            .ok_or_else(|| output_error(&location, "MCP tool must be an object"))?;
        required_string(tool, "name", &location)?;
        required_tool_value(tool, "input_schema", &location)?
            .as_object()
            .ok_or_else(|| output_error(&location, "`input_schema` must be an object"))?;
        validate_optional_string(tool, "description", &location, true)?;
        if let Some(annotations) = tool.get("annotations")
            && !annotations.is_null()
            && !annotations.is_object()
        {
            return Err(output_error(
                &location,
                "`annotations` must be an object or null",
            ));
        }
    }
    Ok(())
}

fn validate_configuration_update(
    object: &Map<String, Value>,
    item_type: &str,
) -> Result<(), Error> {
    if !["reasoning", "text", "tools"]
        .iter()
        .any(|field| present_field(object, field).is_some())
    {
        return Err(output_error(
            item_type,
            "configuration update must contain `reasoning`, `text`, or `tools`",
        ));
    }
    let Some(text) = object.get("text") else {
        return Ok(());
    };
    let text = text
        .as_object()
        .ok_or_else(|| output_error(item_type, "`text` must be an object"))?;
    let format = required_tool_value(text, "format", item_type)?
        .as_object()
        .ok_or_else(|| output_error(item_type, "`text.format` must be an object"))?;
    match required_string(format, "type", item_type)? {
        "text" => {}
        "json_schema" => {
            required_string(format, "name", item_type)?;
            required_tool_value(format, "schema", item_type)?
                .as_object()
                .ok_or_else(|| output_error(item_type, "`text.format.schema` must be an object"))?;
            validate_optional_string(format, "description", item_type, false)?;
            if let Some(strict) = format.get("strict")
                && !strict.is_null()
                && !strict.is_boolean()
            {
                return Err(output_error(
                    item_type,
                    "`text.format.strict` must be a boolean or null",
                ));
            }
        }
        format_type => {
            return Err(output_error(
                item_type,
                format!("`text.format.type` has an unsupported value `{format_type}`"),
            ));
        }
    }
    Ok(())
}

fn validate_apply_patch_operation(
    object: &Map<String, Value>,
    item_type: &str,
) -> Result<(), Error> {
    let operation = required_tool_value(object, "operation", item_type)?
        .as_object()
        .ok_or_else(|| output_error(item_type, "`operation` must be an object"))?;
    let operation_type = required_string(operation, "type", item_type)?;
    let path = required_string(operation, "path", item_type)?;
    if path.is_empty() {
        return Err(output_error(
            item_type,
            "`operation.path` must not be empty",
        ));
    }
    match operation_type {
        "create_file" | "update_file" => {
            required_string(operation, "diff", item_type)?;
        }
        "delete_file" => {}
        _ => {
            return Err(output_error(
                item_type,
                format!("`operation.type` has an unsupported value `{operation_type}`"),
            ));
        }
    }
    Ok(())
}

fn validate_computer_screenshot(object: &Map<String, Value>, item_type: &str) -> Result<(), Error> {
    let screenshot = required_tool_value(object, "output", item_type)?
        .as_object()
        .ok_or_else(|| output_error(item_type, "`output` must be an object"))?;
    if required_string(screenshot, "type", item_type)? != "computer_screenshot" {
        return Err(output_error(
            item_type,
            "`output.type` must be `computer_screenshot`",
        ));
    }
    for field in ["image_url", "file_id"] {
        validate_optional_string(screenshot, field, item_type, false)?;
    }
    Ok(())
}

fn validate_custom_tool_output_status(
    object: &Map<String, Value>,
    converted: &mut Map<String, Value>,
    replay_context: ReplayContext,
) -> Result<(), Error> {
    const CALL_STATUS: &[&str] = &["in_progress", "completed", "incomplete"];
    if replay_context == ReplayContext::Responses {
        validate_nullable_string_enum(object, "status", "custom_tool_call_output", CALL_STATUS)?;
        // The status-bearing Responses parameter form requires array output.
        // String output uses the base form, where status is output metadata and
        // must be projected away rather than preserved as an invalid field.
        if object.get("output").is_some_and(Value::is_array)
            && let Some(status) = object.get("status")
        {
            converted.insert("status".to_owned(), status.clone());
        }
        Ok(())
    } else {
        validate_string_enum(object, "status", "custom_tool_call_output", CALL_STATUS)
    }
}

#[allow(clippy::too_many_lines)]
fn validate_special_item(object: &Map<String, Value>, item_type: &str) -> Result<(), Error> {
    const CALL_STATUS: &[&str] = &["in_progress", "completed", "incomplete"];
    match item_type {
        "function_call" | "reasoning" | "computer_call" | "custom_tool_call" => {
            validate_string_enum(object, "status", item_type, CALL_STATUS)
        }
        "function_call_output" => {
            validate_nullable_string_enum(object, "status", item_type, CALL_STATUS)
        }
        "file_search_call" => {
            validate_string_enum(
                object,
                "status",
                item_type,
                &[
                    "in_progress",
                    "searching",
                    "completed",
                    "incomplete",
                    "failed",
                ],
            )?;
            validate_file_search_results(object, item_type)
        }
        "web_search_call" => {
            validate_string_enum(
                object,
                "status",
                item_type,
                &[
                    "in_progress",
                    "searching",
                    "completed",
                    "failed",
                    "incomplete",
                ],
            )?;
            validate_web_search_action(object, item_type)?;
            validate_web_search_results(object, item_type)
        }
        "code_interpreter_call" => {
            validate_string_enum(
                object,
                "status",
                item_type,
                &[
                    "in_progress",
                    "completed",
                    "incomplete",
                    "interpreting",
                    "failed",
                ],
            )?;
            validate_code_interpreter_outputs(object, item_type)
        }
        "image_generation_call" => validate_string_enum(
            object,
            "status",
            item_type,
            &["in_progress", "completed", "generating", "failed"],
        ),
        "mcp_call" => validate_string_enum(
            object,
            "status",
            item_type,
            &[
                "in_progress",
                "completed",
                "incomplete",
                "calling",
                "failed",
            ],
        ),
        "shell_call" => {
            validate_nullable_string_enum(object, "status", item_type, CALL_STATUS)?;
            let action = required_tool_value(object, "action", item_type)?
                .as_object()
                .ok_or_else(|| output_error(item_type, "`action` must be an object"))?;
            validate_shell_action(action, item_type)
        }
        "shell_call_output" => {
            validate_nullable_string_enum(object, "status", item_type, CALL_STATUS)?;
            validate_optional_integer(object, "max_output_length", item_type, true)?;
            validate_shell_outputs(object, item_type)
        }
        "apply_patch_call" => {
            validate_string_enum(object, "status", item_type, &["in_progress", "completed"])?;
            validate_apply_patch_operation(object, item_type)
        }
        "apply_patch_call_output" => {
            validate_string_enum(object, "status", item_type, &["completed", "failed"])
        }
        "computer_call_output" => {
            validate_nullable_string_enum(object, "status", item_type, CALL_STATUS)?;
            validate_computer_screenshot(object, item_type)
        }
        "mcp_list_tools" => validate_mcp_list_tools(object, item_type),
        "multi_agent_call" | "multi_agent_call_output" => validate_string_enum(
            object,
            "action",
            item_type,
            &[
                "spawn_agent",
                "interrupt_agent",
                "list_agents",
                "send_message",
                "followup_task",
                "wait_agent",
            ],
        ),
        "tool_search_call" => {
            validate_execution(object, item_type)?;
            validate_nullable_string_enum(object, "status", item_type, CALL_STATUS)
        }
        "tool_search_output" => {
            validate_execution(object, item_type)?;
            validate_nullable_string_enum(object, "status", item_type, CALL_STATUS)?;
            validate_tool_search_output(object, item_type)
        }
        "program_output" => {
            validate_string_enum(object, "status", item_type, &["completed", "incomplete"])
        }
        "reasoning_deadline" => validate_string_enum(
            object,
            "reason",
            item_type,
            &["activated", "turn_start", "updated"],
        ),
        "configuration_update" => validate_configuration_update(object, item_type),
        "video_metadata_call" => validate_video_source(object, item_type),
        "video_metadata_call_output" => validate_video_metadata_output(object),
        "video_read_call" => validate_video_read_call(object),
        "video_read_call_output" => validate_video_read_output(object),
        _ => Ok(()),
    }
}

#[allow(clippy::too_many_lines)]
fn structured_schema(item_type: &str) -> Option<ItemSchema> {
    let schema = match item_type {
        "function_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("call_id", FieldKind::String),
                ("name", FieldKind::String),
                ("arguments", FieldKind::String),
                ("async", FieldKind::Boolean),
                ("caller", FieldKind::NullableObject),
                ("namespace", FieldKind::String),
                ("status", FieldKind::String),
            ],
            required: &["call_id", "name", "arguments"],
        },
        "function_call_output" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("call_id", FieldKind::NullableString),
                ("output", FieldKind::StringOrArray),
                ("caller", FieldKind::NullableObject),
                ("name", FieldKind::NullableString),
                ("namespace", FieldKind::NullableString),
                ("status", FieldKind::NullableString),
            ],
            required: &["output"],
        },
        "file_search_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("status", FieldKind::String),
                ("queries", FieldKind::Array),
                ("results", FieldKind::NullableArray),
            ],
            required: &["id", "status", "queries"],
        },
        "web_search_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("status", FieldKind::String),
                ("action", FieldKind::Object),
                ("results", FieldKind::NullableArray),
            ],
            required: &["id", "status"],
        },
        "computer_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("call_id", FieldKind::String),
                ("action", FieldKind::Object),
                ("actions", FieldKind::Array),
                ("pending_safety_checks", FieldKind::Array),
                ("status", FieldKind::String),
            ],
            required: &["id", "call_id", "pending_safety_checks", "status"],
        },
        "computer_call_output" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("call_id", FieldKind::String),
                ("output", FieldKind::Object),
                ("acknowledged_safety_checks", FieldKind::NullableArray),
                ("status", FieldKind::NullableString),
            ],
            required: &["call_id", "output"],
        },
        "code_interpreter_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("status", FieldKind::String),
                ("container_id", FieldKind::String),
                ("code", FieldKind::NullableString),
                ("outputs", FieldKind::NullableArray),
            ],
            required: &["id", "status", "container_id", "code", "outputs"],
        },
        "image_generation_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("status", FieldKind::String),
                ("result", FieldKind::NullableString),
                ("error", FieldKind::Object),
                ("size", FieldKind::NullableString),
                ("quality", FieldKind::NullableString),
                ("action", FieldKind::NullableString),
                ("background", FieldKind::NullableString),
                ("output_format", FieldKind::NullableString),
                ("svg_usage", FieldKind::Object),
                ("revised_prompt", FieldKind::NullableString),
            ],
            required: &["id", "status", "result"],
        },
        "mcp_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("arguments", FieldKind::String),
                ("name", FieldKind::String),
                ("server_label", FieldKind::String),
                ("approval_request_id", FieldKind::NullableString),
                ("output", FieldKind::NullableString),
                ("error", FieldKind::NullableObject),
                ("status", FieldKind::String),
            ],
            required: &["id", "arguments", "name", "server_label"],
        },
        "mcp_list_tools" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("server_label", FieldKind::String),
                ("tools", FieldKind::Array),
                ("error", FieldKind::NullableString),
            ],
            required: &["id", "server_label", "tools"],
        },
        "mcp_approval_request" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("arguments", FieldKind::String),
                ("name", FieldKind::String),
                ("server_label", FieldKind::String),
            ],
            required: &["id", "arguments", "name", "server_label"],
        },
        "mcp_approval_response" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("approval_request_id", FieldKind::String),
                // The YAML requires request_id but does not declare its property.
                // Keep the required check conservative rather than guessing nullability.
                ("request_id", FieldKind::String),
                ("approve", FieldKind::Boolean),
                ("reason", FieldKind::NullableString),
            ],
            required: &["approval_request_id", "request_id", "approve"],
        },
        "custom_tool_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("call_id", FieldKind::String),
                ("name", FieldKind::String),
                ("input", FieldKind::String),
                ("caller", FieldKind::NullableObject),
                ("namespace", FieldKind::String),
                ("async", FieldKind::Boolean),
            ],
            required: &["call_id", "name", "input"],
        },
        "custom_tool_call_output" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("call_id", FieldKind::String),
                ("output", FieldKind::StringOrArray),
                ("caller", FieldKind::NullableObject),
            ],
            required: &["call_id", "output"],
        },
        "local_shell_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("call_id", FieldKind::String),
                ("action", FieldKind::Object),
            ],
            required: &["call_id", "action"],
        },
        "local_shell_call_output" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("call_id", FieldKind::String),
                ("output", FieldKind::String),
            ],
            required: &["call_id", "output"],
        },
        "shell_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("call_id", FieldKind::String),
                ("action", FieldKind::Object),
                ("environment", FieldKind::NullableObject),
                ("caller", FieldKind::NullableObject),
                ("status", FieldKind::NullableString),
            ],
            required: &["call_id", "action"],
        },
        "shell_call_output" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("call_id", FieldKind::String),
                ("output", FieldKind::Array),
                ("caller", FieldKind::NullableObject),
                ("max_output_length", FieldKind::NullableNumber),
                ("status", FieldKind::NullableString),
            ],
            required: &["call_id", "output"],
        },
        "apply_patch_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("call_id", FieldKind::String),
                ("operation", FieldKind::Object),
                ("caller", FieldKind::NullableObject),
                ("status", FieldKind::String),
            ],
            required: &["call_id", "status", "operation"],
        },
        "apply_patch_call_output" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("call_id", FieldKind::String),
                ("output", FieldKind::NullableString),
                ("caller", FieldKind::NullableObject),
                ("status", FieldKind::String),
            ],
            required: &["call_id", "status"],
        },
        "agent_message" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("agent", FieldKind::NullableObject),
                ("author", FieldKind::String),
                ("recipient", FieldKind::String),
                ("content", FieldKind::Array),
            ],
            required: &["author", "recipient", "content"],
        },
        "multi_agent_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("agent", FieldKind::NullableObject),
                ("call_id", FieldKind::String),
                ("action", FieldKind::String),
                ("arguments", FieldKind::String),
            ],
            required: &["call_id", "action", "arguments"],
        },
        "multi_agent_call_output" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("agent", FieldKind::NullableObject),
                ("call_id", FieldKind::String),
                ("action", FieldKind::String),
                ("output", FieldKind::Array),
            ],
            required: &["call_id", "action", "output"],
        },
        "tool_search_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("call_id", FieldKind::NullableString),
                ("execution", FieldKind::String),
                ("arguments", FieldKind::Object),
                ("status", FieldKind::NullableString),
            ],
            required: &["arguments"],
        },
        "tool_search_output" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("call_id", FieldKind::NullableString),
                ("execution", FieldKind::String),
                ("tools", FieldKind::Array),
                ("status", FieldKind::NullableString),
            ],
            required: &["tools"],
        },
        "program" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("call_id", FieldKind::String),
                ("code", FieldKind::String),
                ("fingerprint", FieldKind::String),
            ],
            required: &["id", "call_id", "code", "fingerprint"],
        },
        "program_output" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("call_id", FieldKind::String),
                ("result", FieldKind::String),
                ("status", FieldKind::String),
            ],
            required: &["id", "call_id", "result", "status"],
        },
        "compaction" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("encrypted_content", FieldKind::String),
            ],
            required: &["encrypted_content"],
        },
        "reasoning_deadline" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("deadline", FieldKind::String),
                ("reason", FieldKind::String),
            ],
            required: &["id", "deadline", "reason"],
        },
        "current_time_reminder" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("current_time", FieldKind::String),
            ],
            required: &["id", "current_time"],
        },
        "clock_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("call_id", FieldKind::String),
            ],
            required: &["id", "call_id"],
        },
        "clock_call_output" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("call_id", FieldKind::String),
                ("output", FieldKind::String),
            ],
            required: &["id", "call_id", "output"],
        },
        "configuration_update" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("reasoning", FieldKind::Object),
                ("text", FieldKind::Object),
                ("tools", FieldKind::Object),
            ],
            required: &[],
        },
        "video_metadata_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("call_id", FieldKind::String),
                ("execution", FieldKind::String),
                ("file_id", FieldKind::NullableString),
                ("video_id", FieldKind::NullableString),
            ],
            required: &["id", "call_id", "execution"],
        },
        "video_metadata_call_output" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("call_id", FieldKind::String),
                ("execution", FieldKind::String),
                ("output", FieldKind::ObjectOrString),
            ],
            required: &["call_id", "output"],
        },
        "video_read_call" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::String),
                ("call_id", FieldKind::String),
                ("execution", FieldKind::String),
                ("file_id", FieldKind::NullableString),
                ("video_id", FieldKind::NullableString),
                ("compression", FieldKind::NullableNumber),
                ("frames", FieldKind::NullableObject),
                ("status", FieldKind::String),
                ("start_seconds", FieldKind::Number),
                ("end_seconds", FieldKind::Number),
                ("modalities", FieldKind::Array),
            ],
            required: &[
                "id",
                "call_id",
                "status",
                "execution",
                "start_seconds",
                "end_seconds",
                "modalities",
            ],
        },
        "video_read_call_output" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("call_id", FieldKind::String),
                ("execution", FieldKind::String),
                ("status", FieldKind::String),
                ("output", FieldKind::ObjectOrString),
            ],
            required: &["call_id", "execution", "status", "output"],
        },
        "item_reference" => ItemSchema {
            fields: &[
                ("type", FieldKind::NullableString),
                ("id", FieldKind::String),
            ],
            required: &["id"],
        },
        "compaction_trigger" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
            ],
            required: &[],
        },
        "additional_tools" => ItemSchema {
            fields: &[
                ("type", FieldKind::String),
                ("id", FieldKind::NullableString),
                ("role", FieldKind::String),
                ("tools", FieldKind::Array),
            ],
            required: &["role", "tools"],
        },
        _ => return None,
    };
    Some(schema)
}

/// Extracts the output item array from a response object.
///
/// # Errors
///
/// Returns [`Error::MissingOutput`] when `output` is absent or is not an array.
pub fn output_items(response: &Value) -> Result<&[Value], Error> {
    response
        .get("output")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or(Error::MissingOutput)
}

/// Reconstructs the effective input for a stateless continuation.
///
/// The result is the prior effective input, followed by replayable items from
/// the prior response output, followed by the new input items. The order within
/// each of those three groups is preserved.
///
/// # Errors
///
/// Returns [`Error::InvalidInput`] if `new_input` is not a string or array, or
/// [`Error::InvalidOutputItem`] if a prior output item cannot be replayed.
pub fn continuation_input(
    prior_effective_input: &[Value],
    prior_output: &[Value],
    new_input: &Value,
) -> Result<Vec<Value>, Error> {
    continuation_input_with_context(
        prior_effective_input,
        prior_output,
        new_input,
        ReplayContext::Responses,
    )
}

fn continuation_input_with_context(
    prior_effective_input: &[Value],
    prior_output: &[Value],
    new_input: &Value,
    context: ReplayContext,
) -> Result<Vec<Value>, Error> {
    let new_input = match context {
        ReplayContext::Conversation => normalize_input(new_input)?,
        ReplayContext::Responses => normalize_response_input(new_input)?,
    };
    let mut effective =
        Vec::with_capacity(prior_effective_input.len() + prior_output.len() + new_input.len());
    effective.extend_from_slice(prior_effective_input);
    let replayed = match context {
        ReplayContext::Conversation => output_to_input_items(prior_output)?,
        ReplayContext::Responses => output_to_response_input_items(prior_output)?,
    };
    effective.extend(replayed);
    effective.extend(new_input);
    ensure_compaction_trigger_final(&effective)?;
    validate_replay_input(&effective)?;
    Ok(effective)
}

/// Reconstructs a continuation directly from a prior response object.
///
/// # Errors
///
/// Returns [`Error::MissingOutput`] if the prior response has no output array,
/// [`Error::InvalidInput`] if `new_input` is not a string or array, or
/// [`Error::InvalidOutputItem`] if a prior output item cannot be replayed.
pub fn continuation_input_from_response(
    prior_effective_input: &[Value],
    prior_response: &Value,
    new_input: &Value,
) -> Result<Vec<Value>, Error> {
    continuation_input_with_context(
        prior_effective_input,
        output_items(prior_response)?,
        new_input,
        ReplayContext::Responses,
    )
}

/// Validates the state-related fields of a Responses request.
///
/// `previous_response_id` and `conversation` are mutually exclusive. A
/// conversation can be a non-empty string or an object with a non-empty string
/// `id`. Null and omitted selectors mean no selector. `store` defaults to true
/// and `background` defaults to false. Background execution needs durable state
/// and is emulated here without an upstream stream.
///
/// # Errors
///
/// Returns an [`Error`] for malformed field types, conflicting selectors, or an
/// unsupported background combination.
pub fn validate_stateful_fields(body: &Map<String, Value>) -> Result<StatefulRequest, Error> {
    let previous_response_id = id_field(body, "previous_response_id")?;
    let conversation_id = conversation_field(body)?;
    if previous_response_id.is_some() && conversation_id.is_some() {
        return Err(Error::ConflictingState);
    }
    let store = bool_field(body, "store", true)?;
    let background = bool_field(body, "background", false)?;
    // The Responses schema permits `stream` to be a boolean or null. Validate
    // it even when background handling does not otherwise inspect the value.
    bool_field(body, "stream", false)?;
    if background && !store {
        return Err(Error::BackgroundRequiresStore);
    }
    if background && body.get("stream") == Some(&Value::Bool(true)) {
        return Err(Error::BackgroundStreaming);
    }
    Ok(StatefulRequest {
        previous_response_id,
        conversation_id,
        store,
        background,
    })
}

/// Validates that a stored effective input can be replayed by a stateless
/// engine. This is deliberately separate from initial request compatibility:
/// a response may be retained even when a later continuation cannot use it.
pub fn validate_replay_input(items: &[Value]) -> Result<(), Error> {
    ensure_no_item_references(items)?;
    normalize_response_input(&Value::Array(items.to_vec())).map(|_| ())
}

fn ensure_no_item_references(items: &[Value]) -> Result<(), Error> {
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        if replay_item_type(object).ok() == Some("item_reference") {
            return Err(Error::UnsupportedItemReference);
        }
    }
    Ok(())
}

/// Makes a stateless upstream request body from a client request body.
///
/// The client-only `previous_response_id` and `conversation` fields are removed.
/// `store` and `background` are normalized to `false`, preventing the upstream
/// from creating its own state. If `effective_input` is supplied, it replaces
/// `input` with an array; otherwise the original input JSON is left untouched.
/// All other fields are preserved.
///
/// # Errors
///
/// Returns the same validation errors as [`validate_stateful_fields`].
pub fn upstream_body(
    body: &Map<String, Value>,
    effective_input: Option<&[Value]>,
) -> Result<Map<String, Value>, Error> {
    validate_stateful_fields(body)?;
    match body.get("input") {
        Some(Value::Array(items)) => ensure_no_item_references(items)?,
        Some(item @ Value::Object(_)) => {
            ensure_no_item_references(std::slice::from_ref(item))?;
        }
        _ => {}
    }
    if let Some(effective_input) = effective_input {
        ensure_no_item_references(effective_input)?;
    }
    let mut upstream = body.clone();
    upstream.remove("previous_response_id");
    upstream.remove("conversation");
    upstream.insert("store".to_owned(), Value::Bool(false));
    upstream.insert("background".to_owned(), Value::Bool(false));
    if let Some(effective_input) = effective_input {
        upstream.insert("input".to_owned(), Value::Array(effective_input.to_vec()));
    }
    Ok(upstream)
}

/// Rewrites response and, when present, conversation identifiers.
///
/// The response `id` is always replaced. If a conversation identifier is
/// supplied, an existing `conversation.id`, `conversation` string/null, or
/// `conversation_id` field is updated; a missing conversation field is not
/// invented. All other response fields, including output items, are preserved.
/// The input value is not modified.
///
/// # Errors
///
/// Returns [`Error::InvalidResponse`] if `response` is not a JSON object.
pub fn rewrite_response(
    response: &Value,
    response_id: &str,
    conversation_id: Option<&str>,
) -> Result<Value, Error> {
    let mut rewritten = response.clone();
    let object = rewritten.as_object_mut().ok_or(Error::InvalidResponse)?;
    object.insert("id".to_owned(), response_id.into());
    if let Some(conversation_id) = conversation_id {
        if let Some(conversation) = object.get_mut("conversation") {
            match conversation {
                Value::Object(conversation) => {
                    conversation.insert("id".to_owned(), conversation_id.into());
                }
                Value::Null => *conversation = json!({"id": conversation_id}),
                Value::String(_) => *conversation = conversation_id.into(),
                _ => {}
            }
        }
        if let Some(id) = object.get_mut("conversation_id") {
            *id = conversation_id.into();
        }
    }
    Ok(rewritten)
}

/// Builds the response object exposed while a background response is running.
///
/// An existing snapshot is retained so output and engine metadata are not lost
/// when its status changes. The gateway ID and stored status always win.
///
/// # Panics
///
/// Panics if the internal object invariant is violated.
#[must_use]
pub fn response_snapshot(
    response_id: &str,
    status: &str,
    model: &str,
    created_at: i64,
    request: &Value,
    base: Option<&Value>,
) -> Value {
    let mut response = base.cloned().unwrap_or_else(|| json!({}));
    if !response.is_object() {
        response = json!({});
    }
    let object = response
        .as_object_mut()
        .expect("the snapshot was made an object");
    object.insert("id".to_owned(), response_id.into());
    object.insert("object".to_owned(), "response".into());
    object.insert("status".to_owned(), status.into());
    object
        .entry("created_at".to_owned())
        .or_insert_with(|| created_at.into());
    object
        .entry("model".to_owned())
        .or_insert_with(|| model.into());
    if !object.get("output").is_some_and(Value::is_array) {
        object.insert("output".to_owned(), json!([]));
    }
    object.insert(
        "background".to_owned(),
        (request.get("background") == Some(&Value::Bool(true))).into(),
    );
    object.insert(
        "store".to_owned(),
        (request.get("store") != Some(&Value::Bool(false))).into(),
    );
    if let Some(previous) = request
        .get("previous_response_id")
        .filter(|value| !value.is_null())
    {
        object.insert("previous_response_id".to_owned(), previous.clone());
    }
    if let Some(conversation) = request.get("conversation").filter(|value| !value.is_null()) {
        object.insert("conversation".to_owned(), conversation.clone());
    }
    response
}

/// Whether an event is one of the terminal Responses SSE event types.
#[must_use]
pub fn is_terminal_event(event: &Value) -> bool {
    TerminalEvent::of(event).is_some()
}

/// Extracts the response object from a terminal Responses SSE event.
///
/// Non-terminal events return `Ok(None)`. A terminal event with a missing or
/// non-object `response` field is malformed.
///
/// # Errors
///
/// Returns [`Error::MissingTerminalResponse`] for a malformed terminal event.
pub fn terminal_response(event: &Value) -> Result<Option<&Value>, Error> {
    if !is_terminal_event(event) {
        return Ok(None);
    }
    let response = event
        .get("response")
        .filter(|response| response.is_object())
        .ok_or(Error::MissingTerminalResponse)?;
    Ok(Some(response))
}

fn id_field(body: &Map<String, Value>, field: &'static str) -> Result<Option<String>, Error> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) if !id.is_empty() => Ok(Some(id.clone())),
        Some(_) => Err(Error::InvalidField {
            field,
            expectation: "a non-empty string or null",
        }),
    }
}

fn conversation_field(body: &Map<String, Value>) -> Result<Option<String>, Error> {
    match body.get("conversation") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) if !id.is_empty() => Ok(Some(id.clone())),
        Some(Value::String(_)) => Err(Error::InvalidField {
            field: "conversation",
            expectation: "a non-empty string or null",
        }),
        Some(Value::Object(conversation)) => match conversation.get("id") {
            Some(Value::String(id)) if !id.is_empty() => Ok(Some(id.clone())),
            _ => Err(Error::InvalidField {
                field: "conversation.id",
                expectation: "a non-empty string",
            }),
        },
        Some(_) => Err(Error::InvalidField {
            field: "conversation",
            expectation: "a non-empty string, an object with an id, or null",
        }),
    }
}

fn bool_field(
    body: &Map<String, Value>,
    field: &'static str,
    default: bool,
) -> Result<bool, Error> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(Error::InvalidField {
            field,
            expectation: "a boolean or null",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(object) => object,
            _ => unreachable!("test helper requires an object"),
        }
    }

    #[test]
    fn normalizes_strings_into_user_messages_and_rejects_invalid_items() {
        let message = |text| json!({"role": "user", "content": text});
        assert_eq!(
            normalize_input(&json!("hello")).unwrap(),
            [message("hello")]
        );
        let object = json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]});
        let input = json!([object, "raw string"]);
        assert_eq!(
            normalize_input(&input).unwrap(),
            [object, message("raw string")]
        );
        let untyped = json!({"role": "user", "content": "already normalized"});
        assert_eq!(
            normalize_input(&json!([untyped.clone()])).unwrap(),
            [untyped]
        );
        for invalid in [
            json!(null),
            json!(true),
            json!(1),
            json!({}),
            json!([7]),
            json!([null]),
            json!([{}]),
            json!([{"type": "future_item"}]),
            json!([{"type": null}]),
        ] {
            assert_eq!(normalize_input(&invalid), Err(Error::InvalidInput));
            assert_eq!(normalize_response_input(&invalid), Err(Error::InvalidInput));
        }
        let configuration_input = json!([{
            "type": "configuration_update",
            "text": {"format": {"type": "text"}}
        }]);
        assert!(normalize_input(&configuration_input).is_err());
        assert_eq!(
            normalize_response_input(&configuration_input)
                .unwrap()
                .as_slice(),
            configuration_input.as_array().unwrap().as_slice()
        );
        assert_eq!(
            continuation_input(&[], &[], &configuration_input)
                .unwrap()
                .as_slice(),
            configuration_input.as_array().unwrap().as_slice()
        );
    }

    #[test]
    fn deeply_validates_input_without_rewriting_supported_variants() {
        for invalid in [
            json!({"type": "function_call"}),
            json!({"type": "function_call", "call_id": "call_1"}),
            json!({"type": "message", "role": "user"}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "missing resource fields"}]}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_image"}]}),
            json!({"type": "future_item"}),
        ] {
            let input = json!([invalid]);
            assert_eq!(normalize_input(&input), Err(Error::InvalidInput));
            assert_eq!(normalize_response_input(&input), Err(Error::InvalidInput));
        }

        let easy = json!({"role": "user", "content": "already normalized"});
        let function = json!({
            "type": "function_call",
            "call_id": "call_1",
            "name": "lookup",
            "arguments": "{}"
        });
        let authoritative = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "created_by": "resp_1",
            "content": [{"type": "output_text", "text": "hello", "annotations": [], "logprobs": []}]
        });
        let input = json!([easy, function, authoritative]);
        assert_eq!(
            normalize_input(&input).unwrap().as_slice(),
            input.as_array().unwrap().as_slice()
        );
    }

    #[test]
    fn normalizes_nested_content_in_the_selected_context() {
        for item in [
            json!({
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_audio",
                    "audio_url": "data:audio/wav;base64,AA==",
                    "format": {"type": "audio/wav"}
                }]
            }),
            json!({
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_video_reference",
                    "execution": "client",
                    "video_id": "vid_1"
                }]
            }),
        ] {
            let input = json!([item]);
            assert!(normalize_input(&input).is_err());
            assert!(normalize_response_input(&input).is_ok());
        }
        for item in [json!([{"type": "message"}]), json!([{}])] {
            assert!(normalize_input(&item).is_err());
            assert!(normalize_response_input(&item).is_err());
        }
    }

    #[test]
    fn converts_annotated_text_and_strips_message_metadata() {
        let output = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "created_by": "resp_1",
            "phase": "final_answer",
            "content": [{
                "type": "output_text",
                "text": "hello",
                "annotations": [{"type": "url_citation", "url": "https://example.com"}],
                "logprobs": [{"token": "hello"}],
                "parsed": {"ignored": true}
            }]
        });
        assert_eq!(
            output_item_to_input(&output).unwrap(),
            json!({
                "type": "message",
                "role": "assistant",
                "phase": "final_answer",
                "content": [{"type": "input_text", "text": "hello"}]
            })
        );
    }

    #[test]
    fn treats_null_output_status_as_omitted() {
        for item in [
            json!({
                "id": "msg_null",
                "type": "message",
                "role": "assistant",
                "status": null,
                "content": [{
                    "type": "output_text",
                    "text": "hello",
                    "annotations": [],
                    "logprobs": []
                }]
            }),
            json!({"id": "reasoning_null", "type": "reasoning", "status": null, "summary": []}),
            json!({
                "id": "call_null",
                "type": "function_call",
                "call_id": "call_null",
                "name": "lookup",
                "arguments": "{}",
                "status": null
            }),
        ] {
            let converted = output_item_to_response_input(&item).unwrap();
            assert!(converted.get("status").is_none(), "{converted}");
        }
    }

    #[test]
    fn preserves_refusal_bearing_output_messages() {
        let output = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [
                {"type": "refusal", "refusal": "I cannot help with that."},
                {"type": "output_text", "text": "Please choose another request.", "annotations": [], "logprobs": []}
            ]
        });
        assert_eq!(
            output_item_to_input(&output).unwrap(),
            json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [
                    {"type": "refusal", "refusal": "I cannot help with that."},
                    {"type": "output_text", "text": "Please choose another request.", "annotations": [], "logprobs": []}
                ]
            })
        );
    }

    #[test]
    fn validates_responses_user_video_references() {
        let client = json!({
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_video_reference",
                "execution": "client",
                "video_id": "vid_1",
                "prompt_cache_breakpoint": null
            }]
        });
        let converted = output_item_to_response_input(&client).unwrap();
        assert_eq!(converted["content"][0], client["content"][0]);

        let server = json!({
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_video_reference",
                "execution": "server",
                "file_id": "file_1"
            }]
        });
        assert!(output_item_to_response_input(&server).is_ok());
        assert!(output_item_to_input(&client).is_err());

        for invalid in [
            json!({"type": "input_video_reference", "execution": "other", "video_id": "vid_1"}),
            json!({"type": "input_video_reference", "execution": "client"}),
            json!({"type": "input_video_reference", "execution": "client", "video_id": "vid_1", "file_id": "file_1"}),
            json!({"type": "input_video_reference", "execution": "server", "video_id": "vid_1"}),
            json!({"type": "input_video_reference", "execution": "server", "file_id": "not-a-file"}),
            json!({"type": "input_video_reference", "execution": "client", "video_id": "vid_1", "extra": true}),
        ] {
            let item = json!({"type": "message", "role": "user", "content": [invalid]});
            assert!(
                output_item_to_response_input(&item).is_err(),
                "accepted {item}"
            );
        }
        let tool_output = json!({
            "type": "function_call_output",
            "call_id": "call_1",
            "output": [client["content"][0].clone()]
        });
        assert!(output_item_to_response_input(&tool_output).is_err());
    }

    #[test]
    fn converts_custom_tool_calls_and_string_or_array_outputs() {
        let call = json!({
            "id": "ctc_1",
            "type": "custom_tool_call",
            "call_id": "call_custom_1",
            "name": "write_file",
            "input": "raw custom input",
            "arguments": "legacy output field",
            "caller": {"type": "function"},
            "namespace": "tools",
            "async": true,
            "status": "completed",
            "created_by": "resp_1"
        });
        assert_eq!(
            output_item_to_input(&call).unwrap(),
            json!({
                "id": "ctc_1",
                "type": "custom_tool_call",
                "call_id": "call_custom_1",
                "name": "write_file",
                "input": "raw custom input",
                "caller": {"type": "function"},
                "namespace": "tools",
                "async": true
            })
        );

        let string_output = json!({
            "id": "ctco_1",
            "type": "custom_tool_call_output",
            "call_id": "call_custom_1",
            "output": "plain text result",
            "status": "completed"
        });
        assert_eq!(
            output_item_to_input(&string_output).unwrap()["output"],
            json!("plain text result")
        );

        let array_output = json!({
            "type": "custom_tool_call_output",
            "call_id": "call_custom_1",
            "output": [
                {
                    "type": "output_text",
                    "text": "structured result",
                    "annotations": [{"type": "url_citation", "url": "https://example.com"}]
                },
                {"type": "output_image", "url": "https://example.com/result.png"},
                {
                    "type": "input_file",
                    "file_url": "https://example.com/result.txt",
                    "filename": "result.txt",
                    "detail": "low",
                    "prompt_cache_breakpoint": {"mode": "explicit"}
                },
                {
                    "type": "input_audio",
                    "audio_url": "data:audio/wav;base64,AA==",
                    "format": {"type": "audio/wav"},
                    "prompt_cache_breakpoint": {"mode": "explicit"}
                }
            ]
        });
        assert_eq!(
            output_item_to_response_input(&array_output).unwrap()["output"],
            json!([
                {"type": "input_text", "text": "structured result"},
                {
                    "type": "input_image",
                    "image_url": "https://example.com/result.png",
                    "detail": "auto"
                },
                {
                    "type": "input_file",
                    "file_url": "https://example.com/result.txt",
                    "filename": "result.txt",
                    "detail": "low",
                    "prompt_cache_breakpoint": {"mode": "explicit"}
                },
                {
                    "type": "input_audio",
                    "audio_url": "data:audio/wav;base64,AA==",
                    "format": {"type": "audio/wav"},
                    "prompt_cache_breakpoint": {"mode": "explicit"}
                }
            ])
        );

        for invalid in [
            json!({"type": "custom_tool_call", "call_id": "call_1", "name": "tool", "arguments": "{}"}),
            json!({"type": "custom_tool_call_output", "call_id": "call_1", "output": 7}),
            json!({"type": "function_call_output", "call_id": "call_1", "output": [{"type": "input_audio", "audio_url": "data:audio/wav;base64,AA=="}]}),
            json!({"type": "custom_tool_call_output", "call_id": "call_1", "output": [{"type": "input_audio", "audio_url": "data:audio/wav;base64,AA==", "format": {"type": "audio/mpeg"}}]}),
        ] {
            assert!(matches!(
                output_item_to_input(&invalid),
                Err(Error::InvalidOutputItem { .. })
            ));
        }
    }

    #[test]
    fn accepts_normalized_untyped_user_messages_during_replay() {
        let input = json!({"role": "user", "content": "old"});
        assert_eq!(output_item_to_input(&input).unwrap(), input);
        let reference = json!({"id": "item_1"});
        assert_eq!(output_item_to_input(&reference).unwrap(), reference);
    }

    #[test]
    fn translates_responses_user_audio_and_image_content() {
        let output = json!({
            "type": "message",
            "role": "user",
            "content": [
                {
                    "type": "input_audio",
                    "input_audio": {"data": "base64-audio", "format": "wav"}
                },
                {
                    "type": "input_image",
                    "image_url": "https://example.com/image.png",
                    "detail": "high"
                },
                {"type": "input_audio", "audio_url": "data:audio/wav;base64,AA=="},
                {"type": "input_image", "file_id": "file_1"}
            ]
        });
        assert_eq!(
            output_item_to_response_input(&output).unwrap()["content"],
            json!([
                {
                    "type": "input_audio",
                    "audio_url": "data:audio/wav;base64,base64-audio",
                    "format": {"type": "audio/wav"}
                },
                {
                    "type": "input_image",
                    "image_url": "https://example.com/image.png",
                    "detail": "high"
                },
                {"type": "input_audio", "audio_url": "data:audio/wav;base64,AA=="},
                {"type": "input_image", "file_id": "file_1", "detail": "auto"}
            ])
        );
    }

    #[test]
    fn rejects_audio_outside_the_responses_audio_context() {
        for item in [
            json!({
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_audio", "data": "audio", "format": "wav"}]
            }),
            json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_audio", "audio_url": "data:audio/wav;base64,AA=="}]
            }),
            json!({
                "type": "custom_tool_call_output",
                "call_id": "call_1",
                "output": [{"type": "input_audio", "audio_url": "data:audio/wav;base64,AA=="}]
            }),
        ] {
            assert!(matches!(
                output_item_to_input(&item),
                Err(Error::InvalidOutputItem { .. })
            ));
        }
        assert!(matches!(
            output_item_to_response_input(&json!({
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_audio", "data": "audio", "format": "wav"}]
            })),
            Err(Error::InvalidOutputItem { .. })
        ));
    }

    #[test]
    fn preserves_reasoning_tool_and_file_structures_without_output_metadata() {
        let reasoning = json!({
            "id": "rs_1",
            "type": "reasoning",
            "summary": [{"type": "summary_text", "text": "summary", "annotations": []}],
            "content": [{"type": "reasoning_text", "text": "reason", "annotations": []}],
            "encrypted_content": "secret",
            "status": "completed",
            "created_by": "resp_1"
        });
        let function_call = json!({
            "id": "fc_1",
            "type": "function_call",
            "call_id": "call_1",
            "name": "lookup",
            "arguments": "{}",
            "status": "completed"
        });
        let file_search = json!({
            "id": "fs_1",
            "type": "file_search_call",
            "queries": ["q"],
            "status": "completed",
            "results": [{"file_id": "file_1", "text": "result"}]
        });
        let converted = output_to_input_items(&[
            reasoning.clone(),
            function_call.clone(),
            file_search.clone(),
        ])
        .unwrap();
        assert_eq!(
            converted[0],
            json!({
                "id": "rs_1",
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "summary"}],
                "content": [{"type": "reasoning_text", "text": "reason"}],
                "encrypted_content": "secret",
                "status": "completed"
            })
        );
        assert_eq!(
            converted[1],
            json!({
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "lookup",
                "arguments": "{}",
                "status": "completed"
            })
        );
        assert_eq!(
            converted[2],
            json!({
                "id": "fs_1",
                "type": "file_search_call",
                "queries": ["q"],
                "status": "completed",
                "results": [{"file_id": "file_1", "text": "result"}]
            })
        );
        assert_eq!(reasoning["status"], "completed");
        assert_eq!(function_call["status"], "completed");
        assert_eq!(file_search["results"][0]["file_id"], "file_1");
    }

    #[test]
    fn preserves_required_hosted_fields_and_nullable_payloads() {
        let code_interpreter = json!({
            "id": "ci_1",
            "type": "code_interpreter_call",
            "status": "completed",
            "container_id": "container_1",
            "code": null,
            "outputs": null,
            "created_by": "resp_1"
        });
        assert_eq!(
            output_item_to_input(&code_interpreter).unwrap(),
            json!({
                "id": "ci_1",
                "type": "code_interpreter_call",
                "status": "completed",
                "container_id": "container_1",
                "code": null,
                "outputs": null
            })
        );

        let image_generation = json!({
            "id": "ig_1",
            "type": "image_generation_call",
            "status": "completed",
            "result": null,
            "size": null,
            "created_by": "resp_1"
        });
        assert_eq!(
            output_item_to_input(&image_generation).unwrap(),
            json!({
                "id": "ig_1",
                "type": "image_generation_call",
                "status": "completed",
                "result": null,
                "size": null
            })
        );

        let apply_patch = json!({
            "id": "apc_1",
            "type": "apply_patch_call",
            "call_id": "call_patch_1",
            "status": "completed",
            "operation": {"type": "update_file", "path": "a.txt", "diff": "@@ -1 +1 @@"},
            "created_by": "resp_1"
        });
        assert_eq!(
            output_item_to_input(&apply_patch).unwrap(),
            json!({
                "id": "apc_1",
                "type": "apply_patch_call",
                "call_id": "call_patch_1",
                "status": "completed",
                "operation": {"type": "update_file", "path": "a.txt", "diff": "@@ -1 +1 @@"}
            })
        );

        let apply_patch_output = json!({
            "id": "apco_1",
            "type": "apply_patch_call_output",
            "call_id": "call_patch_1",
            "status": "failed",
            "output": null,
            "created_by": "resp_1"
        });
        assert_eq!(
            output_item_to_input(&apply_patch_output).unwrap(),
            json!({
                "id": "apco_1",
                "type": "apply_patch_call_output",
                "call_id": "call_patch_1",
                "status": "failed",
                "output": null
            })
        );

        let approval = json!({
            "id": "mcp_1",
            "type": "mcp_approval_response",
            "request_id": "request_1",
            "approval_request_id": "request_1",
            "approve": true,
            "reason": null
        });
        assert_eq!(output_item_to_input(&approval).unwrap(), approval);
    }

    #[test]
    fn allows_optional_output_omissions_and_preserves_valid_statuses() {
        let reasoning = json!({
            "id": "rs_2",
            "type": "reasoning",
            "summary": []
        });
        assert_eq!(output_item_to_input(&reasoning).unwrap(), reasoning);

        let file_search = json!({
            "id": "fs_2",
            "type": "file_search_call",
            "queries": ["q"],
            "status": "searching",
            "filters": {"vector_store_ids": ["vs_1"]},
            "max_num_results": 3
        });
        assert_eq!(
            output_item_to_input(&file_search).unwrap(),
            json!({
                "id": "fs_2",
                "type": "file_search_call",
                "queries": ["q"],
                "status": "searching"
            })
        );

        let web_search = json!({
            "id": "ws_1",
            "type": "web_search_call",
            "status": "searching",
            "filters": {"query": "ignored"},
            "search_context_size": "high",
            "user_location": {"country": "US"},
            "tool": {"type": "web_search"}
        });
        assert_eq!(
            output_item_to_input(&web_search).unwrap(),
            json!({"id": "ws_1", "type": "web_search_call", "status": "searching"})
        );

        let function_output = json!({
            "type": "function_call_output",
            "output": "done",
            "id": null,
            "call_id": null,
            "name": null,
            "namespace": null,
            "caller": null,
            "status": null
        });
        assert_eq!(
            output_item_to_input(&function_output).unwrap(),
            function_output
        );

        let patch_output = json!({
            "type": "apply_patch_call_output",
            "call_id": "call_patch_2",
            "status": "completed"
        });
        assert_eq!(output_item_to_input(&patch_output).unwrap(), patch_output);

        let mcp_call = json!({
            "id": "mcp_2",
            "type": "mcp_call",
            "name": "lookup",
            "server_label": "records",
            "arguments": "{}"
        });
        assert_eq!(output_item_to_input(&mcp_call).unwrap(), mcp_call);
    }

    #[test]
    fn preserves_nullable_input_fields() {
        let reference = json!({"type": null, "id": "item_1"});
        assert_eq!(output_item_to_input(&reference).unwrap(), reference);

        let message = json!({
            "type": "message",
            "role": "user",
            "phase": null,
            "content": "hello"
        });
        assert_eq!(output_item_to_input(&message).unwrap(), message);

        let call = json!({
            "type": "function_call",
            "call_id": "call_function_2",
            "name": "lookup",
            "arguments": "{}",
            "caller": null
        });
        assert_eq!(output_item_to_input(&call).unwrap(), call);

        let approval = json!({
            "id": null,
            "type": "mcp_approval_response",
            "request_id": "request_2",
            "approval_request_id": "request_2",
            "approve": false,
            "reason": null
        });
        assert_eq!(output_item_to_input(&approval).unwrap(), approval);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn replays_tool_search_program_and_compaction_items() {
        let tool_search_call = json!({
            "id": "tsc_1",
            "type": "tool_search_call",
            "call_id": "call_search_1",
            "execution": "client",
            "arguments": {"query": "database"},
            "status": "completed",
            "agent": {"agent_name": "router"},
            "created_by": "resp_1"
        });
        assert_eq!(
            output_item_to_input(&tool_search_call).unwrap(),
            json!({
                "id": "tsc_1",
                "type": "tool_search_call",
                "call_id": "call_search_1",
                "execution": "client",
                "arguments": {"query": "database"},
                "status": "completed",
                "agent": {"agent_name": "router"}
            })
        );

        let tools = json!([{
            "type": "function",
            "name": "lookup",
            "description": "Look up a record",
            "parameters": {"type": "object"},
            "strict": true
        }]);
        let tool_search_output = json!({
            "id": "tso_1",
            "type": "tool_search_output",
            "call_id": "call_search_1",
            "execution": "client",
            "tools": tools,
            "status": "completed",
            "created_by": "resp_1"
        });
        assert_eq!(
            output_item_to_input(&tool_search_output).unwrap(),
            json!({
                "id": "tso_1",
                "type": "tool_search_output",
                "call_id": "call_search_1",
                "execution": "client",
                "tools": tools,
                "status": "completed"
            })
        );

        let namespace_tools = json!([{
            "type": "namespace",
            "name": "loaded",
            "description": "Loaded tools",
            "tools": [{"type": "custom", "name": "nested_custom"}]
        }]);
        let namespace_output = json!({
            "type": "tool_search_output",
            "tools": namespace_tools
        });
        assert_eq!(
            output_item_to_input(&namespace_output).unwrap()["tools"],
            namespace_tools
        );

        let program = json!({
            "id": "prog_1",
            "type": "program",
            "call_id": "call_program_1",
            "code": "return await tools.lookup({});",
            "fingerprint": "opaque-fingerprint",
            "agent": {"agent_name": "router"}
        });
        assert_eq!(output_item_to_input(&program).unwrap(), program);

        let program_output = json!({
            "id": "progout_1",
            "type": "program_output",
            "call_id": "call_program_1",
            "result": "record",
            "status": "completed",
            "agent": {"agent_name": "router"}
        });
        assert_eq!(
            output_item_to_input(&program_output).unwrap(),
            program_output
        );

        let compaction = json!({
            "id": "cmp_1",
            "type": "compaction",
            "encrypted_content": "encrypted-summary",
            "agent": {"agent_name": "router"},
            "created_by": "resp_1"
        });
        assert_eq!(
            output_item_to_input(&compaction).unwrap(),
            json!({
                "id": "cmp_1",
                "type": "compaction",
                "encrypted_content": "encrypted-summary",
                "agent": {"agent_name": "router"}
            })
        );
        let trigger = json!({"id": "cmp_trigger", "type": "compaction_trigger"});
        assert_eq!(output_item_to_input(&trigger).unwrap(), trigger);
    }

    #[test]
    fn replays_additional_published_item_variants() {
        let items = json!([
            {
                "id": "rd_1",
                "type": "reasoning_deadline",
                "deadline": "2026-12-23T12:00:00Z",
                "reason": "turn_start",
                "agent": {"agent_name": "router"}
            },
            {
                "id": "ctr_1",
                "type": "current_time_reminder",
                "current_time": "2026-12-23T12:00:00Z"
            },
            {"id": "cc_1", "type": "clock_call", "call_id": "call_clock_1"},
            {
                "id": "cco_1",
                "type": "clock_call_output",
                "call_id": "call_clock_1",
                "output": "2026-12-23T12:00:00Z"
            },
            {
                "id": "cnfu_1",
                "type": "configuration_update",
                "reasoning": {"effort": "high"},
                "created_by": "resp_1"
            }
        ]);
        let converted = output_to_response_input_items(items.as_array().unwrap()).unwrap();
        assert_eq!(converted[0], items[0]);
        assert_eq!(converted[1], items[1]);
        assert_eq!(converted[2], items[2]);
        assert_eq!(converted[3], items[3]);
        assert_eq!(
            converted[4],
            json!({
                "id": "cnfu_1",
                "type": "configuration_update",
                "reasoning": {"effort": "high"}
            })
        );
    }

    #[test]
    fn rejects_multi_agent_and_agent_items_outside_authoritative_input_unions() {
        for item in [
            json!({
                "id": "mac_1",
                "type": "multi_agent_call",
                "call_id": "call_agent_1",
                "action": "send_message",
                "arguments": "{\"message\":\"hello\"}",
                "agent": {"agent_name": "worker"}
            }),
            json!({
                "id": "maco_1",
                "type": "multi_agent_call_output",
                "call_id": "call_agent_1",
                "action": "send_message",
                "output": [{"type": "output_text", "text": "hello"}]
            }),
            json!({
                "id": "amsg_1",
                "type": "agent_message",
                "author": "worker",
                "recipient": "reviewer",
                "content": [{"type": "output_text", "text": "hello", "annotations": []}]
            }),
        ] {
            assert!(output_item_to_input(&item).is_err());
            assert!(output_item_to_response_input(&item).is_err());
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn replays_video_call_variants_and_validates_execution_specific_fields() {
        let metadata = json!({
            "id": "vmc_1",
            "type": "video_metadata_call",
            "call_id": "call_video_1",
            "execution": "server",
            "file_id": "file_video_1",
            "video_id": null,
            "agent": {"agent_name": "router"},
            "created_by": "resp_1"
        });
        assert_eq!(
            output_item_to_response_input(&metadata).unwrap(),
            json!({
                "id": "vmc_1",
                "type": "video_metadata_call",
                "call_id": "call_video_1",
                "execution": "server",
                "file_id": "file_video_1",
                "video_id": null,
                "agent": {"agent_name": "router"}
            })
        );

        let metadata_output = json!({
            "type": "video_metadata_call_output",
            "call_id": "call_video_1",
            "execution": "client",
            "agent": {"agent_name": "router"},
            "output": {
                "width": 1920,
                "height": 1080,
                "duration_seconds": 10,
                "source_fps": 30,
                "has_audio": false
            }
        });
        assert_eq!(
            output_item_to_response_input(&metadata_output).unwrap(),
            metadata_output
        );

        let read = json!({
            "id": "vrc_1",
            "type": "video_read_call",
            "call_id": "call_video_1",
            "execution": "server",
            "file_id": "file_video_1",
            "agent": {"agent_name": "router"},
            "status": "completed",
            "start_seconds": 0,
            "end_seconds": 10,
            "modalities": ["frames"],
            "frames": {"fps": 1}
        });
        assert_eq!(output_item_to_response_input(&read).unwrap(), read);

        let read_output = json!({
            "type": "video_read_call_output",
            "call_id": "call_video_1",
            "execution": "server",
            "agent": {"agent_name": "router"},
            "status": "completed",
            "output": {"frames": [{
                "timestamp_seconds": 0,
                "image_url": "data:image/png;base64,AA=="
            }]}
        });
        assert_eq!(
            output_item_to_response_input(&read_output).unwrap(),
            read_output
        );

        for invalid in [
            json!({
                "id": "vmc_2",
                "type": "video_metadata_call",
                "call_id": "call_video_2",
                "execution": "client",
                "file_id": "file_video_2"
            }),
            json!({
                "id": "vrc_2",
                "type": "video_read_call",
                "call_id": "call_video_2",
                "execution": "server",
                "file_id": "file_video_2",
                "status": "in_progress",
                "start_seconds": 0,
                "end_seconds": 10,
                "modalities": ["audio"]
            }),
            json!({
                "type": "video_metadata_call_output",
                "call_id": "call_video_2",
                "execution": "client",
                "output": "metadata unavailable"
            }),
            json!({
                "type": "video_metadata_call_output",
                "call_id": "call_video_2",
                "execution": "client",
                "output": {
                    "width": 1920,
                    "height": 1080,
                    "duration_seconds": 10,
                    "has_audio": false
                }
            }),
            json!({
                "type": "video_read_call_output",
                "call_id": "call_video_2",
                "execution": "server",
                "status": "completed",
                "output": {"frames": [{"timestamp_seconds": 0}]}
            }),
        ] {
            assert!(matches!(
                output_item_to_response_input(&invalid),
                Err(Error::InvalidOutputItem { .. })
            ));
        }
    }

    #[test]
    fn rejects_non_nullable_nulls_and_preserves_nullable_content_fields() {
        let invalid = json!({
            "type": "function_call",
            "call_id": "call_1",
            "name": null,
            "arguments": "{}",
            "status": "completed"
        });
        assert!(output_item_to_input(&invalid).is_err());

        let image = json!({
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_image",
                "image_url": "https://example.com/image.png",
                "detail": null,
                "prompt_cache_breakpoint": null
            }]
        });
        let converted = output_item_to_response_input(&image).unwrap();
        assert_eq!(converted["content"][0]["detail"], Value::Null);
        assert_eq!(
            converted["content"][0]["prompt_cache_breakpoint"],
            Value::Null
        );

        let without_detail = json!({
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_image",
                "image_url": "https://example.com/image.png"
            }]
        });
        assert_eq!(
            output_item_to_response_input(&without_detail).unwrap()["content"][0]["detail"],
            "auto"
        );

        for breakpoint in [
            json!({"mode": "implicit"}),
            json!({"mode": "explicit", "ttl": "1h"}),
            json!({"ttl": "30m"}),
            json!("explicit"),
        ] {
            let item = json!({
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "hello",
                    "prompt_cache_breakpoint": breakpoint
                }]
            });
            assert!(output_item_to_response_input(&item).is_err());
        }
    }

    #[test]
    fn validates_content_parameter_nullability_and_audio_formats() {
        let message = |part| json!({"type": "message", "role": "user", "content": [part]});
        let nullable_file = json!({
            "type": "input_file",
            "file_id": "file_1",
            "filename": null,
            "file_data": null
        });
        let converted = output_item_to_response_input(&message(nullable_file.clone())).unwrap();
        assert_eq!(converted["content"][0]["filename"], Value::Null);
        assert_eq!(converted["content"][0]["file_data"], Value::Null);
        assert!(output_item_to_input(&message(nullable_file)).is_err());
        let legacy_breakpoint = message(json!({
            "type": "input_text",
            "text": "hello",
            "prompt_cache_breakpoint": null
        }));
        assert!(output_item_to_input(&legacy_breakpoint).is_err());
        assert!(output_item_to_response_input(&legacy_breakpoint).is_ok());
        assert!(
            output_item_to_response_input(&message(json!({
                "type": "input_file",
                "file_id": "file_1",
                "detail": null
            })))
            .is_err()
        );
        assert!(
            output_item_to_input(&message(json!({
                "type": "input_image",
                "image_url": "https://example.com/image.png",
                "detail": null
            })))
            .is_err()
        );

        for format in [
            json!({"type": "audio/pcm"}),
            json!({"type": "audio/pcm", "sample_rate": 7999}),
            json!({"type": "audio/pcm", "sample_rate": 8000.5}),
            json!({"type": "audio/wav", "sample_rate": 8000}),
            json!({"type": "audio/wav", "sample_rate": null}),
            json!({"type": "audio/unknown"}),
            json!({"type": "audio/wav", "extra": true}),
        ] {
            let item = message(json!({
                "type": "input_audio",
                "audio_url": "data:audio/wav;base64,AA==",
                "format": format
            }));
            assert!(
                output_item_to_response_input(&item).is_err(),
                "accepted {item}"
            );
        }
        let pcm = message(json!({
            "type": "input_audio",
            "audio_url": "data:audio/pcm;base64,AA==",
            "format": {"type": "audio/pcm", "sample_rate": 24000}
        }));
        assert!(output_item_to_response_input(&pcm).is_ok());
    }

    #[test]
    fn validates_custom_tool_output_status_by_replay_context() {
        let nullable = json!({
            "type": "custom_tool_call_output",
            "call_id": "call_1",
            "output": [{"type": "input_text", "text": "ok"}],
            "status": null
        });
        let converted = output_item_to_response_input(&nullable).unwrap();
        assert_eq!(converted["status"], Value::Null);
        assert!(output_item_to_input(&nullable).is_err());

        for status in [json!("bad"), json!(1), json!({})] {
            let item = json!({
                "type": "custom_tool_call_output",
                "call_id": "call_1",
                "output": "ok",
                "status": status
            });
            assert!(
                output_item_to_response_input(&item).is_err(),
                "accepted {item}"
            );
            assert!(output_item_to_input(&item).is_err(), "accepted {item}");
        }
        let completed = json!({
            "type": "custom_tool_call_output",
            "call_id": "call_1",
            "output": [{"type": "input_text", "text": "ok"}],
            "status": "completed"
        });
        assert_eq!(
            output_item_to_response_input(&completed).unwrap()["status"],
            "completed"
        );
        assert!(output_item_to_input(&completed).is_ok());

        for status in [Value::Null, json!("completed")] {
            let string_output = json!({
                "type": "custom_tool_call_output",
                "call_id": "call_1",
                "output": "ok",
                "status": status
            });
            let converted = output_item_to_response_input(&string_output).unwrap();
            assert!(converted.get("status").is_none());
        }
    }

    #[test]
    fn validates_per_item_status_enums() {
        for item in [
            json!({"type": "function_call", "call_id": "c", "name": "f", "arguments": "{}", "status": "bad"}),
            json!({"type": "function_call_output", "output": "ok", "status": "bad"}),
            json!({"type": "computer_call", "id": "c", "call_id": "c", "pending_safety_checks": [], "status": "bad"}),
            json!({"type": "computer_call_output", "call_id": "c", "output": {"type": "computer_screenshot"}, "status": "bad"}),
            json!({"type": "shell_call", "call_id": "c", "action": {"commands": []}, "status": "bad"}),
            json!({"type": "shell_call_output", "call_id": "c", "output": [], "status": "bad"}),
            json!({"type": "file_search_call", "id": "f", "queries": [], "status": "bad"}),
            json!({"type": "web_search_call", "id": "w", "status": "bad"}),
            json!({"type": "code_interpreter_call", "id": "c", "container_id": "container", "code": null, "outputs": null, "status": "bad"}),
            json!({"type": "image_generation_call", "id": "i", "result": null, "status": "bad"}),
            json!({"type": "mcp_call", "id": "m", "arguments": "{}", "name": "tool", "server_label": "server", "status": "bad"}),
            json!({"type": "reasoning", "id": "r", "summary": [], "status": "bad"}),
            json!({"type": "apply_patch_call", "call_id": "c", "status": "bad", "operation": {"type": "delete_file", "path": "a"}}),
            json!({"type": "apply_patch_call_output", "call_id": "c", "status": "bad"}),
        ] {
            assert!(output_item_to_input(&item).is_err(), "accepted {item}");
        }
    }

    #[test]
    fn validates_additional_tools_replay_tool_elements() {
        let valid = json!({
            "type": "additional_tools",
            "role": "developer",
            "tools": [
                {"type": "function", "name": "lookup", "strict": null, "parameters": null},
                {"type": "file_search", "vector_store_ids": ["vs_1"]},
                {"type": "computer"},
                {"type": "computer_use_preview", "environment": "linux", "display_width": 1920, "display_height": 1080},
                {"type": "web_search_2025_08_26"},
                {"type": "mcp", "server_label": "server"},
                {"type": "code_interpreter", "container": "container_1"},
                {"type": "programmatic_tool_calling"},
                {"type": "image_generation"},
                {"type": "shell"},
                {"type": "custom", "name": "custom_tool"},
                {"type": "namespace", "name": "tools", "description": "Tools", "tools": [{"type": "function", "name": "nested"}]},
                {"type": "tool_search"},
                {"type": "web_search_preview_2025_03_11"},
                {"type": "apply_patch"}
            ]
        });
        assert!(output_item_to_input(&valid).is_ok());
        assert!(output_item_to_response_input(&valid).is_ok());

        for tools in [
            json!([null]),
            json!([{}]),
            json!([{"type": "unknown"}]),
            json!([{"type": "function", "name": "lookup", "parameters": {}}]),
            json!([{"type": "namespace", "name": "tools", "description": "Tools", "tools": []}]),
            json!([{"type": "namespace", "name": "tools", "description": "Tools", "tools": [{"type": "web_search"}]}]),
            json!([{"type": "clock"}]),
            json!([{"type": "video_read"}]),
        ] {
            let mut item = valid.clone();
            item["tools"] = tools;
            assert!(output_item_to_input(&item).is_err(), "accepted {item}");
            assert!(
                output_item_to_response_input(&item).is_err(),
                "accepted {item}"
            );
        }
    }

    #[test]
    fn validates_search_code_shell_and_mcp_payloads() {
        let valid = json!([
            {
                "type": "file_search_call",
                "id": "f",
                "queries": ["q"],
                "status": "completed",
                "results": [{"file_id": "file", "attributes": null}]
            },
            {
                "type": "web_search_call",
                "id": "w",
                "status": "completed",
                "results": [{
                    "type": "image_result",
                    "image_url": "https://example.com/image.png",
                    "thumbnail_url": null,
                    "source_website_url": "https://example.com",
                    "caption": null
                }]
            },
            {
                "type": "code_interpreter_call",
                "id": "c",
                "container_id": "container",
                "code": null,
                "outputs": [{"type": "logs", "logs": "ok"}, {"type": "image", "url": "https://example.com/image.png"}],
                "status": "completed"
            },
            {
                "type": "shell_call_output",
                "call_id": "c",
                "output": [{"stdout": "out", "stderr": "err", "outcome": {"type": "exit", "exit_code": 0}}],
                "status": null
            },
            {
                "type": "mcp_list_tools",
                "id": "m",
                "server_label": "server",
                "tools": [{"name": "lookup", "input_schema": {}, "description": null, "annotations": null}]
            }
        ]);
        assert!(output_to_input_items(valid.as_array().unwrap()).is_ok());

        for item in [
            json!({"type": "file_search_call", "id": "f", "queries": [], "status": "completed", "results": [{"file_id": 7}]}),
            json!({"type": "web_search_call", "id": "w", "status": "completed", "results": [{"type": "image_result", "image_url": "https://example.com/image.png"}]}),
            json!({"type": "code_interpreter_call", "id": "c", "container_id": "container", "code": null, "outputs": [{"type": "logs"}], "status": "completed"}),
            json!({"type": "shell_call_output", "call_id": "c", "output": [{"stdout": "out", "stderr": "err", "outcome": {"type": "exit"}}]}),
            json!({"type": "mcp_list_tools", "id": "m", "server_label": "server", "tools": [{"name": "lookup"}]}),
        ] {
            assert!(output_item_to_input(&item).is_err(), "accepted {item}");
        }
    }

    #[test]
    fn validates_response_configuration_patch_screenshot_and_video_payloads() {
        let configuration = json!({
            "type": "configuration_update",
            "text": {"format": {"type": "text"}}
        });
        assert!(output_item_to_response_input(&configuration).is_ok());
        for item in [
            json!({"type": "configuration_update", "text": {}}),
            json!({"type": "configuration_update", "text": {"format": {"type": "json_schema", "name": "result"}}}),
            json!({"type": "apply_patch_call", "call_id": "c", "status": "completed", "operation": {"type": "update_file", "path": "a"}}),
            json!({"type": "computer_call_output", "call_id": "c", "output": {"type": "input_image"}}),
            json!({"type": "video_metadata_call", "id": "v", "call_id": "c", "execution": "server", "file_id": ""}),
            json!({"type": "video_metadata_call", "id": "v", "call_id": "c", "execution": "client", "video_id": ""}),
            json!({"type": "video_metadata_call", "id": "v", "call_id": "c", "execution": "client", "video_id": "x".repeat(65)}),
            json!({
                "type": "video_read_call",
                "id": "v",
                "call_id": "c",
                "execution": "client",
                "video_id": "",
                "status": "completed",
                "start_seconds": 0,
                "end_seconds": 1,
                "modalities": ["frames"],
                "frames": {"fps": 1}
            }),
            json!({
                "type": "video_read_call",
                "id": "v",
                "call_id": "c",
                "execution": "client",
                "video_id": "x".repeat(65),
                "status": "completed",
                "start_seconds": 0,
                "end_seconds": 1,
                "modalities": ["frames"],
                "frames": {"fps": 1}
            }),
            json!({
                "type": "video_read_call",
                "id": "v",
                "call_id": "c",
                "execution": "server",
                "file_id": "file",
                "status": "completed",
                "start_seconds": 0,
                "end_seconds": 1,
                "modalities": ["frames"],
                "frames": {"fps": 0}
            }),
        ] {
            assert!(
                output_item_to_response_input(&item).is_err(),
                "accepted {item}"
            );
        }

        let video_output = json!({
            "type": "video_read_call_output",
            "call_id": "c",
            "execution": "server",
            "status": "completed",
            "output": {
                "frames": [{"timestamp_seconds": 0, "image_url": "data:image/png;base64,AA=="}],
                "prompt_cache_breakpoint": null
            }
        });
        assert_eq!(
            output_item_to_response_input(&video_output).unwrap(),
            video_output
        );
    }

    #[test]
    fn validates_preserved_output_text_metadata_elements() {
        let base = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [
                {"type": "refusal", "refusal": "no"},
                {
                    "type": "output_text",
                    "text": "choice",
                    "annotations": [
                        {"type": "file_citation", "file_id": "file_1", "index": 0, "filename": "a.txt"},
                        {"type": "url_citation", "url": "https://example.com", "start_index": 0, "end_index": 1, "title": "example"},
                        {"type": "container_file_citation", "container_id": "container_1", "file_id": "file_1", "start_index": 0, "end_index": 1, "filename": "a.txt"},
                        {"type": "file_path", "file_id": "file_1", "index": 0}
                    ],
                    "logprobs": [{
                        "token": "choice",
                        "logprob": -0.5,
                        "bytes": [99],
                        "top_logprobs": [{"token": "choice", "logprob": -0.5, "bytes": [99]}]
                    }]
                }
            ]
        });
        assert!(output_item_to_input(&base).is_ok());

        for (field, invalid) in [
            ("annotations", json!([null])),
            (
                "annotations",
                json!([{"type": "url_citation", "url": "https://example.com"}]),
            ),
            ("annotations", json!([{"type": "unknown"}])),
            ("logprobs", json!([null])),
            ("logprobs", json!([{"token": "choice"}])),
            (
                "logprobs",
                json!([{"token": "choice", "logprob": -0.5, "bytes": [1.5], "top_logprobs": []}]),
            ),
            (
                "logprobs",
                json!([{"token": "choice", "logprob": -0.5, "bytes": [], "top_logprobs": [{}]}]),
            ),
        ] {
            let mut item = base.clone();
            item["content"][1][field] = invalid;
            assert!(output_item_to_input(&item).is_err(), "accepted {item}");
        }
    }

    #[test]
    fn validates_required_arrays_on_preserved_output_text() {
        let base = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [
                {"type": "refusal", "refusal": "no"},
                {"type": "output_text", "text": "choice", "annotations": [], "logprobs": []}
            ]
        });
        for part in [
            json!({"type": "output_text", "text": "choice"}),
            json!({"type": "output_text", "text": "choice", "annotations": null, "logprobs": []}),
            json!({"type": "output_text", "text": "choice", "annotations": [], "logprobs": null}),
        ] {
            let mut item = base.clone();
            item["content"][1] = part;
            assert!(output_item_to_input(&item).is_err());
        }
    }

    #[test]
    fn rejects_unsupported_union_families_and_local_shell() {
        for item in [
            json!({"type": "configuration_update", "reasoning": {"effort": "high"}}),
            json!({"type": "reasoning_deadline", "id": "r", "deadline": "2026-12-23T12:00:00Z", "reason": "activated"}),
            json!({"type": "current_time_reminder", "id": "t", "current_time": "2026-12-23T12:00:00Z"}),
            json!({"type": "clock_call", "id": "c", "call_id": "call"}),
            json!({"type": "video_metadata_call", "id": "v", "call_id": "call", "execution": "server", "file_id": "file"}),
        ] {
            assert!(output_item_to_input(&item).is_err(), "accepted {item}");
        }
        for item in [
            json!({"type": "local_shell_call", "id": "s", "call_id": "call", "action": {"commands": []}}),
            json!({"type": "local_shell_call_output", "id": "s", "call_id": "call", "output": "ok"}),
        ] {
            assert!(output_item_to_response_input(&item).is_err());
        }
    }

    #[test]
    fn rejects_malformed_and_unknown_replay_items() {
        for invalid in [
            json!(null),
            json!("message"),
            json!({"content": "hello"}),
            json!({"type": null, "role": "user", "content": "hello"}),
            json!({"type": "future_item"}),
            json!({"type": "message", "role": "assistant"}),
            json!({"type": "message", "role": "assistant", "content": [null]}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text"}]}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "refusal", "refusal": "no"}]}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_audio", "data": "audio"}]}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_audio", "data": "audio", "format": "mp4"}]}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_image"}]}),
            json!({"type": "reasoning", "id": "rs_1"}),
            json!({"type": "function_call", "call_id": "call_1", "arguments": "{}"}),
            json!({"type": "tool_search_call", "execution": "client"}),
            json!({"type": "tool_search_output", "tools": [null]}),
            json!({"type": "tool_search_output", "tools": [{"type": "function", "name": "lookup", "parameters": {}}]}),
            json!({"type": "tool_search_output", "tools": [{"type": "namespace", "name": "tools", "description": "Tools", "tools": []}]}),
            json!({"type": "program", "id": "prog_1", "call_id": "call_1", "code": "{}"}),
            json!({"type": "program_output", "id": "progout_1", "call_id": "call_1", "result": "x", "status": "failed"}),
            json!({"type": "compaction", "id": "cmp_1"}),
            json!({"type": "configuration_update"}),
        ] {
            let error = output_item_to_input(&invalid).unwrap_err();
            assert!(matches!(error, Error::InvalidOutputItem { .. }));
            assert_ne!(error.to_string(), "");
        }
        let items = [
            json!({"type": "message", "role": "user", "content": "ok"}),
            json!(7),
        ];
        assert!(matches!(
            output_to_input_items(&items),
            Err(Error::InvalidOutputItem { .. })
        ));
    }

    #[test]
    fn continuation_preserves_group_and_item_order() {
        let prior_input = [json!({"type": "message", "role": "user", "content": "old"})];
        let prior_output = json!([
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "answer"}]},
            {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "secret"},
            {"type": "function_call", "call_id": "call_1", "name": "lookup", "arguments": "{}"}
        ]);
        let new_input = json!([{"type": "message", "role": "user", "content": "new"}, "raw"]);
        let effective =
            continuation_input(&prior_input, prior_output.as_array().unwrap(), &new_input).unwrap();
        assert_eq!(effective[0], prior_input[0]);
        assert_eq!(effective[1]["content"][0]["type"], "input_text");
        assert_eq!(effective[2], prior_output[1]);
        assert_eq!(effective[3], prior_output[2]);
        assert_eq!(effective[4], new_input[0]);
        assert_eq!(effective[5], json!({"role": "user", "content": "raw"}));

        let response = json!({"output": prior_output});
        assert_eq!(
            continuation_input_from_response(&prior_input, &response, &json!("next")).unwrap(),
            continuation_input(
                &prior_input,
                prior_output.as_array().unwrap(),
                &json!("next")
            )
            .unwrap()
        );
        assert_eq!(
            output_items(&response).unwrap(),
            prior_output.as_array().unwrap()
        );
        assert_eq!(output_items(&json!({})), Err(Error::MissingOutput));
    }

    #[test]
    fn rejects_items_after_a_compaction_trigger() {
        let trigger = json!({"type": "compaction_trigger", "id": "cmp_1"});
        let message = json!({"type": "message", "role": "user", "content": "next"});
        assert!(matches!(
            output_to_input_items(&[trigger.clone(), message.clone()]),
            Err(Error::InvalidOutputItem { .. })
        ));
        assert!(matches!(
            continuation_input(std::slice::from_ref(&trigger), &[], &json!([message])),
            Err(Error::InvalidOutputItem { .. })
        ));
        assert!(matches!(
            continuation_input(&[], std::slice::from_ref(&trigger), &json!([message])),
            Err(Error::InvalidOutputItem { .. })
        ));
        assert_eq!(
            continuation_input(&[], std::slice::from_ref(&trigger), &json!([])).unwrap(),
            [trigger]
        );
    }

    #[test]
    fn validates_stateful_fields_and_defaults() {
        let state = validate_stateful_fields(&object(json!({}))).unwrap();
        assert_eq!(state.previous_response_id, None);
        assert_eq!(state.conversation_id, None);
        assert!(state.store);
        assert!(!state.background);
        assert!(!state.is_continuation());

        for (body, previous, conversation) in [
            (
                json!({"previous_response_id": "resp_1"}),
                Some("resp_1"),
                None,
            ),
            (json!({"conversation": "conv_1"}), None, Some("conv_1")),
            (
                json!({"conversation": {"id": "conv_2"}}),
                None,
                Some("conv_2"),
            ),
            (
                json!({"previous_response_id": null, "conversation": null}),
                None,
                None,
            ),
        ] {
            let state = validate_stateful_fields(&object(body)).unwrap();
            assert_eq!(state.previous_response_id.as_deref(), previous);
            assert_eq!(state.conversation_id.as_deref(), conversation);
            assert_eq!(
                state.is_continuation(),
                previous.is_some() || conversation.is_some()
            );
        }

        let state = validate_stateful_fields(&object(json!({"store": false}))).unwrap();
        assert!(!state.store);
        let state = validate_stateful_fields(&object(json!({
            "previous_response_id": "resp_1", "store": false, "background": null
        })))
        .unwrap();
        assert!(!state.store);
        assert!(!state.background);
    }

    #[test]
    fn rejects_invalid_stateful_combinations() {
        assert_eq!(
            validate_stateful_fields(&object(json!({
                "previous_response_id": "resp_1", "conversation": "conv_1"
            }))),
            Err(Error::ConflictingState)
        );
        for body in [
            json!({"previous_response_id": 1}),
            json!({"previous_response_id": ""}),
            json!({"conversation": 1}),
            json!({"conversation": {}}),
            json!({"conversation": {"id": null}}),
            json!({"store": "true"}),
            json!({"background": 1}),
        ] {
            assert!(validate_stateful_fields(&object(body)).is_err());
        }
        let state = validate_stateful_fields(&object(json!({"background": true}))).unwrap();
        assert!(state.background);
        assert_eq!(
            validate_stateful_fields(&object(json!({"background": true, "store": false}))),
            Err(Error::BackgroundRequiresStore)
        );
        assert_eq!(
            validate_stateful_fields(&object(json!({
                "background": true,
                "stream": true
            }))),
            Err(Error::BackgroundStreaming)
        );
    }

    #[test]
    fn validates_responses_stream_before_building_upstream_body() {
        for stream in [json!("true"), json!(1), json!({}), json!([])] {
            let body = object(json!({"stream": stream}));
            assert_eq!(
                validate_stateful_fields(&body),
                Err(Error::InvalidField {
                    field: "stream",
                    expectation: "a boolean or null",
                })
            );
            assert!(upstream_body(&body, None).is_err());
        }

        for body in [
            json!({}),
            json!({"stream": null}),
            json!({"stream": true}),
            json!({"stream": false}),
        ] {
            let body = object(body);
            assert!(validate_stateful_fields(&body).is_ok());
            assert!(upstream_body(&body, None).is_ok());
        }
    }

    #[test]
    fn makes_a_stateless_upstream_body() {
        let body = object(json!({
            "model": "model-a",
            "input": "new",
            "previous_response_id": "resp_1",
            "store": true,
            "background": null,
            "temperature": 0.2
        }));
        let effective = [json!("old"), json!({"type": "message"}), json!("new")];
        let upstream = upstream_body(&body, Some(&effective)).unwrap();
        assert!(!upstream.contains_key("previous_response_id"));
        assert!(!upstream.contains_key("conversation"));
        assert_eq!(upstream["store"], false);
        assert_eq!(upstream["background"], false);
        assert_eq!(upstream["input"], json!(effective));
        assert_eq!(upstream["model"], "model-a");
        assert_eq!(upstream["temperature"], 0.2);

        let body = object(json!({"input": "raw", "conversation": "conv_1"}));
        let upstream = upstream_body(&body, None).unwrap();
        assert_eq!(upstream["input"], "raw");
        assert!(!upstream.contains_key("conversation"));
        assert_eq!(upstream["store"], false);
        assert_eq!(upstream["background"], false);
        let background = upstream_body(&object(json!({"background": true})), None).unwrap();
        assert_eq!(background["background"], false);

        for input in [
            json!([{"type": "item_reference", "id": "item_1"}]),
            json!([{"id": "item_1"}]),
        ] {
            let body = object(json!({"input": input}));
            assert!(matches!(
                upstream_body(&body, None),
                Err(Error::UnsupportedItemReference)
            ));
        }
        let body = object(json!({"input": {"type": "item_reference", "id": "item_1"}}));
        assert!(matches!(
            upstream_body(&body, None),
            Err(Error::UnsupportedItemReference)
        ));
        let body = object(json!({"input": "new"}));
        let effective = [json!({"type": "item_reference", "id": "item_1"})];
        assert!(matches!(
            upstream_body(&body, Some(&effective)),
            Err(Error::UnsupportedItemReference)
        ));
    }

    #[test]
    fn rewrites_ids_and_preserves_response_fields() {
        let response = json!({
            "id": "resp_upstream",
            "object": "response",
            "status": "completed",
            "output": [{"type": "message", "content": []}],
            "conversation": {"id": "conv_upstream", "metadata": {"keep": true}},
            "conversation_id": "conv_upstream"
        });
        let rewritten = rewrite_response(&response, "resp_gateway", Some("conv_gateway")).unwrap();
        assert_eq!(rewritten["id"], "resp_gateway");
        assert_eq!(rewritten["conversation"]["id"], "conv_gateway");
        assert_eq!(rewritten["conversation"]["metadata"], json!({"keep": true}));
        assert_eq!(rewritten["conversation_id"], "conv_gateway");
        assert_eq!(rewritten["output"], response["output"]);
        assert_eq!(rewritten["status"], "completed");
        assert_eq!(response["id"], "resp_upstream");

        let without_conversation = rewrite_response(&response, "resp_gateway", None).unwrap();
        assert_eq!(
            without_conversation["conversation"],
            response["conversation"]
        );
        assert_eq!(
            without_conversation["conversation_id"],
            response["conversation_id"]
        );
        let null_conversation = rewrite_response(
            &json!({"id": "old", "conversation": null, "other": 1}),
            "new",
            Some("conv_new"),
        )
        .unwrap();
        assert_eq!(null_conversation["conversation"], json!({"id": "conv_new"}));
        assert_eq!(null_conversation["other"], 1);
        assert_eq!(
            rewrite_response(&json!([]), "new", None),
            Err(Error::InvalidResponse)
        );
    }

    #[test]
    fn identifies_terminal_events_and_extracts_their_response() {
        for (kind, terminal) in [
            ("response.completed", TerminalEvent::Completed),
            ("response.failed", TerminalEvent::Failed),
            ("response.incomplete", TerminalEvent::Incomplete),
            ("response.cancelled", TerminalEvent::Cancelled),
        ] {
            let event = json!({"type": kind, "response": {"id": "resp_1"}});
            assert_eq!(TerminalEvent::of(&event), Some(terminal));
            assert_eq!(terminal.as_str(), kind);
            assert!(is_terminal_event(&event));
            assert_eq!(terminal_response(&event).unwrap(), Some(&event["response"]));
        }
        for event in [
            json!({"type": "response.created", "response": {"id": "resp_1"}}),
            json!({"type": "response.output_text.delta"}),
            json!({"type": "error"}),
            json!({}),
        ] {
            assert!(!is_terminal_event(&event));
            assert_eq!(terminal_response(&event).unwrap(), None);
        }
        for event in [
            json!({"type": "response.completed"}),
            json!({"type": "response.failed", "response": null}),
            json!({"type": "response.cancelled", "response": []}),
        ] {
            assert_eq!(
                terminal_response(&event),
                Err(Error::MissingTerminalResponse)
            );
        }
    }
}
