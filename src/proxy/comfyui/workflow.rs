//! Translates workflows of `ComfyUI` into tasks for `WanGP`.
//!
//! `WanGP` does everything between the prompt and the file by itself. So a workflow must be one of the
//! usual ones, from one sampler to one output, and whatever `WanGP` would do differently is refused at
//! the node that asks for it.

use std::collections::{BTreeMap, HashMap};

use axum::body::Bytes;
use serde_json::{Map, Value, json};

use super::nodes::{self, Field, Names, Node};
use crate::proxy::wan2gp::{Kind, Task};

/// Far more than any workflow that can be translated has.
const MAX_NODES: usize = 500;

/// A workflow that can be executed.
#[derive(Debug)]
pub struct Workflow {
    pub task: Task,
    /// The ids of the nodes in the order of their execution. The last one is the output.
    pub nodes: Vec<String>,
    /// The node that takes the time.
    pub sampler: String,
}

/// What a workflow is checked against.
pub struct Server<'a> {
    pub names: Names,
    pub capabilities: Value,
    /// Finds an uploaded picture.
    pub picture: &'a (dyn Fn(&str) -> Option<Bytes> + Sync),
}

/// Something wrong with a node, or with the workflow if there is no node.
#[derive(Debug)]
struct Problem {
    node: Option<String>,
    kind: &'static str,
    message: &'static str,
    details: String,
    input: Option<&'static str>,
}

type Result<T> = std::result::Result<T, Problem>;

#[derive(Clone, Copy)]
struct Step<'a> {
    id: &'a str,
    node: &'static Node,
    inputs: &'a Map<String, Value>,
}

struct Graph<'a> {
    prompt: &'a Map<String, Value>,
    server: &'a Server<'a>,
}

/// Translates a workflow in the API format, or returns the answer of `ComfyUI` to a wrong one.
pub fn translate(prompt: &Value, server: &Server<'_>) -> std::result::Result<Workflow, Value> {
    let empty = Map::new();
    let prompt = prompt.as_object().unwrap_or(&empty);
    let graph = Graph { prompt, server };
    graph
        .output()
        .and_then(|output| graph.build(output))
        .map_err(|p| graph.refusal(&p))
}

impl Problem {
    const fn new(kind: &'static str, message: &'static str, details: String) -> Self {
        Self {
            node: None,
            kind,
            message,
            details,
            input: None,
        }
    }
}

impl Step<'_> {
    /// Something `ComfyUI` can do and `WanGP` cannot.
    fn unsupported(&self, input: &'static str, details: impl Into<String>) -> Problem {
        self.problem(input, "unsupported", "Not supported by WanGP", details)
    }

    fn problem(
        &self,
        input: &'static str,
        kind: &'static str,
        message: &'static str,
        details: impl Into<String>,
    ) -> Problem {
        Problem {
            node: Some(self.id.to_owned()),
            input: Some(input),
            ..Problem::new(kind, message, details.into())
        }
    }

    fn whole(&self, input: &str) -> u64 {
        self.inputs.get(input).and_then(whole).unwrap_or_default()
    }

    fn number(&self, input: &str) -> f64 {
        self.inputs.get(input).and_then(number).unwrap_or_default()
    }

    fn text(&self, input: &str) -> &str {
        let value = self.inputs.get(input);
        value.and_then(Value::as_str).unwrap_or_default()
    }

    /// The node an input is connected to, with the number of its output.
    fn link(&self, input: &str) -> Option<(&str, usize)> {
        link(self.inputs.get(input)?)
    }

    fn size(&self) -> String {
        format!("{}x{}", self.whole("width"), self.whole("height"))
    }
}

fn link(value: &Value) -> Option<(&str, usize)> {
    let [id, output] = value.as_array()?.as_slice() else {
        return None;
    };
    Some((id.as_str()?, usize::try_from(output.as_u64()?).ok()?))
}

/// `ComfyUI` also takes numbers in quotes.
fn number(value: &Value) -> Option<f64> {
    let number = match value {
        Value::String(text) => text.trim().parse().ok(),
        other => other.as_f64(),
    };
    number.filter(|number: &f64| number.is_finite())
}

fn whole(value: &Value) -> Option<u64> {
    match value {
        Value::String(text) => text.trim().parse().ok(),
        other => other.as_u64().or_else(|| {
            let number = other.as_f64()?;
            let is_whole = number.fract() == 0.0 && (0.0..1e15).contains(&number);
            is_whole.then(|| format!("{number:.0}").parse().ok())?
        }),
    }
}

impl<'a> Graph<'a> {
    /// Finds the only output, after a look at all nodes.
    fn output(&self) -> Result<Step<'a>> {
        if self.prompt.len() > MAX_NODES {
            let details = format!("there can be {MAX_NODES}");
            return Err(Problem::new("invalid_prompt", "Too many nodes", details));
        }
        let mut outputs = Vec::new();
        for id in self.prompt.keys() {
            let step = self.step(id)?;
            if step.node.is_output {
                outputs.push(step);
            }
        }
        match outputs.as_slice() {
            [] => Err(Problem::new(
                "prompt_no_outputs",
                "Prompt has no outputs",
                String::new(),
            )),
            [output] => Ok(*output),
            [_, second, ..] => {
                let input = second.node.required[0].0;
                Err(second.unsupported(input, "a workflow can have only one output"))
            }
        }
    }

    fn step(&self, id: &'a str) -> Result<Step<'a>> {
        let node = self.prompt.get(id);
        let class = node.and_then(|node| node["class_type"].as_str());
        let found = class.and_then(nodes::find);
        let inputs = node.and_then(|node| node["inputs"].as_object());
        match (found, inputs) {
            (Some(node), Some(inputs)) => Ok(Step { id, node, inputs }),
            (None, _) => {
                let details = class.map_or_else(
                    || format!("Node ID '#{id}' has no class_type"),
                    |class| format!("Node ID '#{id}': llama-lb cannot translate {class} for WanGP"),
                );
                Err(Problem::new(
                    "missing_node_type",
                    "Cannot execute because a node does not exist",
                    details,
                ))
            }
            (_, None) => Err(Problem::new(
                "invalid_prompt",
                "Cannot execute because a node has no inputs",
                format!("Node ID '#{id}'"),
            )),
        }
    }

    /// Checks the inputs of a node and of all before it, and notes the order.
    fn check(
        &self,
        step: Step<'a>,
        // Whether a node was left again.
        seen: &mut HashMap<&'a str, bool>,
        order: &mut Vec<String>,
    ) -> Result<()> {
        seen.insert(step.id, false);
        for (is_required, fields) in [(true, step.node.required), (false, step.node.optional)] {
            for (name, field) in fields {
                let Some(value) = step.inputs.get(*name) else {
                    if is_required {
                        let message = "Required input is missing";
                        return Err(step.problem(name, "required_input_missing", message, *name));
                    }
                    continue;
                };
                let Field::Link(kind) = field else {
                    self.check_value(step, name, *field, value)?;
                    continue;
                };
                let (before, output) = self.linked(step, name)?;
                let given = before.node.outputs.get(output).map(|(kind, _)| *kind);
                if given != Some(kind) {
                    let message = "Return type mismatch between linked nodes";
                    let given = given.unwrap_or("nothing");
                    let details =
                        format!("{name}, received_type({given}) mismatch input_type({kind})");
                    return Err(step.problem(name, "return_type_mismatch", message, details));
                }
                match seen.get(before.id) {
                    None => self.check(before, seen, order)?,
                    Some(true) => {}
                    Some(false) => {
                        let message = "Dependency cycle detected";
                        return Err(step.problem(name, "dependency_cycle", message, *name));
                    }
                }
            }
        }
        seen.insert(step.id, true);
        order.push(step.id.to_owned());
        Ok(())
    }

    fn check_value(
        &self,
        step: Step<'_>,
        name: &'static str,
        field: Field,
        value: &Value,
    ) -> Result<()> {
        let names = &self.server.names;
        let wrong_type = || {
            let details = format!("{name}, {value}");
            let message = "Failed to convert an input value";
            Err(step.problem(name, "invalid_input_type", message, details))
        };
        let in_range = |value: f64, min: f64, max: f64| {
            let (kind, message, limit) = if value < min {
                (
                    "value_smaller_than_min",
                    "Value is smaller than the minimum",
                    min,
                )
            } else if value > max {
                (
                    "value_bigger_than_max",
                    "Value is bigger than the maximum",
                    max,
                )
            } else {
                return Ok(());
            };
            Err(step.problem(
                name,
                kind,
                message,
                format!("{name}: {value}, limit {limit}"),
            ))
        };
        let in_list = |choices: &[&str]| {
            if value.as_str().is_some_and(|value| choices.contains(&value)) {
                return Ok(());
            }
            // Long lists hide the message.
            let shown: Vec<_> = choices.iter().take(20).collect();
            let details = format!("{name}: {value} not in {shown:?}");
            Err(step.problem(name, "value_not_in_list", "Value not in list", details))
        };
        match field {
            Field::Link(_) => Ok(()),
            #[expect(clippy::cast_precision_loss, reason = "the limits are far apart")]
            Field::Int(_, min, max, _) => match (whole(value), number(value)) {
                (Some(value), _) => in_range(value as f64, min as f64, max as f64),
                (None, Some(value)) if value < 0.0 => in_range(value, min as f64, max as f64),
                _ => wrong_type(),
            },
            Field::Float(_, min, max, _) => {
                number(value).map_or_else(wrong_type, |value| in_range(value, min, max))
            }
            Field::Text(_) if value.is_string() => Ok(()),
            Field::Text(_) => wrong_type(),
            Field::Choice(choices) => in_list(choices),
            Field::Model => in_list(&[&names.model]),
            Field::Lora => in_list(&names.loras.iter().map(String::as_str).collect::<Vec<_>>()),
            Field::Picture => self.picture(step, name).map(|_| ()),
        }
    }

    fn picture(&self, step: Step<'_>, name: &'static str) -> Result<Bytes> {
        let file = step.text(name);
        (self.server.picture)(file).ok_or_else(|| {
            let details =
                format!("{name} - Invalid image file: {file}. Uploads are kept for an hour.");
            let message = "Custom validation failed for node";
            step.problem(name, "custom_validation_failed", message, details)
        })
    }

    /// The node an input is connected to.
    fn linked(&self, step: Step<'a>, input: &'static str) -> Result<(Step<'a>, usize)> {
        let value = step.inputs.get(input);
        let Some((id, output)) = value.and_then(link) else {
            let message = "Bad linked input, must be a length-2 list of [node_id, slot_index]";
            return Err(step.problem(input, "bad_linked_input", message, input));
        };
        // The key lives as long as the prompt.
        let Some((id, _)) = self.prompt.get_key_value(id) else {
            let message = "Bad linked input, the node does not exist";
            return Err(step.problem(input, "bad_linked_input", message, input));
        };
        Ok((self.step(id)?, output))
    }

    /// The node an input is connected to, which must be one of those named.
    fn after(&self, step: Step<'a>, input: &'static str, names: &[&str]) -> Result<Step<'a>> {
        let (before, _) = self.linked(step, input)?;
        if names.contains(&before.node.name) {
            return Ok(before);
        }
        let details = format!(
            "{input} must come from {}, not from {}",
            names.join(" or "),
            before.node.name
        );
        Err(step.unsupported(input, details))
    }

    fn build(&self, output: Step<'a>) -> Result<Workflow> {
        let mut nodes = Vec::new();
        self.check(output, &mut HashMap::new(), &mut nodes)?;
        let (kind, decode) = if output.node.name == "SaveVideo" {
            let create = self.after(output, "video", &["CreateVideo"])?;
            let fps = self.server.capabilities["fps"].as_f64();
            if let Some(fps) = fps.filter(|fps| (fps - create.number("fps")).abs() > 0.01) {
                let details = format!("this model makes {fps} frames per second");
                return Err(create.unsupported("fps", details));
            }
            (Kind::Video, self.after(create, "images", &["VAEDecode"])?)
        } else {
            (Kind::Image, self.after(output, "images", &["VAEDecode"])?)
        };
        let sampler = self.after(decode, "samples", &["KSampler"])?;
        let mut task = Task::new(kind);
        task.set("seed", sampler.whole("seed"));
        task.set("num_inference_steps", sampler.whole("steps"));
        task.set("guidance_scale", sampler.number("cfg"));
        self.add_model(&mut task, sampler)?;
        self.add_prompts(&mut task, sampler)?;
        self.add_latent(&mut task, sampler, output)?;
        Ok(Workflow {
            task,
            nodes,
            sampler: sampler.id.to_owned(),
        })
    }

    fn add_model(&self, task: &mut Task, sampler: Step<'a>) -> Result<()> {
        let mut loras = Vec::new();
        let mut step = sampler;
        while step.inputs.contains_key("model") {
            let names = [
                "ModelSamplingSD3",
                "LoraLoaderModelOnly",
                "UNETLoader",
                "CheckpointLoaderSimple",
            ];
            step = self.after(step, "model", &names)?;
            if step.node.name == "LoraLoaderModelOnly" {
                let (name, scale) = (step.text("lora_name"), step.number("strength_model"));
                loras.push(json!({"name": name, "scale": scale}));
            } else if step.node.name == "ModelSamplingSD3"
                && !task.settings.contains_key("flow_shift")
            {
                // The one next to the sampler replaces those before it.
                task.set("flow_shift", step.number("shift"));
            }
        }
        if !loras.is_empty() {
            // In the order they are loaded.
            loras.reverse();
            task.set("loras", loras);
        }
        Ok(())
    }

    fn add_prompts(&self, task: &mut Task, sampler: Step<'a>) -> Result<()> {
        let (latent, _) = self.linked(sampler, "latent_image")?;
        let is_wan = latent.node.name == "WanImageToVideo";
        for (index, input, setting) in [
            (0, "positive", "prompt"),
            (1, "negative", "negative_prompt"),
        ] {
            let mut step = self.after(sampler, input, &["CLIPTextEncode", "WanImageToVideo"])?;
            // It puts its picture into all three outputs.
            let is_whole = sampler.link(input) == Some((latent.id, index));
            if is_whole != is_wan || (step.node.name == "WanImageToVideo") != is_wan {
                let details = "all three outputs of WanImageToVideo belong to one sampler";
                return Err(sampler.unsupported(input, details));
            }
            if is_wan {
                step = self.after(step, input, &["CLIPTextEncode"])?;
            }
            task.set(setting, step.text("text"));
        }
        Ok(())
    }

    fn add_latent(&self, task: &mut Task, sampler: Step<'a>, output: Step<'a>) -> Result<()> {
        let latents = [
            "EmptyLatentImage",
            "EmptySD3LatentImage",
            "EmptyHunyuanLatentVideo",
            "WanImageToVideo",
            "VAEEncode",
        ];
        let latent = self.after(sampler, "latent_image", &latents)?;
        let input = output.node.required[0].0;
        let is_video = task.kind == Kind::Video;
        if latent.node.name == "VAEEncode" {
            if is_video {
                return Err(output.unsupported(input, "a video cannot start from VAEEncode"));
            }
            return self.add_guide(task, sampler, latent);
        }
        if sampler.number("denoise") < 1.0 {
            let details = "without a picture from VAEEncode, denoise must be 1";
            return Err(sampler.unsupported("denoise", details));
        }
        task.set("resolution", latent.size());
        let batch = latent.whole("batch_size");
        if !latent.inputs.contains_key("length") {
            if is_video {
                let details = "a video needs EmptyHunyuanLatentVideo or WanImageToVideo";
                return Err(output.unsupported(input, details));
            }
            task.set("batch_size", batch);
            return Ok(());
        }
        let length = latent.whole("length");
        if !is_video {
            if length > 1 || latent.node.name == "WanImageToVideo" {
                let details = "a video must end with CreateVideo and SaveVideo";
                return Err(output.unsupported(input, details));
            }
            task.set("batch_size", batch);
            return Ok(());
        }
        if batch > 1 {
            return Err(latent.unsupported("batch_size", "only one video can be made at a time"));
        }
        task.set("video_length", length);
        if latent.inputs.contains_key("start_image") {
            if self.server.capabilities["first_frame"] == false {
                let details = "this model cannot start with a picture";
                return Err(latent.unsupported("start_image", details));
            }
            let picture = self.after(latent, "start_image", &["LoadImage"])?;
            task.files
                .push(("image_start", self.picture(picture, "image")?));
        }
        Ok(())
    }

    /// Starts from a picture instead of noise.
    fn add_guide(&self, task: &mut Task, sampler: Step<'a>, latent: Step<'a>) -> Result<()> {
        if self.server.capabilities["image_to_image"] != true {
            let details = "this model cannot start from a picture";
            return Err(sampler.unsupported("latent_image", details));
        }
        let load = self.after(latent, "pixels", &["LoadImage"])?;
        let picture = self.picture(load, "image")?;
        // As in ComfyUI, the result is as large as the picture.
        if let Ok(size) = imagesize::blob_size(&picture) {
            task.set("resolution", format!("{}x{}", size.width, size.height));
        }
        task.set("denoising_strength", sampler.number("denoise"));
        task.files.push(("image_guide", picture));
        Ok(())
    }

    /// A problem in the format of `ComfyUI`.
    fn refusal(&self, problem: &Problem) -> Value {
        let Problem {
            node,
            kind,
            message,
            details,
            input,
        } = problem;
        let error = |extra: Value| json!({"type": kind, "message": message, "details": details, "extra_info": extra});
        let Some(id) = node else {
            return json!({"error": error(json!({})), "node_errors": {}});
        };
        let outputs: Vec<_> = self
            .prompt
            .iter()
            .filter(|(_, node)| {
                let node = node["class_type"].as_str().and_then(nodes::find);
                node.is_some_and(|node| node.is_output)
            })
            .map(|(id, _)| id)
            .collect();
        let nodes = BTreeMap::from([(
            id,
            json!({
                "errors": [error(json!({"input_name": input}))],
                "dependent_outputs": outputs,
                "class_type": self.prompt[id.as_str()]["class_type"],
            }),
        )]);
        json!({
            "error": {
                "type": "prompt_outputs_failed_validation",
                "message": "Prompt outputs failed validation",
                "details": format!("{message}: {details}"),
                "extra_info": {},
            },
            "node_errors": nodes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The smallest PNG header that has a size.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        data.extend(width.to_be_bytes());
        data.extend(height.to_be_bytes());
        data.extend([8, 2, 0, 0, 0]);
        data
    }

    fn image() -> Value {
        json!({
            "3": {"class_type": "KSampler", "inputs": {
                "model": ["4", 0], "seed": u64::MAX, "steps": 8, "cfg": 1.5,
                "sampler_name": "euler", "scheduler": "simple", "positive": ["6", 0],
                "negative": ["7", 0], "latent_image": ["5", 0], "denoise": 1,
            }},
            "4": {"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": "wan"}},
            "5": {"class_type": "EmptyLatentImage", "inputs": {
                "width": 1024, "height": "768", "batch_size": 2,
            }},
            "6": {"class_type": "CLIPTextEncode", "inputs": {"text": "a cat", "clip": ["4", 1]}},
            "7": {"class_type": "CLIPTextEncode", "inputs": {"text": "fog", "clip": ["4", 1]}},
            "8": {"class_type": "VAEDecode", "inputs": {"samples": ["3", 0], "vae": ["4", 2]}},
            "9": {"class_type": "SaveImage", "inputs": {
                "images": ["8", 0], "filename_prefix": "x",
            }},
        })
    }

    /// The usual workflow of Wan that starts with a picture.
    fn video() -> Value {
        json!({
            "1": {"class_type": "UNETLoader", "inputs": {
                "unet_name": "wan", "weight_dtype": "default",
            }},
            "2": {"class_type": "CLIPLoader", "inputs": {"clip_name": "wan", "type": "wan"}},
            "3": {"class_type": "VAELoader", "inputs": {"vae_name": "wan"}},
            "4": {"class_type": "LoraLoaderModelOnly", "inputs": {
                "model": ["1", 0], "lora_name": "first", "strength_model": 0.5,
            }},
            "5": {"class_type": "LoraLoaderModelOnly", "inputs": {
                "model": ["4", 0], "lora_name": "second", "strength_model": 1,
            }},
            "6": {"class_type": "ModelSamplingSD3", "inputs": {"model": ["5", 0], "shift": 8}},
            "7": {"class_type": "CLIPTextEncode", "inputs": {"text": "waves", "clip": ["2", 0]}},
            "8": {"class_type": "CLIPTextEncode", "inputs": {"text": "", "clip": ["2", 0]}},
            "9": {"class_type": "LoadImage", "inputs": {"image": "start.png"}},
            "10": {"class_type": "WanImageToVideo", "inputs": {
                "positive": ["7", 0], "negative": ["8", 0], "vae": ["3", 0], "width": 832,
                "height": 480, "length": 81, "batch_size": 1, "start_image": ["9", 0],
            }},
            "11": {"class_type": "KSampler", "inputs": {
                "model": ["6", 0], "seed": 7, "steps": 20, "cfg": 5, "sampler_name": "uni_pc",
                "scheduler": "simple", "positive": ["10", 0], "negative": ["10", 1],
                "latent_image": ["10", 2], "denoise": 1.0,
            }},
            "12": {"class_type": "VAEDecode", "inputs": {"samples": ["11", 0], "vae": ["3", 0]}},
            "13": {"class_type": "CreateVideo", "inputs": {"images": ["12", 0], "fps": 24}},
            "14": {"class_type": "SaveVideo", "inputs": {
                "video": ["13", 0], "filename_prefix": "v", "format": "auto", "codec": "auto",
            }},
        })
    }

    fn run(prompt: &Value) -> std::result::Result<Workflow, Value> {
        let picture = |name: &str| (name == "start.png").then(|| png(640, 320).into());
        let server = Server {
            names: Names {
                model: "wan".into(),
                loras: vec!["first".into(), "second".into()],
            },
            capabilities: json!({"fps": 24, "first_frame": true, "image_to_image": true}),
            picture: &picture,
        };
        translate(prompt, &server)
    }

    #[test]
    fn a_workflow_for_pictures_is_translated() {
        let workflow = run(&image()).unwrap();
        assert_eq!(workflow.task.kind, Kind::Image);
        assert_eq!(
            json!(workflow.task.settings),
            json!({
                "seed": u64::MAX, "num_inference_steps": 8, "guidance_scale": 1.5,
                "prompt": "a cat", "negative_prompt": "fog", "resolution": "1024x768",
                "batch_size": 2,
            })
        );
        assert_eq!(workflow.sampler, "3");
        assert_eq!(workflow.nodes, ["4", "6", "7", "5", "3", "8", "9"]);
    }

    #[test]
    fn a_workflow_can_start_from_a_picture() {
        let mut prompt = image();
        prompt["5"] = json!({"class_type": "VAEEncode", "inputs": {
            "pixels": ["10", 0], "vae": ["4", 2],
        }});
        prompt["10"] = json!({"class_type": "LoadImage", "inputs": {"image": "start.png"}});
        prompt["3"]["inputs"]["denoise"] = json!(0.6);
        let task = run(&prompt).unwrap().task;
        assert_eq!(task.settings["denoising_strength"], 0.6);
        assert_eq!(task.settings["resolution"], "640x320");
        assert_eq!(task.files[0].0, "image_guide");
    }

    #[test]
    fn a_workflow_for_a_video_is_translated() {
        let task = run(&video()).unwrap().task;
        assert_eq!(task.kind, Kind::Video);
        assert_eq!(
            json!(task.settings),
            json!({
                "seed": 7, "num_inference_steps": 20, "guidance_scale": 5.0, "flow_shift": 8.0,
                "loras": [{"name": "first", "scale": 0.5}, {"name": "second", "scale": 1.0}],
                "prompt": "waves", "negative_prompt": "", "resolution": "832x480",
                "video_length": 81,
            })
        );
        assert_eq!(task.files.len(), 1);
        assert_eq!(task.files[0].0, "image_start");
    }

    #[test]
    fn problems_are_shown_at_their_node() {
        let latent = |class: &str| {
            json!({"class_type": class, "inputs": {
                "width": 64, "height": 64, "length": 5, "batch_size": 1,
            }})
        };
        for (prompt, node, input, value, kind) in [
            (
                image(),
                "4",
                "ckpt_name",
                json!("sdxl"),
                "value_not_in_list",
            ),
            (image(), "3", "steps", json!(0), "value_smaller_than_min"),
            (image(), "3", "seed", json!(-1), "value_smaller_than_min"),
            (image(), "3", "cfg", json!(101), "value_bigger_than_max"),
            (image(), "3", "cfg", json!("much"), "invalid_input_type"),
            (image(), "3", "denoise", json!(0.5), "unsupported"),
            (
                image(),
                "3",
                "model",
                json!(["6", 0]),
                "return_type_mismatch",
            ),
            (
                image(),
                "3",
                "model",
                json!(["4", 9]),
                "return_type_mismatch",
            ),
            (image(), "3", "model", json!(["99", 0]), "bad_linked_input"),
            (image(), "3", "model", json!("4"), "bad_linked_input"),
            (
                image(),
                "3",
                "latent_image",
                json!(["3", 0]),
                "dependency_cycle",
            ),
            (
                video(),
                "4",
                "lora_name",
                json!("third"),
                "value_not_in_list",
            ),
            (
                video(),
                "9",
                "image",
                json!("x.png"),
                "custom_validation_failed",
            ),
            (video(), "10", "batch_size", json!(2), "unsupported"),
            (video(), "11", "positive", json!(["7", 0]), "unsupported"),
            (video(), "11", "negative", json!(["10", 0]), "unsupported"),
            (video(), "13", "fps", json!(16), "unsupported"),
            (video(), "13", "images", json!(["9", 0]), "unsupported"),
        ] {
            let mut prompt = prompt;
            prompt[node]["inputs"][input] = value;
            let refusal = run(&prompt).unwrap_err();
            let error = &refusal["node_errors"][node]["errors"][0];
            assert_eq!(error["type"], kind, "{refusal}");
            assert_eq!(error["extra_info"]["input_name"], input, "{refusal}");
        }
        let mut frames = image();
        frames["5"] = latent("EmptyHunyuanLatentVideo");
        assert!(run(&frames).unwrap_err()["node_errors"]["9"].is_object());
        frames["5"]["inputs"]["length"] = json!(1);
        assert!(run(&frames).is_ok());
        let mut missing = image();
        missing["3"]["inputs"]
            .as_object_mut()
            .unwrap()
            .shift_remove("seed");
        let refusal = run(&missing).unwrap_err();
        let error = &refusal["node_errors"]["3"]["errors"][0]["type"];
        assert_eq!(error, "required_input_missing");
        let mut two = image();
        two["10"] = json!({"class_type": "PreviewImage", "inputs": {"images": ["8", 0]}});
        assert!(run(&two).unwrap_err()["node_errors"]["10"].is_object());
    }

    #[test]
    fn what_is_no_workflow_is_refused() {
        let mut unknown = image();
        unknown["1"] = json!({"class_type": "ControlNetLoader", "inputs": {}});
        let mut ring = image();
        ring["3"]["inputs"]["model"] = json!(["1", 0]);
        for id in ["1", "2"] {
            let next = if id == "1" { "2" } else { "1" };
            ring[id] = json!({"class_type": "ModelSamplingSD3", "inputs": {
                "model": [next, 0], "shift": 1,
            }});
        }
        let many: Map<_, _> = (0..=MAX_NODES)
            .map(|id| (id.to_string(), json!({})))
            .collect();
        for (prompt, kind) in [
            (json!(null), "prompt_no_outputs"),
            (json!({}), "prompt_no_outputs"),
            (json!({"1": 5}), "missing_node_type"),
            (json!({"1": {"class_type": "SaveImage"}}), "invalid_prompt"),
            (unknown, "missing_node_type"),
            (ring, "prompt_outputs_failed_validation"),
            (many.into(), "invalid_prompt"),
        ] {
            assert_eq!(run(&prompt).unwrap_err()["error"]["type"], kind);
        }
    }
}
