//! The nodes of `ComfyUI` that can be translated for `WanGP`. Names, inputs and limits are those of
//! `ComfyUI`, so its clients can read them and existing workflows fit.

use serde_json::{Map, Value, json};

/// What a node takes at one of its inputs.
#[derive(Debug, Clone, Copy)]
pub enum Field {
    /// The output of another node, by its type.
    Link(&'static str),
    /// Default, minimum, maximum and step.
    Int(u64, u64, u64, u64),
    Float(f64, f64, f64, f64),
    Text(&'static str),
    Choice(&'static [&'static str]),
    /// The name of the model, whichever part of it is loaded.
    Model,
    Lora,
    /// The name of an uploaded picture.
    Picture,
}

#[derive(Debug)]
pub struct Node {
    pub name: &'static str,
    category: &'static str,
    pub required: &'static [(&'static str, Field)],
    pub optional: &'static [(&'static str, Field)],
    /// The type and the name of each output.
    pub outputs: &'static [(&'static str, &'static str)],
    /// Whether it saves something, so that a workflow can end with it.
    pub is_output: bool,
}

const SIDE: u64 = 16384;
const CLIP_TYPES: &[&str] = &[
    "stable_diffusion",
    "stable_cascade",
    "sd3",
    "stable_audio",
    "mochi",
    "ltxv",
    "pixart",
    "cosmos",
    "lumina2",
    "wan",
    "hidream",
    "chroma",
    "ace",
    "omnigen2",
    "qwen_image",
    "hunyuan_image",
    "flux2",
    "ovis",
];
const DUAL_CLIP_TYPES: &[&str] = &[
    "sdxl",
    "sd3",
    "flux",
    "hunyuan_video",
    "hidream",
    "hunyuan_image",
    "hunyuan_video_15",
    "kandinsky5",
    "kandinsky5_image",
    "ltxv",
    "newbie",
    "ace",
];
const DEVICES: &[&str] = &["default", "cpu"];
/// `WanGP` uses the sampler of the model, whichever is chosen.
const SAMPLERS: &[&str] = &[
    "euler",
    "euler_cfg_pp",
    "euler_ancestral",
    "euler_ancestral_cfg_pp",
    "heun",
    "heunpp2",
    "dpm_2",
    "dpm_2_ancestral",
    "lms",
    "dpm_fast",
    "dpm_adaptive",
    "dpmpp_2s_ancestral",
    "dpmpp_2s_ancestral_cfg_pp",
    "dpmpp_sde",
    "dpmpp_sde_gpu",
    "dpmpp_2m",
    "dpmpp_2m_cfg_pp",
    "dpmpp_2m_sde",
    "dpmpp_2m_sde_gpu",
    "dpmpp_2m_sde_heun",
    "dpmpp_2m_sde_heun_gpu",
    "dpmpp_3m_sde",
    "dpmpp_3m_sde_gpu",
    "ddpm",
    "lcm",
    "ipndm",
    "ipndm_v",
    "deis",
    "res_multistep",
    "res_multistep_cfg_pp",
    "res_multistep_ancestral",
    "res_multistep_ancestral_cfg_pp",
    "gradient_estimation",
    "gradient_estimation_cfg_pp",
    "er_sde",
    "seeds_2",
    "seeds_3",
    "sa_solver",
    "sa_solver_pece",
    "ddim",
    "uni_pc",
    "uni_pc_bh2",
];
const SCHEDULERS: &[&str] = &[
    "simple",
    "sgm_uniform",
    "karras",
    "exponential",
    "ddim_uniform",
    "beta",
    "normal",
    "linear_quadratic",
    "kl_optimal",
];

const fn side(default: u64, step: u64) -> Field {
    Field::Int(default, 16, SIDE, step)
}

const BATCH: (&str, Field) = ("batch_size", Field::Int(1, 1, 4096, 1));

const NODES: &[Node] = &[
    Node {
        name: "CheckpointLoaderSimple",
        category: "loaders",
        required: &[("ckpt_name", Field::Model)],
        optional: &[],
        outputs: &[("MODEL", "MODEL"), ("CLIP", "CLIP"), ("VAE", "VAE")],
        is_output: false,
    },
    Node {
        name: "UNETLoader",
        category: "advanced/loaders",
        required: &[
            ("unet_name", Field::Model),
            (
                "weight_dtype",
                Field::Choice(&["default", "fp8_e4m3fn", "fp8_e4m3fn_fast", "fp8_e5m2"]),
            ),
        ],
        optional: &[],
        outputs: &[("MODEL", "MODEL")],
        is_output: false,
    },
    Node {
        name: "CLIPLoader",
        category: "advanced/loaders",
        required: &[
            ("clip_name", Field::Model),
            ("type", Field::Choice(CLIP_TYPES)),
        ],
        optional: &[("device", Field::Choice(DEVICES))],
        outputs: &[("CLIP", "CLIP")],
        is_output: false,
    },
    Node {
        name: "DualCLIPLoader",
        category: "advanced/loaders",
        required: &[
            ("clip_name1", Field::Model),
            ("clip_name2", Field::Model),
            ("type", Field::Choice(DUAL_CLIP_TYPES)),
        ],
        optional: &[("device", Field::Choice(DEVICES))],
        outputs: &[("CLIP", "CLIP")],
        is_output: false,
    },
    Node {
        name: "VAELoader",
        category: "loaders",
        required: &[("vae_name", Field::Model)],
        optional: &[],
        outputs: &[("VAE", "VAE")],
        is_output: false,
    },
    Node {
        name: "LoraLoaderModelOnly",
        category: "loaders",
        required: &[
            ("model", Field::Link("MODEL")),
            ("lora_name", Field::Lora),
            ("strength_model", Field::Float(1.0, -100.0, 100.0, 0.01)),
        ],
        optional: &[],
        outputs: &[("MODEL", "MODEL")],
        is_output: false,
    },
    Node {
        name: "ModelSamplingSD3",
        category: "advanced/model",
        required: &[
            ("model", Field::Link("MODEL")),
            ("shift", Field::Float(3.0, 0.0, 100.0, 0.01)),
        ],
        optional: &[],
        outputs: &[("MODEL", "MODEL")],
        is_output: false,
    },
    Node {
        name: "CLIPTextEncode",
        category: "conditioning",
        required: &[("text", Field::Text("")), ("clip", Field::Link("CLIP"))],
        optional: &[],
        outputs: &[("CONDITIONING", "CONDITIONING")],
        is_output: false,
    },
    Node {
        name: "LoadImage",
        category: "image",
        required: &[("image", Field::Picture)],
        optional: &[],
        outputs: &[("IMAGE", "IMAGE"), ("MASK", "MASK")],
        is_output: false,
    },
    Node {
        name: "EmptyLatentImage",
        category: "latent",
        required: &[("width", side(512, 8)), ("height", side(512, 8)), BATCH],
        optional: &[],
        outputs: &[("LATENT", "LATENT")],
        is_output: false,
    },
    Node {
        name: "EmptySD3LatentImage",
        category: "latent/sd3",
        required: &[("width", side(1024, 16)), ("height", side(1024, 16)), BATCH],
        optional: &[],
        outputs: &[("LATENT", "LATENT")],
        is_output: false,
    },
    Node {
        name: "EmptyHunyuanLatentVideo",
        category: "latent/video",
        required: &[
            ("width", side(848, 16)),
            ("height", side(480, 16)),
            ("length", Field::Int(25, 1, SIDE, 4)),
            BATCH,
        ],
        optional: &[],
        outputs: &[("LATENT", "LATENT")],
        is_output: false,
    },
    Node {
        name: "WanImageToVideo",
        category: "conditioning/video_models",
        required: &[
            ("positive", Field::Link("CONDITIONING")),
            ("negative", Field::Link("CONDITIONING")),
            ("vae", Field::Link("VAE")),
            ("width", side(832, 16)),
            ("height", side(480, 16)),
            ("length", Field::Int(81, 1, SIDE, 4)),
            BATCH,
        ],
        optional: &[("start_image", Field::Link("IMAGE"))],
        outputs: &[
            ("CONDITIONING", "positive"),
            ("CONDITIONING", "negative"),
            ("LATENT", "latent"),
        ],
        is_output: false,
    },
    Node {
        name: "VAEEncode",
        category: "latent",
        required: &[
            ("pixels", Field::Link("IMAGE")),
            ("vae", Field::Link("VAE")),
        ],
        optional: &[],
        outputs: &[("LATENT", "LATENT")],
        is_output: false,
    },
    Node {
        name: "KSampler",
        category: "sampling",
        required: &[
            ("model", Field::Link("MODEL")),
            ("seed", Field::Int(0, 0, u64::MAX, 1)),
            ("steps", Field::Int(20, 1, 10000, 1)),
            ("cfg", Field::Float(8.0, 0.0, 100.0, 0.1)),
            ("sampler_name", Field::Choice(SAMPLERS)),
            ("scheduler", Field::Choice(SCHEDULERS)),
            ("positive", Field::Link("CONDITIONING")),
            ("negative", Field::Link("CONDITIONING")),
            ("latent_image", Field::Link("LATENT")),
            ("denoise", Field::Float(1.0, 0.0, 1.0, 0.01)),
        ],
        optional: &[],
        outputs: &[("LATENT", "LATENT")],
        is_output: false,
    },
    Node {
        name: "VAEDecode",
        category: "latent",
        required: &[
            ("samples", Field::Link("LATENT")),
            ("vae", Field::Link("VAE")),
        ],
        optional: &[],
        outputs: &[("IMAGE", "IMAGE")],
        is_output: false,
    },
    Node {
        name: "SaveImage",
        category: "image",
        required: &[
            ("images", Field::Link("IMAGE")),
            ("filename_prefix", Field::Text("ComfyUI")),
        ],
        optional: &[],
        outputs: &[],
        is_output: true,
    },
    Node {
        name: "PreviewImage",
        category: "image",
        required: &[("images", Field::Link("IMAGE"))],
        optional: &[],
        outputs: &[],
        is_output: true,
    },
    Node {
        name: "CreateVideo",
        category: "image/video",
        required: &[
            ("images", Field::Link("IMAGE")),
            ("fps", Field::Float(30.0, 1.0, 120.0, 1.0)),
        ],
        optional: &[],
        outputs: &[("VIDEO", "VIDEO")],
        is_output: false,
    },
    Node {
        name: "SaveVideo",
        category: "image/video",
        required: &[
            ("video", Field::Link("VIDEO")),
            ("filename_prefix", Field::Text("video/ComfyUI")),
            ("format", Field::Choice(&["auto", "mp4"])),
            ("codec", Field::Choice(&["auto", "h264"])),
        ],
        optional: &[],
        outputs: &[],
        is_output: true,
    },
];

/// The names that depend on the model.
#[derive(Debug, Default)]
pub struct Names {
    pub model: String,
    pub loras: Vec<String>,
}

pub fn find(name: &str) -> Option<&'static Node> {
    NODES.iter().find(|node| node.name == name)
}

/// All nodes in the format of `/object_info`.
pub fn describe_all(names: &Names) -> Map<String, Value> {
    let describe = |node: &Node| (node.name.to_owned(), node.describe(names));
    NODES.iter().map(describe).collect()
}

impl Node {
    pub fn describe(&self, names: &Names) -> Value {
        let inputs = |fields: &[(&str, Field)]| -> Map<String, Value> {
            fields
                .iter()
                .map(|(name, field)| ((*name).to_owned(), field.describe(names)))
                .collect()
        };
        let order = |fields: &[(&'static str, Field)]| -> Vec<&'static str> {
            fields.iter().map(|(name, _)| *name).collect()
        };
        let types: Vec<_> = self.outputs.iter().map(|(kind, _)| kind).collect();
        let output_names: Vec<_> = self.outputs.iter().map(|(_, name)| name).collect();
        json!({
            "input": {"required": inputs(self.required), "optional": inputs(self.optional)},
            "input_order": {"required": order(self.required), "optional": order(self.optional)},
            "output": types,
            "output_is_list": vec![false; types.len()],
            "output_name": output_names,
            "name": self.name,
            "display_name": self.name,
            "description": "",
            "python_module": "nodes",
            "category": self.category,
            "output_node": self.is_output,
        })
    }
}

impl Field {
    fn describe(self, names: &Names) -> Value {
        match self {
            Self::Link(kind) => json!([kind, {}]),
            Self::Int(default, min, max, step) => {
                json!(["INT", {"default": default, "min": min, "max": max, "step": step}])
            }
            Self::Float(default, min, max, step) => {
                json!(["FLOAT", {"default": default, "min": min, "max": max, "step": step}])
            }
            Self::Text(default) => json!(["STRING", {"default": default, "multiline": true}]),
            Self::Choice(choices) => json!([choices, {}]),
            Self::Model => json!([[names.model], {}]),
            Self::Lora => json!([names.loras, {}]),
            // Which ones there are is not told: every client uploads its own.
            Self::Picture => json!([[], {"image_upload": true}]),
        }
    }
}
