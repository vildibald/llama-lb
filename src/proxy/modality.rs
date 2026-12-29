//! What kinds of content a request carries and asks for.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use super::{forward::Endpoint, media::MediaBody, responses_chat};
use crate::{
    config::{Api, Modality, Model},
    live::Snapshot,
    router::{EndpointKind, Needs},
};

/// The needs of a chat, message, completion or Responses request. Text input is taken for granted.
pub fn of_text(body: &Map<String, Value>) -> Needs {
    let mut input = BTreeSet::new();
    for field in ["messages", "input"] {
        if let Some(value) = body.get(field) {
            parts(value, &mut input);
        }
    }
    if responses_chat::needs_computer(body) {
        // The first request has no screenshot yet, but the next ones do.
        input.insert(Modality::Image);
    }
    let mut output: BTreeSet<Modality> = body
        .get("modalities")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|name| match name.as_str()? {
            "text" => Some(Modality::Text),
            "audio" => Some(Modality::Audio),
            "image" => Some(Modality::Image),
            "video" => Some(Modality::Video),
            _ => None,
        })
        .collect();
    if output.is_empty() {
        output.insert(Modality::Text);
    }
    Needs {
        input,
        output,
        is_edit: false,
    }
}

/// The needs of a request for vectors, which are no kind of content.
pub fn of_embeddings(body: &Map<String, Value>) -> Needs {
    Needs {
        output: BTreeSet::new(),
        ..of_text(body)
    }
}

/// Collects the media of messages, content parts and tool results. Arguments of tool calls are not
/// content, so only `content` and `output` are followed.
fn parts(value: &Value, found: &mut BTreeSet<Modality>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| parts(item, found)),
        Value::Object(part) => {
            match part.get("type").and_then(Value::as_str) {
                Some("image" | "image_url" | "input_image" | "computer_screenshot") => {
                    found.insert(Modality::Image);
                }
                Some("input_audio" | "audio_url") => {
                    found.insert(Modality::Audio);
                }
                Some("video_url" | "input_video" | "input_video_reference") => {
                    found.insert(Modality::Video);
                }
                _ => {}
            }
            for field in ["content", "output"] {
                if let Some(value) = part.get(field) {
                    parts(value, found);
                }
            }
        }
        _ => {}
    }
}

/// The needs of an image or video request.
pub fn of_media(endpoint: Endpoint, body: &MediaBody) -> Needs {
    let mut input: BTreeSet<Modality> = body.media_types().filter_map(of_content_type).collect();
    // An edit changes a picture, unless it is a video upscaler's.
    let is_edit = matches!(endpoint.path, "/v1/images/edits" | "/v1/images/mask");
    if is_edit && !input.contains(&Modality::Video) {
        input.insert(Modality::Image);
    }
    let output = if endpoint.kind == EndpointKind::Videos {
        Modality::Video
    } else {
        Modality::Image
    };
    Needs {
        input,
        output: BTreeSet::from([output]),
        is_edit,
    }
}

fn of_content_type(content_type: &str) -> Option<Modality> {
    match content_type.split_once('/')?.0 {
        "image" => Some(Modality::Image),
        "audio" => Some(Modality::Audio),
        "video" => Some(Modality::Video),
        _ => None,
    }
}

/// What the enabled backends of a model take and make together.
pub fn of_model(snapshot: &Snapshot, model: &Model) -> (BTreeSet<Modality>, BTreeSet<Modality>) {
    let config = snapshot.config();
    let backends = snapshot
        .backends()
        .map(|(backend, _)| backend)
        .filter(|backend| backend.enabled && backend.model == model.name);
    let (mut input, mut output) = (BTreeSet::new(), BTreeSet::new());
    for backend in backends {
        input.extend(config.inputs(backend));
        output.extend(config.outputs(backend));
    }
    (input, output)
}

/// The formats that the enabled backends of a model take together, always in the same order.
pub fn formats_of_model(snapshot: &Snapshot, model: &Model) -> Vec<Api> {
    let backends: Vec<_> = snapshot
        .backends()
        .map(|(backend, _)| backend)
        .filter(|backend| backend.enabled && backend.model == model.name)
        .collect();
    let formats = [
        Api::OpenAi,
        Api::Anthropic,
        Api::Responses,
        Api::Embeddings,
        Api::Images,
        Api::Videos,
    ];
    let is_taken = |api: &Api| {
        backends.iter().any(|backend| {
            backend.serves(*api) || (*api == Api::Responses && backend.emulates_responses())
        })
    };
    formats.into_iter().filter(is_taken).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn text(body: &Value) -> Needs {
        of_text(body.as_object().unwrap())
    }

    #[test]
    fn finds_media_in_every_format() {
        use Modality::{Audio, Image, Text, Video};
        for (body, input) in [
            (json!({"prompt": "hi"}), vec![]),
            (
                json!({"messages": [{"role": "user", "content": "hi"}]}),
                vec![],
            ),
            (
                json!({"messages": [{"content": [{"type": "image_url"}, {"type": "input_audio"}]}]}),
                vec![Image, Audio],
            ),
            (
                json!({"messages": [{"content": [
                    {"type": "tool_result", "content": [{"type": "image"}]},
                ]}]}),
                vec![Image],
            ),
            (
                json!({"messages": [{"content": [
                    {"type": "tool_use", "input": {"type": "image"}},
                ]}]}),
                vec![],
            ),
            (
                json!({"input": [
                    {"type": "computer_call_output", "output": {"type": "computer_screenshot"}},
                    {"role": "user", "content": [{"type": "input_video"}]},
                ]}),
                vec![Image, Video],
            ),
        ] {
            let needs = text(&body);
            assert_eq!(needs.input, input.into_iter().collect(), "{body}");
            assert_eq!(needs.output, BTreeSet::from([Text]), "{body}");
        }
        let spoken = text(&json!({"modalities": ["text", "audio"]}));
        assert_eq!(spoken.output, BTreeSet::from([Text, Audio]));
    }

    #[test]
    fn media_requests_need_what_they_attach_and_make() {
        use Modality::{Image, Video};
        let endpoint = |path, kind| Endpoint {
            path,
            api: Api::Images,
            kind,
            takes_slot: true,
        };
        let of = |path, kind, body: Value| {
            let body = MediaBody::Json(body.as_object().unwrap().clone());
            let needs = of_media(endpoint(path, kind), &body);
            (needs.input, needs.output)
        };
        let images = EndpointKind::Images;
        assert_eq!(
            of("/v1/images/generations", images, json!({"prompt": "x"})),
            (BTreeSet::new(), BTreeSet::from([Image]))
        );
        assert_eq!(
            of("/v1/images/edits", images, json!({"image": "file_1"})),
            (BTreeSet::from([Image]), BTreeSet::from([Image]))
        );
        let body = json!({"reference": [{"url": "data:video/mp4;base64,AA=="}]});
        assert_eq!(
            of("/v1/videos", EndpointKind::Videos, body),
            (BTreeSet::from([Video]), BTreeSet::from([Video]))
        );
    }
}
