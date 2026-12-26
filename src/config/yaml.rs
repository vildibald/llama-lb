use std::{env, fs, path::Path};

use anyhow::{Context, Result, bail};
use serde_yaml_ng::Value;

use super::Config;

/// Reads the file, fills in environment variables and rejects a config with problems.
pub fn load(path: &Path) -> Result<Config> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let config = parse(&text, |name| env::var(name).ok())
        .with_context(|| format!("loading {}", path.display()))?;
    let problems = config.problems();
    if !problems.is_empty() {
        bail!(
            "{} is invalid:\n  {}",
            path.display(),
            problems.join("\n  ")
        );
    }
    Ok(config)
}

pub fn parse(text: &str, env: impl Fn(&str) -> Option<String>) -> Result<Config> {
    let mut value: Value = serde_yaml_ng::from_str(text)?;
    substitute(&mut value, &env)?;
    Ok(serde_yaml_ng::from_value(value)?)
}

/// Works on parsed strings rather than on the text, so a variable's content cannot change the
/// structure of the file, and `${…}` in a comment is ignored.
fn substitute(value: &mut Value, env: &impl Fn(&str) -> Option<String>) -> Result<()> {
    match value {
        Value::String(text) => *text = expand(text, env)?,
        Value::Sequence(items) => {
            for item in items {
                substitute(item, env)?;
            }
        }
        Value::Mapping(entries) => {
            for (_, entry) in entries.iter_mut() {
                substitute(entry, env)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn expand(text: &str, env: &impl Fn(&str) -> Option<String>) -> Result<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("${") {
        out.push_str(before);
        let (reference, tail) = after
            .split_once('}')
            .with_context(|| format!("unclosed ${{ in {text:?}"))?;
        let (name, default) = match reference.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (reference, None),
        };
        // As in a shell, `:-` also replaces an empty variable.
        let value = env(name).filter(|v| default.is_none() || !v.is_empty());
        match (&value, default) {
            (Some(value), _) => out.push_str(value),
            (None, Some(default)) => out.push_str(default),
            (None, None) => bail!("environment variable {name} is not set"),
        }
        rest = tail;
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Api, Engine, LogFormat, Scope};

    fn env(name: &str) -> Option<String> {
        match name {
            "SET" => Some("value".into()),
            "EMPTY" => Some(String::new()),
            "TRICKY" => Some("a: b # ${SET}".into()),
            _ => None,
        }
    }

    #[test]
    fn expands_variables() {
        for (input, expected) in [
            ("plain", "plain"),
            ("${SET}", "value"),
            ("a-${SET}-${SET}-b", "a-value-value-b"),
            ("${MISSING:-fallback}", "fallback"),
            ("${MISSING:-}", ""),
            ("${EMPTY:-fallback}", "fallback"),
            ("${EMPTY}", ""),
            ("${SET:-fallback}", "value"),
            ("${TRICKY}", "a: b # ${SET}"),
            ("$SET", "$SET"),
        ] {
            assert_eq!(expand(input, &env).unwrap(), expected, "{input}");
        }
    }

    #[test]
    fn reports_missing_and_unclosed_variables() {
        let missing = expand("${MISSING}", &env).unwrap_err();
        assert_eq!(
            missing.to_string(),
            "environment variable MISSING is not set"
        );
        assert!(expand("${SET", &env).is_err());
    }

    const EXAMPLE: &str = include_str!("../../config.example.yaml");

    fn parse_example(text: &str) -> Config {
        let secret = "MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=";
        parse(text, |name| {
            Some(
                if name == "LLAMA_LB_SECRET" {
                    secret
                } else {
                    "key"
                }
                .to_owned(),
            )
        })
        .unwrap()
    }

    #[test]
    fn the_example_file_is_valid() {
        let config = parse_example(EXAMPLE);
        assert_eq!(config.problems(), Vec::<String>::new());
        assert_eq!(config.server.log_format, LogFormat::Json);
        assert_eq!(config.backends[0].engine, Engine::Radiance);
        assert_eq!(config.backends[0].api, [Api::OpenAi, Api::Anthropic]);
        // a2 sets no tags.
        let backend = &config.backends[1];
        assert!(backend.input.is_empty() && backend.output.is_empty());
    }

    #[test]
    fn the_wan2gp_example_is_valid() {
        let mut in_backend = false;
        let mut text = String::new();
        for line in EXAMPLE.lines() {
            let comment = line.strip_prefix("  # ");
            in_backend = comment.is_some_and(|c| in_backend || c.starts_with("- id: wan-1"));
            match comment.filter(|c| in_backend || c.starts_with("- name: wan-video")) {
                Some(uncommented) => {
                    text.push_str("  ");
                    text.push_str(uncommented);
                }
                None => text.push_str(line),
            }
            text.push('\n');
        }
        let config = parse_example(&text);
        assert_eq!(config.problems(), Vec::<String>::new());
        let backend = config.backends.iter().find(|b| b.id == "wan-1").unwrap();
        assert_eq!(backend.model, "wan-video");
        assert_eq!(backend.engine, Engine::Wan2gp);
        assert_eq!(backend.api, [Api::Videos]);
        assert_eq!(backend.slots, 1);
    }

    #[test]
    fn accepts_the_strata_engine() {
        let config = parse(
            "security: {secret: MDEyMzQ1Njc4OTAxMjM0NTY3ODkzOTAxMjM0NTY3ODkzOTAxMjM0NTY3ODkzOTAx}\n\
             backends: [{id: s1, model: m, base_url: 'http://h', slots: 1, engine: strata}]\n\
             models: [{name: m}]",
            |_| None,
        )
        .unwrap();
        assert_eq!(config.backends[0].engine, Engine::Strata);
    }

    #[test]
    fn accepts_the_responses_api_format() {
        let config = parse(
            "security: {secret: x}\n\
             backends: [{id: r1, model: m, base_url: 'http://h', slots: 1, api: [responses]}]\n\
             models: [{name: m}]",
            |_| None,
        )
        .unwrap();
        assert_eq!(config.backends[0].api, [Api::Responses]);
        assert_eq!(config.backends[0].api[0].as_str(), "responses");
    }

    #[test]
    fn fills_in_defaults() {
        let config = parse(
            "security: {secret: x}\n\
             backends: [{id: a, model: m, base_url: 'http://h', slots: 1}]\n\
             api_keys: [{id: k, key_sha256: x}]",
            |_| None,
        )
        .unwrap();
        assert_eq!(config.server.listen.port(), 8080);
        assert_eq!(config.health.interval_secs, 60);
        let backend = &config.backends[0];
        assert_eq!(backend.health_path, "/health");
        assert!(backend.enabled);
        let key = &config.api_keys[0];
        assert_eq!(key.models, ["*"]);
        assert!(key.allow_model_fallback && key.openrouter_fallback && key.enabled);
        assert_eq!(key.scopes, [Scope::Any]);
        assert_eq!(key.expires_at, None);
    }

    #[test]
    fn rejects_an_unknown_field() {
        let error = parse("security: {secret: x}\nrouting: {typo: 1}", |_| None).unwrap_err();
        assert!(error.to_string().contains("typo"), "{error}");
    }

    #[test]
    fn load_names_the_file_and_every_problem() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            file.path(),
            "security: {secret: x}\nhealth: {timeout_secs: 0}",
        )
        .unwrap();
        let error = load(file.path()).unwrap_err().to_string();
        assert!(
            error.contains("security.secret") && error.contains("health.timeout_secs"),
            "{error}"
        );
        assert!(load(Path::new("/nonexistent.yaml")).is_err());
    }
}
