//! FFprobe metadata and bounded queries, and inspection of installed media binaries.
mod capabilities;
mod metadata;
mod query;

pub use capabilities::{Capabilities, Hardware, Protocols, TemporaryRoot, Versions};
pub use metadata::{ProbeResult, Stream};
pub use query::{ProbeQuery, QueryBounds};

use crate::{Error, Ffmpeg, Media, Result};
use regex::{Captures, Regex};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use url::Url;

/// An application-owned, in-memory cache of complete probe snapshots.
#[derive(Debug, Default)]
pub struct ProbeCache {
    entries: HashMap<(u64, bool, String), (Instant, ProbeResult)>,
}

impl Media {
    /// Runs FFprobe for the format, stream and chapter sections of this input. FFprobe's
    /// `format.filename` is replaced with the media's display label.
    pub fn probe(&self) -> Result<ProbeResult> {
        read_sections(
            self,
            self.engine.clone(),
            ["-show_format", "-show_streams", "-show_chapters"]
                .map(String::from)
                .into(),
            None,
        )
    }

    /// Check whether the input has a readable audio stream or motion video.
    pub fn is_valid(&self) -> bool {
        self.probe()
            .is_ok_and(|result| result.has_audio() || result.has_video())
    }

    /// Read bounded sections of this input. The default interval is the first ten seconds.
    pub fn query(&self) -> ProbeQuery {
        ProbeQuery::new(self)
    }

    /// Alias of [`Media::query`].
    pub fn probe_query(&self) -> ProbeQuery {
        self.query()
    }

    /// Cache by media identity and application-supplied content version.
    /// A hit bypasses reading the source, so change the key when its bytes change.
    pub fn probe_cached(
        &self,
        cache: &mut ProbeCache,
        versioned_key: &str,
        ttl: Duration,
    ) -> Result<ProbeResult> {
        if versioned_key.is_empty() || ttl.is_zero() {
            return Err(Error::invalid(
                "Probe caching requires a versioned key and positive TTL",
            ));
        }
        let now = Instant::now();
        cache.entries.retain(|_, (expiry, _)| *expiry > now);
        let key = (
            self.identity(),
            self.engine.config.redact_credentials,
            versioned_key.to_owned(),
        );
        if let Some((_, snapshot)) = cache.entries.get(&key) {
            return Ok(snapshot.clone());
        }
        let snapshot = self.probe()?;
        let expiry = Instant::now()
            .checked_add(ttl)
            .ok_or_else(|| Error::invalid("Probe TTL is out of range"))?;
        cache.entries.insert(key, (expiry, snapshot.clone()));
        Ok(snapshot)
    }
}

// The core runner owns process termination. Layer an operation budget over the caller's
// deadline and cancellation callback, including all version and protocol checks.
fn with_budget<T>(
    parent: &Ffmpeg,
    timeout: Duration,
    operation: impl FnOnce(Ffmpeg) -> Result<T>,
) -> Result<T> {
    let timeout = parent
        .config
        .timeout
        .map_or(timeout, |global| global.min(timeout));
    let caller = parent.clone();
    let engine = parent
        .clone()
        .with_deadline(Instant::now() + timeout)
        .cancel_when(move || caller.check().is_err());
    let result = operation(engine);
    if matches!(result, Err(Error::Cancelled)) {
        parent.check()?;
    }
    result
}

fn read_sections(
    media: &Media,
    mut engine: Ffmpeg,
    options: Vec<String>,
    bounds: Option<QueryBounds>,
) -> Result<ProbeResult> {
    let mut args = Vec::from(["-v", "error", "-print_format", "json"].map(String::from));
    args.extend(options);
    let input_args = media.probe_args()?;
    if let Some(pair) = input_args
        .windows(2)
        .find(|p| p[0] == "-protocol_whitelist")
    {
        capabilities::require_input_protocols(&engine, &pair[1])?;
    }
    args.extend(input_args);
    let path = args
        .last()
        .ok_or_else(|| Error::invalid("Missing FFprobe input"))?;
    if let Some(bounds) = &bounds {
        // The byte limit applies to query JSON, even when it is smaller than the version banner.
        if engine.config.verify_version && bounds.output_bytes < engine.config.max_output_bytes {
            engine.versions()?;
        }
        engine.config.max_output_bytes = engine.config.max_output_bytes.min(bounds.output_bytes);
    }
    let replacements = Redactions::new(path, engine.config.redact_credentials)?;
    let output = engine.run_probe(&args).map_err(|error| match error {
        Error::Process {
            tool,
            code,
            diagnostics,
        } => Error::Process {
            tool,
            code,
            diagnostics: replacements.text(&diagnostics).into_owned(),
        },
        other => other,
    })?;
    let mut data: Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| Error::invalid("FFprobe returned invalid JSON"))?;
    replacements.apply(&mut data);
    if bounds.is_none()
        && let Some(format) = data.get_mut("format").and_then(Value::as_object_mut)
    {
        format.insert("filename".into(), Value::String(media.label()));
    }
    engine.check()?;
    ProbeResult::from_sections(data, Some(media.identity()), bounds)
}

// FFprobe may echo a full input or an isolated URL parameter into *decoded* tag strings.
fn redactions(input: &str, credentials: bool) -> Vec<(String, &'static str)> {
    let mut items = vec![(input.to_owned(), "[input]")];
    if credentials && let Ok(url) = Url::parse(input) {
        for value in [Some(url.username()), url.password()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
        {
            items.push((value.to_owned(), "[redacted]"));
            // User information uses percent escapes with a literal plus.
            let encoded = format!("v={}", value.replace('+', "%2B").replace('&', "%26"));
            if let Some((_, decoded)) = url::form_urlencoded::parse(encoded.as_bytes()).next() {
                items.push((decoded.into_owned(), "[redacted]"));
            }
        }
        if let Some(query) = url.query().filter(|q| !q.is_empty()) {
            items.push((query.to_owned(), "[query]"));
            for param in query.split('&') {
                let Some((_, raw)) = param.split_once('=') else {
                    continue;
                };
                let Some((name, decoded)) = url::form_urlencoded::parse(param.as_bytes()).next()
                else {
                    continue;
                };
                let name = name.to_ascii_lowercase();
                if !raw.is_empty()
                    && (raw.len() >= 16
                        || [
                            "token",
                            "sig",
                            "key",
                            "auth",
                            "pass",
                            "secret",
                            "credential",
                            "policy",
                        ]
                        .iter()
                        .any(|key| name.contains(key)))
                {
                    items.push((raw.to_owned(), "[redacted]"));
                    items.push((decoded.into_owned(), "[redacted]"));
                }
            }
        }
    }
    items
}

struct Redactions {
    pattern: Regex,
    replacements: HashMap<String, &'static str>,
}

impl Redactions {
    fn new(input: &str, credentials: bool) -> Result<Self> {
        let replacements: HashMap<_, _> = redactions(input, credentials).into_iter().collect();
        let mut needles: Vec<_> = replacements.keys().filter(|s| !s.is_empty()).collect();
        // Prefer the complete input or query when a parameter also matches at this position.
        needles.sort_unstable_by_key(|s| std::cmp::Reverse(s.len()));
        let pattern = needles
            .into_iter()
            .map(|s| regex::escape(s))
            .collect::<Vec<_>>()
            .join("|");
        let pattern =
            Regex::new(&pattern).map_err(|_| Error::invalid("Cannot compile input redactions"))?;
        Ok(Self {
            pattern,
            replacements,
        })
    }

    fn text<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.pattern
            .replace_all(text, |m: &Captures<'_>| self.replacements[&m[0]])
    }

    fn apply(&self, value: &mut Value) {
        match value {
            Value::String(text) => {
                if let Cow::Owned(cleaned) = self.text(text) {
                    *text = cleaned;
                }
            }
            Value::Array(values) => values.iter_mut().for_each(|v| self.apply(v)),
            Value::Object(object) => object.values_mut().for_each(|v| self.apply(v)),
            _ => (),
        }
    }
}
