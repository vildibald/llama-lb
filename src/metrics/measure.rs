//! Speeds and token counts of one answer.

use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::time::Instant;

use crate::{config::Api, router::SlotNumbers};

/// Who measured the speeds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Engine,
    #[default]
    Measured,
}

impl Source {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Engine => "engine",
            Self::Measured => "measured",
        }
    }
}

/// The measurements of one request. Unknown values are left out rather than guessed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Sample {
    /// Including cached tokens.
    pub prompt_tokens: Option<u32>,
    pub completion_tokens: Option<u32>,
    /// Time to first token.
    pub ttft_ms: Option<u32>,
    /// Prompt tokens per second, without the ones that came from the engine's cache.
    pub prefill_tps: Option<f64>,
    /// Generated tokens per second.
    pub tg_tps: Option<f64>,
    pub source: Source,
}

/// Watches an answer pass by.
#[derive(Debug)]
pub struct Meter {
    api: Api,
    sent: Instant,
    first: Option<Instant>,
    last: Option<Instant>,
    usage: Usage,
    timings: Option<Timings>,
    /// The prompt size from a `prompt_progress` event, known before generation starts.
    progress_prompt: Option<u32>,
    /// The prefill speed from the last `prompt_progress` event.
    progress_speed: Option<f64>,
    /// Events that carried a piece of the answer, which is about one token each.
    pieces: u32,
}

/// Token counts as reported. A later report replaces an earlier one field by field: radiance, for
/// one, separates the cached tokens only at the end of a stream.
#[derive(Debug, Default)]
struct Usage {
    input: Option<u32>,
    /// Cached tokens. Part of `input` in the OpenAI format, but not in the Anthropic one.
    cached: Option<u32>,
    cache_written: Option<u32>,
    output: Option<u32>,
}

/// The engine's own measurements, with the names llama-server uses.
#[derive(Debug, Clone, Copy)]
struct Timings {
    cached: u32,
    prompt: Option<u32>,
    prompt_per_second: Option<f64>,
    predicted: Option<u32>,
    predicted_per_second: Option<f64>,
}

impl Meter {
    pub fn new(api: Api) -> Self {
        Self {
            api,
            sent: Instant::now(),
            first: None,
            last: None,
            usage: Usage::default(),
            timings: None,
            progress_prompt: None,
            progress_speed: None,
            pieces: 0,
        }
    }

    /// Takes an event of a stream that has just arrived.
    pub fn event(&mut self, event: &Value) {
        if self.has_content(event) {
            let now = Instant::now();
            self.first.get_or_insert(now);
            self.last = Some(now);
            self.pieces = self.pieces.saturating_add(1);
        }
        self.reports(event);
    }

    /// Takes an answer that was not streamed.
    pub fn whole(&mut self, answer: &Value) {
        self.reports(answer);
    }

    fn has_content(&self, event: &Value) -> bool {
        match self.api {
            Api::Anthropic => event["type"] == "content_block_delta",
            Api::OpenAi => {
                let choice = &event["choices"][0];
                let is_text = |value: &Value| value.as_str().is_some_and(|text| !text.is_empty());
                let delta = &choice["delta"];
                is_text(&choice["text"])
                    || is_text(&delta["content"])
                    || is_text(&delta["reasoning_content"])
                    || is_text(&delta["reasoning"])
                    || delta["tool_calls"].is_array()
            }
            Api::Responses => event["delta"]
                .as_str()
                .is_some_and(|delta| !delta.is_empty()),
            Api::Embeddings | Api::Images | Api::Videos | Api::ComfyUi => false,
        }
    }

    fn reports(&mut self, value: &Value) {
        // llama.cpp's `return_progress` (and the Strata/Radiance/Basalt spellings of it)
        // reports the prompt size on every progress chunk, before the first token.
        // Only the OpenAI formats carry it, also for a response made of a chat; usage and timings, when they arrive, win.
        if matches!(self.api, Api::OpenAi | Api::Responses) && value["prompt_progress"].is_object()
        {
            let total = number(&value["prompt_progress"]["total"]).filter(|total| *total > 0);
            if let Some(total) = total {
                self.progress_prompt = Some(total);
            }
            let progress = &value["prompt_progress"];
            let read = number(&progress["processed"])
                .map(|n| n.saturating_sub(number(&progress["cache"]).unwrap_or(0)));
            if let (Some(read), Some(millis)) = (read, number(&progress["time_ms"]))
                && read > 0
                && millis > 0
            {
                self.progress_speed = Some(f64::from(read) * 1000.0 / f64::from(millis));
            }
        }
        if value["timings"].is_object() {
            self.timings = Some(Timings::parse(&value["timings"]));
        }
        let usage = [
            &value["usage"],
            &value["message"]["usage"],
            &value["response"]["usage"],
        ];
        for usage in usage.into_iter().filter(|usage| usage.is_object()) {
            self.usage.update(self.api, usage);
        }
    }

    /// What is known while the answer is still running.
    pub fn live(&self) -> SlotNumbers {
        let sample = self.sample();
        let timings = self.timings.as_ref();
        let prefill = timings
            .and_then(|t| t.prompt_per_second)
            .or(self.progress_speed);
        let mut numbers = SlotNumbers {
            prompt_tokens: sample.prompt_tokens,
            completion_tokens: sample.completion_tokens,
            prefill_tps: prefill.or(sample.prefill_tps),
            tg_tps: timings.and_then(|t| t.predicted_per_second),
            prefill_estimated: prefill.is_none() && sample.prefill_tps.is_some(),
            tg_estimated: false,
        };
        if timings.is_some_and(|t| t.predicted.is_some()) {
            return numbers;
        }
        // Token counts arrive at the end, and Anthropic streams start with a count of one.
        if self.pieces > sample.completion_tokens.unwrap_or(0) {
            numbers.completion_tokens = Some(self.pieces);
        }
        if numbers.tg_tps.is_none() {
            let time = self.first.map(|first| first.elapsed().as_secs_f64());
            numbers.tg_tps = time
                .filter(|seconds| *seconds > 0.0 && self.pieces > 1)
                .map(|seconds| f64::from(self.pieces - 1) / seconds);
            numbers.tg_estimated = numbers.tg_tps.is_some();
        }
        numbers
    }

    pub fn sample(&self) -> Sample {
        let usage = &self.usage;
        let cached = usage.cached.unwrap_or(0);
        let prompt = match self.api {
            Api::OpenAi
            | Api::Responses
            | Api::Embeddings
            | Api::Images
            | Api::Videos
            | Api::ComfyUi => usage.input,
            Api::Anthropic => usage
                .input
                .map(|n| n + cached + usage.cache_written.unwrap_or(0)),
        };
        let ttft = self.first.map(|first| first - self.sent);
        let mut sample = Sample {
            prompt_tokens: prompt,
            completion_tokens: usage.output,
            ttft_ms: ttft.map(|t| u32::try_from(t.as_millis()).unwrap_or(u32::MAX)),
            ..Sample::default()
        };
        if let Some(timings) = self.timings {
            sample.source = Source::Engine;
            sample.prefill_tps = timings.prompt_per_second;
            sample.tg_tps = timings.predicted_per_second;
            sample.prompt_tokens = prompt
                .or_else(|| Some(timings.prompt? + timings.cached))
                .or(self.progress_prompt);
            sample.completion_tokens = usage.output.or(timings.predicted);
            return sample;
        }
        let per_second = |tokens: u32, time: Option<Duration>| {
            let seconds = time?.as_secs_f64();
            (tokens > 0 && seconds > 0.0).then(|| f64::from(tokens) / seconds)
        };
        // Progress gives the prompt size before usage arrives; it is a fallback
        // only, so a later usage or timings report still wins.
        sample.prompt_tokens = prompt.or(self.progress_prompt);
        // A cached prompt is not read again; counting it would show a speed no hardware has.
        sample.prefill_tps = per_second(prompt.unwrap_or(0).saturating_sub(cached), ttft);
        // The first token belongs to the prefill.
        sample.tg_tps = per_second(
            usage.output.unwrap_or(0).saturating_sub(1),
            self.last.zip(self.first).map(|(last, first)| last - first),
        );
        sample
    }
}

impl Usage {
    fn update(&mut self, api: Api, usage: &Value) {
        let set = |slot: &mut Option<u32>, value: &Value| {
            if let Some(n) = number(value) {
                *slot = Some(n);
            }
        };
        match api {
            Api::OpenAi | Api::Embeddings => {
                set(&mut self.input, &usage["prompt_tokens"]);
                set(&mut self.output, &usage["completion_tokens"]);
                let details = &usage["prompt_tokens_details"];
                set(&mut self.cached, &details["cached_tokens"]);
            }
            Api::Responses | Api::Images | Api::Videos | Api::ComfyUi => {
                set(&mut self.input, &usage["input_tokens"]);
                set(&mut self.output, &usage["output_tokens"]);
                let details = &usage["input_tokens_details"];
                set(&mut self.cached, &details["cached_tokens"]);
            }
            Api::Anthropic => {
                set(&mut self.input, &usage["input_tokens"]);
                set(&mut self.output, &usage["output_tokens"]);
                set(&mut self.cached, &usage["cache_read_input_tokens"]);
                set(
                    &mut self.cache_written,
                    &usage["cache_creation_input_tokens"],
                );
            }
        }
    }
}

impl Timings {
    fn parse(timings: &Value) -> Self {
        let speed = |value: &Value| value.as_f64().filter(|speed| *speed > 0.0);
        Self {
            cached: number(&timings["cache_n"]).unwrap_or(0),
            prompt: number(&timings["prompt_n"]),
            prompt_per_second: speed(&timings["prompt_per_second"]),
            predicted: number(&timings["predicted_n"]),
            predicted_per_second: speed(&timings["predicted_per_second"]),
        }
    }
}

fn number(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok()
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::time::advance;

    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn text(text: &str) -> Value {
        json!({"choices": [{"delta": {"content": text}}]})
    }

    #[tokio::test(start_paused = true)]
    async fn measures_an_openai_stream() {
        let mut meter = Meter::new(Api::OpenAi);
        advance(100 * MS).await;
        // The role comes before the first token.
        meter.event(&json!({"choices": [{"delta": {"role": "assistant", "content": ""}}]}));
        advance(100 * MS).await;
        for _ in 0..5 {
            meter.event(&text("x"));
            advance(50 * MS).await;
        }
        meter.event(
            &json!({"choices": [], "usage": {"prompt_tokens": 1000, "completion_tokens": 5}}),
        );
        // 1000 tokens in 200 ms; 4 tokens in 200 ms after the first.
        assert_eq!(
            meter.sample(),
            Sample {
                prompt_tokens: Some(1000),
                completion_tokens: Some(5),
                ttft_ms: Some(200),
                prefill_tps: Some(5000.0),
                tg_tps: Some(20.0),
                source: Source::Measured,
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn measures_a_responses_stream() {
        let mut meter = Meter::new(Api::Responses);
        advance(100 * MS).await;
        meter.event(&json!({"type": "response.created"}));
        advance(100 * MS).await;
        for event in [
            json!({"type": "response.reasoning_text.delta", "delta": "r"}),
            json!({"type": "response.reasoning_summary_text.delta", "delta": "s"}),
            json!({"type": "response.output_text.delta", "delta": "t"}),
            json!({"type": "response.function_call_arguments.delta", "delta": "{"}),
            json!({"type": "response.custom_tool_call_input.delta", "delta": "}"}),
        ] {
            meter.event(&event);
            advance(50 * MS).await;
        }
        meter.event(&json!({
            "type": "response.completed",
            "response": {"usage": {
                "input_tokens": 1000,
                "output_tokens": 5,
                "input_tokens_details": {"cached_tokens": 100}
            }}
        }));
        assert_eq!(
            meter.sample(),
            Sample {
                prompt_tokens: Some(1000),
                completion_tokens: Some(5),
                ttft_ms: Some(200),
                prefill_tps: Some(4500.0),
                tg_tps: Some(20.0),
                source: Source::Measured,
            }
        );
    }

    #[test]
    fn reads_usage_from_a_whole_responses_answer() {
        let mut meter = Meter::new(Api::Responses);
        meter.whole(&json!({"usage": {
            "input_tokens": 100,
            "output_tokens": 9,
            "input_tokens_details": {"cached_tokens": 30}
        }}));
        let sample = meter.sample();
        assert_eq!(sample.prompt_tokens, Some(100));
        assert_eq!(sample.completion_tokens, Some(9));
        assert_eq!(sample.prefill_tps, None);
        assert_eq!(sample.tg_tps, None);
    }

    #[tokio::test(start_paused = true)]
    async fn the_last_usage_of_an_anthropic_stream_wins() {
        let mut meter = Meter::new(Api::Anthropic);
        meter.event(&json!({"type": "message_start", "message": {"usage": {"input_tokens": 1000, "output_tokens": 0}}}));
        advance(100 * MS).await;
        meter.event(&json!({"type": "content_block_delta", "delta": {"text": "x"}}));
        meter.event(&json!({"type": "message_delta", "usage": {
            "input_tokens": 200, "cache_read_input_tokens": 800, "output_tokens": 1}}));
        let sample = meter.sample();
        assert_eq!(sample.prompt_tokens, Some(1000));
        // Only the 200 tokens that were not cached.
        assert_eq!(sample.prefill_tps, Some(2000.0));
        // One token has no speed.
        assert_eq!((sample.completion_tokens, sample.tg_tps), (Some(1), None));
    }

    #[tokio::test(start_paused = true)]
    async fn a_fully_cached_prompt_has_no_prefill_speed() {
        let mut meter = Meter::new(Api::OpenAi);
        advance(10 * MS).await;
        meter.event(&text("x"));
        meter.event(
            &json!({"usage": {"prompt_tokens": 50, "completion_tokens": 1,
            "prompt_tokens_details": {"cached_tokens": 50}}}),
        );
        assert_eq!(meter.sample().prefill_tps, None);
    }

    #[tokio::test(start_paused = true)]
    async fn prefers_the_timings_of_the_engine() {
        let mut meter = Meter::new(Api::OpenAi);
        advance(100 * MS).await;
        meter.event(&text("x"));
        meter.event(&json!({"choices": [], "timings": {
            "cache_n": 30, "prompt_n": 70, "prompt_per_second": 700.5,
            "predicted_n": 9, "predicted_per_second": 45.25}}));
        assert_eq!(
            meter.sample(),
            Sample {
                prompt_tokens: Some(100),
                completion_tokens: Some(9),
                ttft_ms: Some(100),
                prefill_tps: Some(700.5),
                tg_tps: Some(45.25),
                source: Source::Engine,
            }
        );
    }

    #[test]
    fn reads_strata_timings_from_a_whole_openai_answer() {
        let mut meter = Meter::new(Api::OpenAi);
        meter.whole(&json!({
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 9,
                "prompt_tokens_details": {"cached_tokens": 30}
            },
            "timings": {
                "cache_n": 30,
                "prompt_n": 70,
                "prompt_ms": 100.0,
                "prompt_per_second": 700.0,
                "predicted_n": 9,
                "predicted_ms": 200.0,
                "predicted_per_second": 45.0
            }
        }));
        let sample = meter.sample();
        assert_eq!(sample.prompt_tokens, Some(100));
        assert_eq!(sample.completion_tokens, Some(9));
        assert_eq!(sample.prefill_tps, Some(700.0));
        assert_eq!(sample.tg_tps, Some(45.0));
        assert_eq!(sample.source, Source::Engine);
        assert_eq!(sample.ttft_ms, None);
    }

    #[tokio::test(start_paused = true)]
    async fn reconstructs_strata_anthropic_usage_and_measures_streams() {
        let mut meter = Meter::new(Api::Anthropic);
        meter.event(&json!({"type": "message_start", "message": {"usage": {
            "input_tokens": 100, "output_tokens": 0
        }}}));
        advance(100 * MS).await;
        meter.event(&json!({"type": "content_block_delta", "delta": {
            "type": "thinking_delta", "thinking": "x"
        }}));
        advance(100 * MS).await;
        meter.event(&json!({"type": "message_delta", "usage": {
            "input_tokens": 1,
            "cache_creation_input_tokens": 69,
            "cache_read_input_tokens": 30,
            "output_tokens": 9
        }}));
        let sample = meter.sample();
        assert_eq!(sample.prompt_tokens, Some(100));
        assert_eq!(sample.completion_tokens, Some(9));
        assert_eq!(sample.prefill_tps, Some(700.0));
        assert_eq!(sample.source, Source::Measured);

        let mut whole = Meter::new(Api::Anthropic);
        whole.whole(&json!({"usage": {
            "input_tokens": 1,
            "cache_creation_input_tokens": 69,
            "cache_read_input_tokens": 30,
            "output_tokens": 9
        }}));
        let sample = whole.sample();
        assert_eq!(sample.prompt_tokens, Some(100));
        assert_eq!(sample.completion_tokens, Some(9));
        assert_eq!(
            (sample.prefill_tps, sample.tg_tps, sample.ttft_ms),
            (None, None, None)
        );
    }

    #[test]
    fn an_answer_that_is_not_streamed_has_speeds_only_from_the_engine() {
        let usage = json!({"input_tokens": 7, "output_tokens": 3});
        let mut meter = Meter::new(Api::Anthropic);
        meter.whole(&json!({"usage": usage}));
        let sample = meter.sample();
        assert_eq!(
            (sample.prompt_tokens, sample.completion_tokens),
            (Some(7), Some(3))
        );
        assert_eq!(
            (sample.ttft_ms, sample.prefill_tps, sample.tg_tps),
            (None, None, None)
        );

        meter.whole(&json!({"timings": {"prompt_per_second": null, "predicted_per_second": 12}}));
        let sample = meter.sample();
        assert_eq!((sample.prefill_tps, sample.tg_tps), (None, Some(12.0)));
    }

    #[tokio::test(start_paused = true)]
    async fn prompt_progress_reports_the_prompt_before_the_first_token() {
        let mut meter = Meter::new(Api::OpenAi);
        advance(100 * MS).await;
        meter.event(&json!({
            "choices": [{"delta": {"role": "assistant", "content": null}}],
            "prompt_progress": {"total": 1000, "cache": 30, "processed": 100, "time_ms": 10}
        }));
        let sample = meter.sample();
        assert_eq!(sample.prompt_tokens, Some(1000));
        // Progress is not content: no first token has arrived yet.
        assert_eq!((sample.ttft_ms, sample.prefill_tps), (None, None));
        meter.event(&text("x"));
        // Usage, when it arrives, still wins over the progress total.
        meter.event(
            &json!({"choices": [], "usage": {"prompt_tokens": 1000, "completion_tokens": 1}}),
        );
        assert_eq!(meter.sample().prompt_tokens, Some(1000));
    }

    #[tokio::test(start_paused = true)]
    async fn a_running_answer_has_live_numbers() {
        let mut meter = Meter::new(Api::OpenAi);
        meter.event(&json!({"choices": [], "prompt_progress":
            {"total": 1000, "cache": 100, "processed": 600, "time_ms": 250}}));
        let reading = meter.live();
        assert_eq!(reading.prompt_tokens, Some(1000));
        assert_eq!(reading.prefill_tps, Some(2000.0));
        assert_eq!(
            (
                reading.completion_tokens,
                reading.tg_tps,
                reading.prefill_estimated
            ),
            (None, None, false)
        );

        let piece = json!({"choices": [{"delta": {"content": "x"}}]});
        meter.event(&piece);
        for _ in 0..10 {
            tokio::time::advance(Duration::from_millis(100)).await;
            meter.event(&piece);
        }
        let generating = meter.live();
        assert_eq!(generating.completion_tokens, Some(11));
        assert_eq!(generating.tg_tps, Some(10.0));
        assert!(generating.tg_estimated);

        // The engine's own numbers win.
        meter.event(&json!({"choices": [], "timings": {
            "predicted_n": 12, "predicted_per_second": 25.0, "prompt_per_second": 1800.0}}));
        let done = meter.live();
        assert_eq!(done.completion_tokens, Some(12));
        assert_eq!((done.tg_tps, done.prefill_tps), (Some(25.0), Some(1800.0)));
        assert!(!done.tg_estimated);
    }

    #[test]
    fn prompt_progress_is_ignored_for_other_apis_and_bad_totals() {
        // Responses can be made of a chat, whose progress counts.
        for (api, expected) in [(Api::Anthropic, None), (Api::Responses, Some(1000))] {
            let mut meter = Meter::new(api);
            meter.event(&json!({"prompt_progress": {"total": 1000}}));
            assert_eq!(meter.sample().prompt_tokens, expected, "{api:?}");
        }
        let mut meter = Meter::new(Api::OpenAi);
        meter.event(&json!({"prompt_progress": {"total": 0}}));
        meter.event(&json!({"prompt_progress": {"total": "1000"}}));
        assert_eq!(meter.sample().prompt_tokens, None);
        // A later timings report wins over progress, as usage does.
        meter.event(&json!({"prompt_progress": {"total": 999}}));
        meter.event(&json!({"timings": {"cache_n": 30, "prompt_n": 70}}));
        assert_eq!(meter.sample().prompt_tokens, Some(100));
    }

    #[test]
    fn recognizes_every_kind_of_content() {
        let openai = Meter::new(Api::OpenAi);
        for event in [
            text("x"),
            json!({"choices": [{"text": "x"}]}),
            json!({"choices": [{"delta": {"reasoning_content": "x"}}]}),
            json!({"choices": [{"delta": {"reasoning": "x"}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{}]}}]}),
        ] {
            assert!(openai.has_content(&event), "{event}");
        }
        for event in [text(""), json!({"choices": []}), json!(null)] {
            assert!(!openai.has_content(&event), "{event}");
        }

        let responses = Meter::new(Api::Responses);
        for event in [
            json!({"type": "response.output_text.delta", "delta": "x"}),
            json!({"type": "response.reasoning_text.delta", "delta": "x"}),
            json!({"type": "response.reasoning_summary_text.delta", "delta": "x"}),
            json!({"type": "response.function_call_arguments.delta", "delta": "x"}),
            json!({"type": "response.custom_tool_call_input.delta", "delta": "x"}),
        ] {
            assert!(responses.has_content(&event), "{event}");
        }
        for event in [
            json!({"type": "response.created"}),
            json!({"type": "response.output_text.delta", "delta": ""}),
            json!(null),
        ] {
            assert!(!responses.has_content(&event), "{event}");
        }
    }
}
