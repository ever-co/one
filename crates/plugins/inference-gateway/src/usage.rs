//! Reading a model call's token usage from the provider's answer, and its cost (IG §4.3–§4.4).
//!
//! The shapes are the ones the relay reads (spec 016 decision 18): Anthropic
//! `message_start` / `message_delta` (or a whole message's `usage`), the `OpenAI` Chat Completions
//! final chunk (with `stream_options.include_usage`) and the Responses API's `response.completed`.

use rust_decimal::Decimal;
use serde_json::Value;

use crate::resolve::Price;

/// The SSE comment carrying a streamed call's cost (spec 017 decision 25).
pub const COST_COMMENT: &str = ": x-ever-cost-micros=";

/// Token counts of one call.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Tokens {
    /// Input tokens, not cached.
    pub input: u64,
    /// Output tokens.
    pub output: u64,
    /// Cache reads.
    pub cache_read: u64,
    /// Cache writes.
    pub cache_write: u64,
}

impl Tokens {
    /// Folds one JSON event (or a whole non-streamed body) in.
    pub fn absorb(&mut self, v: &Value) {
        let n = |x: &Value| x.as_u64().unwrap_or(0);
        match v["type"].as_str() {
            Some("message_start") => self.anthropic(&v["message"]["usage"]),
            Some("message_delta") => {
                if let Some(out) = v["usage"]["output_tokens"].as_u64() {
                    self.output = self.output.max(out);
                }
                // Newer streams repeat the input counts on the delta.
                if let Some(input) = v["usage"]["input_tokens"].as_u64() {
                    self.input = self.input.max(input);
                }
            }
            // Every terminal Responses event carries the usage, not only the completed one.
            Some("response.completed" | "response.incomplete" | "response.failed") => {
                self.responses(&v["response"]["usage"]);
            }
            _ => {
                let u = &v["usage"];
                if u.is_object() {
                    if u.get("prompt_tokens").is_some() {
                        let cached = n(&u["prompt_tokens_details"]["cached_tokens"]);
                        self.input = n(&u["prompt_tokens"]).saturating_sub(cached);
                        self.cache_read = cached;
                        self.output = n(&u["completion_tokens"]);
                    } else if u.get("input_tokens_details").is_some() {
                        self.responses(u);
                    } else {
                        self.anthropic(u);
                    }
                }
            }
        }
    }

    fn anthropic(&mut self, u: &Value) {
        let n = |x: &Value| x.as_u64().unwrap_or(0);
        self.input = n(&u["input_tokens"]);
        self.cache_read = n(&u["cache_read_input_tokens"]);
        self.cache_write = n(&u["cache_creation_input_tokens"]);
        self.output = self.output.max(n(&u["output_tokens"]));
    }

    fn responses(&mut self, u: &Value) {
        let n = |x: &Value| x.as_u64().unwrap_or(0);
        let cached = n(&u["input_tokens_details"]["cached_tokens"]);
        self.input = n(&u["input_tokens"]).saturating_sub(cached);
        self.cache_read = cached;
        self.output = n(&u["output_tokens"]);
    }
}

/// Reads SSE `data:` lines out of a byte stream as it passes.
#[derive(Debug, Default)]
pub struct SseTap {
    buf: Vec<u8>,
    /// What was read so far.
    pub tokens: Tokens,
    /// Characters of generated text and tool input seen (the estimate of a stream that ended early).
    pub delta_chars: u64,
    /// Whether the stream's final usage arrived (Anthropic `message_delta`, `OpenAI`'s usage chunk,
    /// a terminal Responses event).
    pub finished: bool,
}

impl SseTap {
    /// Feeds one chunk.
    pub fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line);
            if let Some(data) = line.trim_end().strip_prefix("data:")
                && let Ok(v) = serde_json::from_str::<Value>(data.trim())
            {
                self.tokens.absorb(&v);
                self.delta_chars += delta_chars(&v);
                self.finished |= is_final(&v);
            }
        }
        // A line longer than 8 MiB is no usage line: drop it rather than grow without bound.
        if self.buf.len() > 8 << 20 {
            self.buf.clear();
        }
    }

    /// The tokens to charge: the reported usage, or — for a stream that ended before its usage
    /// (the client left, a kill switch) — at least the generated characters ÷ 4 for the output and
    /// the request's bytes ÷ 4 for the input (never charge nothing for real use).
    #[must_use]
    pub fn charged(&self, request_bytes: usize) -> Tokens {
        let mut t = self.tokens.clone();
        if !self.finished {
            t.output = t.output.max(self.delta_chars.div_ceil(4));
            if t.input + t.cache_read + t.cache_write == 0 {
                t.input = u64::try_from(request_bytes / 4).unwrap_or(u64::MAX);
            }
        }
        t
    }
}

/// The characters of generated content in one stream event.
fn delta_chars(v: &Value) -> u64 {
    let len = |x: &Value| x.as_str().map_or(0, |s| s.chars().count() as u64);
    let anthropic =
        len(&v["delta"]["text"]) + len(&v["delta"]["partial_json"]) + len(&v["delta"]["thinking"]);
    let chat: u64 = v["choices"].as_array().map_or(0, |choices| {
        choices
            .iter()
            .map(|c| {
                len(&c["delta"]["content"])
                    + c["delta"]["tool_calls"].as_array().map_or(0, |calls| {
                        calls.iter().map(|t| len(&t["function"]["arguments"])).sum()
                    })
            })
            .sum()
    });
    let responses = if v["type"]
        .as_str()
        .is_some_and(|t| t.rsplit('.').next() == Some("delta"))
    {
        len(&v["delta"])
    } else {
        0
    };
    anthropic + chat + responses
}

/// Whether an event is a stream's final usage.
fn is_final(v: &Value) -> bool {
    match v["type"].as_str() {
        Some("message_delta") => v["usage"]["output_tokens"].is_u64(),
        Some("response.completed" | "response.incomplete" | "response.failed") => true,
        _ => v["usage"].is_object() && v["usage"].get("prompt_tokens").is_some(),
    }
}

/// The cost of `tokens` at `price`, USD, 6 decimal places.
#[must_use]
pub fn cost(price: &Price, tokens: &Tokens) -> Decimal {
    let million = Decimal::new(1_000_000, 0);
    let part = |count: u64, per_m: Decimal| Decimal::from(count) * per_m;
    let total = part(tokens.input, price.input_per_m)
        + part(tokens.output, price.output_per_m)
        + part(tokens.cache_read, price.cache_read_per_m)
        + part(tokens.cache_write, price.cache_write_per_m);
    (total / million).round_dp(6)
}

/// USD as integer micros (the `X-Ever-Cost-Micros` header).
#[must_use]
pub fn micros(usd: Decimal) -> u64 {
    use rust_decimal::prelude::ToPrimitive as _;
    (usd * Decimal::new(1_000_000, 0))
        .round()
        .to_u64()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;
    use time::OffsetDateTime;

    use super::{SseTap, Tokens, cost, micros};
    use crate::resolve::Price;

    #[test]
    fn usage_is_read_from_every_stream_shape() {
        let mut tap = SseTap::default();
        tap.feed(b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":120,\"cache_read_input_tokens\":3000,\"cache_creation_input_tokens\":50,\"output_tokens\":1}}}\n\n");
        tap.feed(b"data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":4");
        tap.feed(b"2}}\n");
        assert_eq!(
            tap.tokens,
            Tokens {
                input: 120,
                output: 42,
                cache_read: 3000,
                cache_write: 50
            }
        );
        let mut chat = SseTap::default();
        chat.feed(b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":40}}}\n\ndata: [DONE]\n\n");
        assert_eq!(
            (
                chat.tokens.input,
                chat.tokens.cache_read,
                chat.tokens.output
            ),
            (60, 40, 7)
        );
        let mut responses = Tokens::default();
        responses.absorb(&serde_json::json!({"type":"response.completed","response":{"usage":{"input_tokens":500,"output_tokens":20,"input_tokens_details":{"cached_tokens":100}}}}));
        assert_eq!(
            (responses.input, responses.cache_read, responses.output),
            (400, 100, 20)
        );
    }

    #[test]
    fn cost_is_tokens_times_the_price() {
        let price = Price {
            input_per_m: Decimal::new(3, 0),
            output_per_m: Decimal::new(15, 0),
            cache_read_per_m: Decimal::new(3, 1),
            cache_write_per_m: Decimal::new(375, 2),
            source: "list".into(),
            version: "x@0".into(),
            valid_from: OffsetDateTime::UNIX_EPOCH,
        };
        let t = Tokens {
            input: 1200,
            output: 42,
            cache_read: 4800,
            cache_write: 300,
        };
        // 1200×3 + 42×15 + 4800×0.3 + 300×3.75 = 3600 + 630 + 1440 + 1125 = 6795 → $0.006795
        assert_eq!(cost(&price, &t), Decimal::new(6795, 6));
        assert_eq!(micros(Decimal::new(6795, 6)), 6795);
        assert_eq!(cost(&price, &Tokens::default()), Decimal::ZERO);
    }
}
