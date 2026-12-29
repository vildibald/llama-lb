//! The image generation: the function that stands for it, and the pictures of a conversation, which
//! have names because a model cannot type them out.

use axum::body::Bytes;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};

use super::{
    request::{Result, unsupported},
    tools::argument,
};

/// The hosted tool and the function that stands for it have the same name.
pub const IMAGE_GENERATION: &str = "image_generation";
const PROMPT: &str = "prompt";
const IMAGES: &str = "images";

/// Smaller than a PNG, and pictures stay in the history.
const FORMAT: &str = "jpeg";
/// A JPEG cannot be transparent.
const TRANSPARENT_FORMAT: &str = "png";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Action {
    /// The model decides.
    #[default]
    Auto,
    Generate,
    Edit,
}

/// How the client has set up the tool.
#[derive(Debug, Clone, Default)]
pub struct Options {
    model: Option<String>,
    action: Action,
    /// A data URL.
    mask: Option<String>,
    /// For the image model.
    fields: Map<String, Value>,
}

/// What the model has asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Wish {
    prompt: String,
    /// The names of pictures to edit.
    images: Vec<String>,
}

/// A picture to be made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Order {
    /// The image model that the client named.
    pub model: Option<String>,
    pub prompt: String,
    /// More fields of the request.
    pub fields: Map<String, Value>,
    /// Those to edit; without any, a new one is made.
    pub pictures: Vec<Bytes>,
    pub mask: Option<Bytes>,
}

/// A picture that was made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drawn {
    /// In base64.
    pub data: String,
    /// Such as png, if it is known.
    pub format: Option<&'static str>,
}

pub fn is_tool(tool: &Value) -> bool {
    tool["type"] == IMAGE_GENERATION
}

/// The image model that a request names.
pub fn model(request: &Map<String, Value>) -> Option<&str> {
    let tools = request.get("tools")?.as_array()?;
    tools.iter().find(|tool| is_tool(tool))?["model"].as_str()
}

impl Options {
    pub fn read(tool: &Value, at: &str) -> Result<Self> {
        let mut options = Self::default();
        for (name, value) in tool.as_object().into_iter().flatten() {
            if value.is_null() {
                continue;
            }
            let wrong = |what: &str| unsupported(format!("`{at}.{name}` {what}"));
            match (name.as_str(), value.as_str()) {
                // Only the finished picture is sent.
                ("type" | "partial_images", _) => {}
                ("model", Some(model)) => options.model = Some(model.to_owned()),
                ("model", None) => return wrong("must be a string"),
                ("action", Some("auto")) => options.action = Action::Auto,
                ("action", Some("generate")) => options.action = Action::Generate,
                ("action", Some("edit")) => options.action = Action::Edit,
                ("action", _) => return wrong("must be auto, generate or edit"),
                ("output_format", Some("auto" | "png" | "jpeg" | "webp"))
                | ("output_compression", _) => {
                    options.set(name, value);
                }
                ("output_format", _) => return wrong("must be png, jpeg or webp"),
                ("input_image_mask", _) => {
                    let url = value["image_url"].as_str();
                    if url.and_then(decoded).is_none() {
                        return wrong("must have an `image_url` with a base64 data URL");
                    }
                    options.mask = url.map(str::to_owned);
                }
                // They would change what comes back, or are set by the gateway.
                (
                    "n" | "stream" | "response_format" | "prompt" | "image" | "image[]" | "images"
                    | "mask",
                    _,
                ) => return wrong("is not supported"),
                // Engines have more of their own, like seeds.
                _ => options.set(name, value),
            }
        }
        let is_transparent = options.fields.get("background") == Some(&"transparent".into());
        let format = if is_transparent {
            TRANSPARENT_FORMAT
        } else {
            FORMAT
        };
        let set = options.fields.entry("output_format");
        set.or_insert_with(|| format.into());
        Ok(options)
    }

    fn set(&mut self, name: &str, value: &Value) {
        if value != "auto" {
            self.fields.insert(name.to_owned(), value.clone());
        }
    }

    /// Offers the tool to a chat. It stays the same in a conversation, whose beginning the engines
    /// keep in memory.
    pub fn function(&self) -> Value {
        let mut properties = json!({
            PROMPT: {"type": "string", "description": "What the picture shows, or what to change in it. The image model knows nothing else of the conversation."},
        });
        let mut description = "Makes a picture with an image model and shows it to the user. You \
            do not see it yourself, so do not describe details of it, and do not link to it."
            .to_owned();
        let mut required = vec![PROMPT];
        if self.action != Action::Generate {
            description.push_str(
                " It can also edit pictures of this conversation. They are named in the order in \
                 which they appeared: image_1 is the first one, image_2 the second.",
            );
            properties[IMAGES] = json!({
                "type": "array", "items": {"type": "string"},
                "description": "Names of the pictures to edit or combine, such as image_1. Leave it out to make a new picture.",
            });
        }
        if self.action == Action::Edit {
            properties[IMAGES]["description"] =
                "Names of the pictures to edit or combine, such as image_1.".into();
            required.push(IMAGES);
        }
        json!({"type": "function", "function": {
            "name": IMAGE_GENERATION,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false,
            },
        }})
    }

    /// Finds the pictures the model has named, or tells it what is wrong.
    pub fn order(
        &self,
        request: &Map<String, Value>,
        wish: &Wish,
    ) -> std::result::Result<Order, String> {
        if wish.prompt.trim().is_empty() {
            return Err("`prompt` is missing".to_owned());
        }
        let names = match self.action {
            Action::Generate => &[][..],
            Action::Edit if wish.images.is_empty() => {
                return Err("`images` must name the pictures to edit".to_owned());
            }
            _ => &wish.images,
        };
        let gallery = Gallery::new(request);
        let pictures = names.iter().map(|name| gallery.picture(name));
        let pictures = pictures.collect::<std::result::Result<Vec<_>, _>>()?;
        // It belongs to a picture.
        let mask = self.mask.as_deref().filter(|_| !pictures.is_empty());
        Ok(Order {
            model: self.model.clone(),
            prompt: wish.prompt.clone(),
            fields: self.fields.clone(),
            mask: mask.and_then(decoded),
            pictures,
        })
    }
}

impl Wish {
    pub fn read(arguments: &str) -> Self {
        let name = |name: &Value| match name {
            Value::String(name) => Some(name.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        };
        let parsed = serde_json::from_str::<Value>(arguments).unwrap_or_default();
        let images = match &parsed[IMAGES] {
            Value::Array(names) => names.iter().filter_map(name).collect(),
            // Models may leave out the brackets.
            single => name(single)
                .filter(|name| !name.is_empty())
                .into_iter()
                .collect(),
        };
        Self {
            prompt: argument(arguments, PROMPT),
            images,
        }
    }
}

/// The pictures of a conversation in the order in which they appeared.
pub struct Gallery<'a> {
    /// The place of the item, and base64 or an address.
    pictures: Vec<(usize, &'a str)>,
}

impl<'a> Gallery<'a> {
    pub fn new(request: &'a Map<String, Value>) -> Self {
        let mut pictures = Vec::new();
        let items = request.get("input").and_then(Value::as_array);
        for (i, item) in items.into_iter().flatten().enumerate() {
            if item["type"] == "image_generation_call" {
                pictures.extend(result(item).map(|data| (i, data)));
            }
            let parts = [&item["content"], &item["output"]];
            let parts = parts.into_iter().filter_map(Value::as_array).flatten();
            let shown = parts.filter(|part| part["type"] == "input_image");
            pictures.extend(shown.filter_map(|part| Some((i, part["image_url"].as_str()?))));
        }
        Self { pictures }
    }

    /// The name of the picture that the `item`th item has made.
    fn name(&self, item: usize) -> Option<String> {
        let place = self.pictures.iter().position(|(i, _)| *i == item)?;
        Some(format!("image_{}", place + 1))
    }

    fn picture(&self, name: &str) -> std::result::Result<Bytes, String> {
        let number = name.trim().trim_start_matches("image_").parse::<usize>();
        let place = number.ok().and_then(|number| number.checked_sub(1));
        let Some((_, picture)) = place.and_then(|place| self.pictures.get(place)) else {
            return Err(match self.pictures.len() {
                0 => format!("there is no picture {name:?}, because there are none yet"),
                last => format!("there is no picture {name:?}, only image_1 to image_{last}"),
            });
        };
        if picture.contains("://") {
            // Fetching it could lead into the local network.
            return Err(format!(
                "{name:?} is only known by its address, so it cannot be edited"
            ));
        }
        decoded(picture).ok_or_else(|| format!("{name:?} is damaged"))
    }

    /// What the model gets to know about the picture of the `i`th item.
    pub fn told(&self, item: &Value, i: usize) -> String {
        if item["status"] == "failed" {
            let why = item["error"]["message"].as_str();
            return format!(
                "The picture was not made: {}",
                why.unwrap_or("the image model failed")
            );
        }
        self.name(i).map_or_else(
            || "The picture is no longer available.".to_owned(),
            |name| {
                format!(
                    "The picture was made, and the user sees it. Its name is {name}. To change \
                     it, pass this name in `images`."
                )
            },
        )
    }
}

/// The base64 of a picture that was made.
fn result(item: &Value) -> Option<&str> {
    item["result"].as_str().filter(|data| !data.is_empty())
}

/// The bytes of a data URL, or of base64 alone.
pub fn decoded(picture: &str) -> Option<Bytes> {
    let data = if let Some(url) = picture.strip_prefix("data:") {
        let (kind, data) = url.split_once(',')?;
        kind.ends_with(";base64").then_some(data)?
    } else {
        picture
    };
    let data = STANDARD.decode(data).ok()?;
    (!data.is_empty()).then(|| data.into())
}

/// The arguments with which the chat has made a picture.
pub fn arguments(item: &Value) -> String {
    let prompt = item["revised_prompt"].as_str().unwrap_or_default();
    json!({ PROMPT: prompt }).to_string()
}

pub fn started(id: &Value) -> Value {
    json!({"id": id, "type": "image_generation_call", "status": "in_progress", "result": null})
}

pub fn made(id: &Value, wish: &Wish, options: &Options, drawn: Drawn) -> Value {
    let mut item = json!({
        "id": id, "type": "image_generation_call", "status": "completed",
        "action": options.action_of(wish), "revised_prompt": wish.prompt,
    });
    for name in ["size", "quality", "background", "output_format"] {
        if let Some(value) = options.fields.get(name).filter(|value| value.is_string()) {
            item[name] = value.clone();
        }
    }
    if let Some(format) = drawn.format {
        item["output_format"] = format.into();
    }
    item["result"] = drawn.data.into();
    item
}

/// This item has no other status for what was not made.
pub fn failed(id: &Value, wish: &Wish, options: &Options, message: &str) -> Value {
    json!({
        "id": id, "type": "image_generation_call", "status": "failed",
        "action": options.action_of(wish), "revised_prompt": wish.prompt,
        "error": {"code": "image_generation_failed", "message": message}, "result": null,
    })
}

impl Options {
    /// What was done in the end.
    fn action_of(&self, wish: &Wish) -> &'static str {
        if self.action == Action::Generate || wish.images.is_empty() {
            "generate"
        } else {
            "edit"
        }
    }
}
