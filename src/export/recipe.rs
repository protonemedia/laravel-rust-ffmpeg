//! Portable output settings for a Laravel storage or queue job.
use super::{Export, Map, Output, Settings, resources};
use crate::{Error, Ffmpeg, Result};
use serde::{Deserialize, Deserializer, Serialize};

pub(super) fn chapter_source<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Option<usize>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}

/// A replayable output configuration. The worker supplies the input and destination.
/// Local file resources and probed stream handles belong to the originating process.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "RecipeData")]
pub struct OutputRecipe {
    settings: Settings,
    two_pass: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecipeData {
    settings: Settings,
    two_pass: bool,
}

impl Output {
    /// Validate these settings for reuse in a Laravel export or queue job.
    pub fn into_recipe(self) -> Result<OutputRecipe> {
        OutputRecipe::try_from(RecipeData {
            settings: self.settings,
            two_pass: false,
        })
    }
}

impl OutputRecipe {
    /// Configures a fresh [`Output`] with `configure` and validates it as a recipe. Fails for
    /// file resources, probed stream maps and filters outside the portable allowlist.
    pub fn new(configure: impl FnOnce(Output) -> Output) -> Result<Self> {
        configure(Output::default()).into_recipe()
    }
    #[cfg(feature = "laravel")]
    pub(crate) fn apply_to(
        &self,
        mut output: Output,
        metadata: Option<Option<usize>>,
        chapters: Option<Option<usize>>,
        prefix_filters: Vec<String>,
    ) -> Output {
        output.settings = self.settings.clone();
        if !prefix_filters.is_empty() {
            output.settings.require_video = true;
            output.settings.video.filters.splice(0..0, prefix_filters);
        }
        let metadata = metadata.unwrap_or(self.settings.metadata_from);
        let chapters = chapters
            .or(self.settings.chapters_from)
            .unwrap_or_else(|| self.settings.clip.is_none().then_some(0));
        output.metadata_from(metadata).chapters_from(chapters)
    }
    #[cfg(feature = "laravel")]
    pub(crate) fn uses_two_pass(&self) -> bool {
        self.two_pass
    }
    /// Returns this recipe with two-pass encoding enabled, validated again. Fails unless the
    /// recipe sets a video encoder other than `copy` and a target bitrate, without per-track
    /// video overrides.
    pub fn two_pass(self) -> Result<Self> {
        Self::try_from(RecipeData {
            settings: self.settings,
            two_pass: true,
        })
    }
}

impl TryFrom<RecipeData> for OutputRecipe {
    type Error = Error;
    fn try_from(data: RecipeData) -> Result<Self> {
        let mut settings = data.settings;
        if !settings.resources.is_empty()
            || settings.maps.iter().any(|m| matches!(m, Map::Probed(..)))
        {
            return Err(Error::invalid(
                "Queue settings require durable resources and numeric stream maps",
            ));
        }
        // A queue worker can run on a different host. Only self-contained filter
        // chains can be replayed, even if a path happened to exist at dispatch.
        for track in [&settings.video, &settings.audio]
            .into_iter()
            .chain(settings.video_tracks.values())
            .chain(settings.audio_tracks.values())
        {
            for expr in &track.filters {
                for (part, separator) in resources::split(expr, ",;") {
                    let name = part.split('=').next().unwrap_or("").trim();
                    if separator == Some(';')
                        || !portable_filter(name)
                        || super::options::matches(r"(?:[=:]\s*)/[^=]*=", part)
                        || part.contains(['[', ']', '{', '}'])
                    {
                        return Err(Error::invalid(
                            "Queue recipes require self-contained audio and video filters",
                        ));
                    }
                }
            }
        }
        settings.configured = true;
        let recipe = Self {
            settings,
            two_pass: data.two_pass,
        };
        // Compilation enforces the same codec, option arity, value, map and filter
        // rules as a local export. Inspection performs no filesystem or process I/O.
        Ffmpeg::default()
            .open("input")
            .export()
            .with_recipe(&recipe)
            .inspect()?;
        Ok(recipe)
    }
}
impl Export {
    /// Replace this output's settings with a previously validated recipe.
    pub fn with_recipe(mut self, recipe: &OutputRecipe) -> Self {
        self.settings = recipe.settings.clone();
        self.state.two_pass = recipe.two_pass;
        self
    }
}

fn portable_filter(name: &str) -> bool {
    matches!(
        name,
        "scale"
            | "crop"
            | "pad"
            | "transpose"
            | "hflip"
            | "vflip"
            | "hue"
            | "bwdif"
            | "fps"
            | "volume"
            | "adelay"
            | "fade"
            | "afade"
            | "setparams"
            | "sidedata"
            | "format"
            | "aformat"
            | "aresample"
            | "atempo"
            | "setpts"
            | "asetpts"
            | "trim"
            | "atrim"
            | "setsar"
            | "setdar"
            | "null"
            | "anull"
            | "eq"
            | "unsharp"
            | "gblur"
            | "yadif"
            | "afrequencyshift"
            | "lowpass"
            | "highpass"
    )
}

/// Restrict graphs carried by queue jobs to operations that use job-owned inputs.
#[cfg(feature = "laravel")]
pub(crate) fn validate_queue_graph(graph: &str) -> Result<()> {
    super::validate_filter(graph)?;
    for (part, _) in resources::split(graph, ",;") {
        let mut body = part.trim();
        if body.is_empty() {
            continue;
        }
        while let Some(label) = body.strip_prefix('[') {
            body = label
                .split_once(']')
                .ok_or_else(|| Error::invalid("Unclosed graph input label"))?
                .1
                .trim_start();
        }
        let name = body.split(['=', '[']).next().unwrap_or("").trim();
        if !(portable_filter(name)
            || matches!(
                name,
                "split"
                    | "asplit"
                    | "concat"
                    | "amix"
                    | "amerge"
                    | "acrossfade"
                    | "crossfeed"
                    | "overlay"
                    | "xfade"
                    | "hstack"
                    | "vstack"
                    | "xstack"
                    | "scale2ref"
                    | "channelsplit"
                    | "channelmap"
                    | "pan"
                    | "apad"
                    | "tpad"
                    | "anullsrc"
                    | "color"
                    | "hwupload"
                    | "hwdownload"
            ))
            || super::options::matches(r"(?:[=:]\s*)/[^=]*=", body)
            || body.contains(['{', '}'])
        {
            return Err(Error::invalid(
                "Queued graphs require input streams and self-contained filters; attach resource files on their output",
            ));
        }
    }
    Ok(())
}
