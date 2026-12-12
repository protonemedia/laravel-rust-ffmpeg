use super::{Bundle, Presentation, files_in, keyframes, name_ok, path_arg, push, validate_segment};
use crate::{Error, ExportResult, Media, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const INIT: &str = "init-$RepresentationID$.mp4";
const SEGMENT: &str = "segment-$RepresentationID$-$Number%06d$.m4s";

/// One DASH representation: a single mapped stream encoded at its own bitrate and placed in a
/// named adaptation set.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DashRepresentation {
    /// Extra encoder settings for this stream. A codec or bitrate set here overrides `codec`
    /// and `bitrate`, and a CRF replaces the target bitrate.
    #[serde(default)]
    pub settings: crate::export::Track,
    /// Name used as the key in [`DashResult::representations`] and as the shared HLS
    /// variant's `STABLE-VARIANT-ID`. ASCII letters, digits, `_` and `-`, starting with a
    /// letter or digit, and unique within the export.
    pub name: String,
    /// Adaptation set name, with the same character rules as `name`. Representations that
    /// share a name form one set and must all be video or all audio.
    pub adaptation_set: String,
    /// The single input stream, as `input:v:index` for video or `input:a:index` for audio,
    /// such as `0:v:0`.
    pub map: String,
    /// FFmpeg encoder, `libx264` for video and `aac` for audio by default.
    pub codec: String,
    /// Target bitrate in bits per second, passed as the stream's `-b` option. Must be positive.
    pub bitrate: u32,
    /// Output width in pixels for encoded video. `None` with a height set keeps the aspect
    /// ratio, rounded to an even number.
    pub width: Option<u32>,
    /// Output height in pixels for encoded video. `None` with a width set keeps the aspect
    /// ratio, rounded to an even number.
    pub height: Option<u32>,
    /// Filter expressions for this stream, applied in order before any scaling.
    pub filters: Vec<String>,
    video: bool,
}
impl DashRepresentation {
    /// Creates a video representation encoded with `libx264` at `bitrate` bits per second.
    pub fn video(
        name: impl Into<String>,
        set: impl Into<String>,
        map: impl Into<String>,
        bitrate: u32,
    ) -> Self {
        Self {
            settings: Default::default(),
            name: name.into(),
            adaptation_set: set.into(),
            map: map.into(),
            bitrate,
            codec: "libx264".into(),
            width: None,
            height: None,
            filters: vec![],
            video: true,
        }
    }
    /// Creates an audio representation encoded with `aac` at `bitrate` bits per second.
    pub fn audio(
        name: impl Into<String>,
        set: impl Into<String>,
        map: impl Into<String>,
        bitrate: u32,
    ) -> Self {
        Self {
            codec: "aac".into(),
            video: false,
            ..Self::video(name, set, map, bitrate)
        }
    }
    /// Scales the video to `width` pixels. Without a height, the height keeps the aspect
    /// ratio, rounded to an even number.
    #[must_use]
    pub fn width(mut self, width: u32) -> Self {
        self.width = Some(width);
        self
    }
    /// Scales the video to `height` pixels. Without a width, the width keeps the aspect
    /// ratio, rounded to an even number.
    #[must_use]
    pub fn height(mut self, height: u32) -> Self {
        self.height = Some(height);
        self
    }
    /// Scales the video to exactly `width` by `height` pixels.
    #[must_use]
    pub fn resize(self, width: u32, height: u32) -> Self {
        self.width(width).height(height)
    }
}

/// Files and structure of a published DASH export.
#[derive(Debug)]
pub struct DashResult {
    /// Every published file, starting with the manifest.
    pub files: ExportResult,
    /// Path of the published MPD, the target passed to [`DashExport::save`].
    pub manifest: PathBuf,
    /// Path of the shared HLS master playlist when [`DashExport::shared_hls`] is enabled.
    pub hls_playlist: Option<PathBuf>,
    /// Published initialization file and segments of each representation, keyed by
    /// representation name.
    pub representations: BTreeMap<String, Vec<PathBuf>>,
    /// Representation names in each adaptation set, keyed by set name, in the order they
    /// were added.
    pub adaptation_sets: BTreeMap<String, Vec<String>>,
}

/// Builder for a finite, clear DASH export with fragmented MP4 segments. Create one with
/// [`Media::dash`].
#[derive(Debug)]
pub struct DashExport {
    media: Media,
    inputs: Vec<Media>,
    seconds: f64,
    reps: Vec<DashRepresentation>,
    shared: bool,
    clip: Option<(f64, f64)>,
}

impl DashExport {
    pub(super) fn new(media: Media, seconds: f64) -> Self {
        Self {
            media,
            inputs: vec![],
            seconds,
            reps: vec![],
            shared: false,
            clip: None,
        }
    }
    /// Adds another input. The first added input is index 1 in representation maps.
    #[must_use]
    pub fn add_input(mut self, input: Media) -> Self {
        self.inputs.push(input);
        self
    }
    /// Adds a representation. At least one is required, and each becomes one output stream
    /// in the order added.
    #[must_use]
    pub fn representation(mut self, representation: DashRepresentation) -> Self {
        self.reps.push(representation);
        self
    }
    /// Also writes HLS playlists over the same fMP4 segments, using FFmpeg's `-hls_playlist`.
    /// The master names each variant after its representation in `STABLE-VARIANT-ID`.
    #[must_use]
    pub fn shared_hls(mut self, enabled: bool) -> Self {
        self.shared = enabled;
        self
    }
    /// Encodes `duration` seconds starting at `start` seconds, passed as `-ss` and `-t` after
    /// the inputs. Requires a non-negative start and a positive duration.
    #[must_use]
    pub fn clip(mut self, start: f64, duration: f64) -> Self {
        self.clip = Some((start, duration));
        self
    }

    /// Compiles the FFmpeg arguments without opening inputs or writing files. URLs are
    /// replaced with `[url]` when the engine redacts credentials.
    pub fn inspect(&self) -> Result<Vec<String>> {
        self.command(Path::new("[workspace]/entry.mpd"), true)
            .map(|args| self.media.engine.redact_args(&args))
    }

    fn command(&self, entry: &Path, inspect: bool) -> Result<Vec<String>> {
        validate_segment(self.seconds)?;
        if self.reps.is_empty() {
            return Err(Error::invalid("DASH requires at least one representation"));
        }
        let get = |m: &Media, i| {
            if inspect {
                m.inspect_input_args(i)
            } else {
                m.input_args()
            }
        };
        let mut args = get(&self.media, 0)?;
        for (i, m) in self.inputs.iter().enumerate() {
            args.extend(get(m, i + 1)?);
        }
        if let Some((start, duration)) = self.clip {
            if start < 0. || duration <= 0. || !start.is_finite() || !duration.is_finite() {
                return Err(Error::invalid("Invalid DASH clip"));
            }
            push(&mut args, "-ss", start);
            push(&mut args, "-t", duration);
        }
        let mut names = BTreeSet::new();
        let mut sets: BTreeMap<&str, (bool, Vec<usize>)> = BTreeMap::new();
        for (i, r) in self.reps.iter().enumerate() {
            if !name_ok(&r.name)
                || !name_ok(&r.adaptation_set)
                || !names.insert(&r.name)
                || r.bitrate == 0
                || r.width == Some(0)
                || r.height == Some(0)
            {
                return Err(Error::invalid("Invalid or duplicate DASH representation"));
            }
            let set = sets.entry(&r.adaptation_set).or_insert((r.video, vec![]));
            if set.0 != r.video {
                return Err(Error::invalid(
                    "DASH adaptation sets must contain one stream type",
                ));
            }
            set.1.push(i);
            let mut spec = r.map.split(':');
            let input = spec.next().and_then(|v| v.parse::<usize>().ok());
            let kind = spec.next();
            let index = spec.next().and_then(|v| v.parse::<usize>().ok());
            if !input.is_some_and(|v| v <= self.inputs.len())
                || kind != Some(if r.video { "v" } else { "a" })
                || index.is_none()
                || spec.next().is_some()
            {
                return Err(Error::invalid(
                    "DASH requires one explicit stream of the correct type",
                ));
            }
            push(&mut args, "-map", &r.map);
            let track = super::encoder(
                Some(&r.codec),
                r.bitrate,
                &r.settings,
                if r.video { "v" } else { "a" },
                self.clip.is_some(),
            )?
            .unwrap();
            if ["g", "keyint_min", "sc_threshold"]
                .iter()
                .any(|name| track.params.contains_key(*name))
            {
                return Err(Error::invalid(
                    "DASH sets the keyframes of each segment; remove the keyframe interval",
                ));
            }
            let codec = &track.params["c"];
            track.append_params(
                &mut args,
                &i.to_string(),
                codec == "libx264" && !track.params.contains_key("pix_fmt"),
            );
            let mut filters = r.filters.clone();
            filters.extend(track.filters.clone());
            for filter in &filters {
                crate::export::validate_filter(filter)?;
            }
            if r.video && codec != "copy" {
                keyframes(&mut args, &format!("-force_key_frames:{i}"), self.seconds);

                if r.width.is_some() || r.height.is_some() {
                    filters.push(format!(
                        "scale={}:{}",
                        r.width.map_or(-2, i64::from),
                        r.height.map_or(-2, i64::from)
                    ));
                }
            }
            if !filters.is_empty() {
                push(&mut args, &format!("-filter:{i}"), filters.join(","));
            }
        }
        let sets_arg = sets
            .values()
            .enumerate()
            .map(|(i, (_, ids))| {
                format!(
                    "id={i},streams={}",
                    ids.iter()
                        .map(usize::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        push(&mut args, "-f", "dash");
        push(&mut args, "-seg_duration", self.seconds);
        push(&mut args, "-adaptation_sets", sets_arg);
        push(&mut args, "-use_template", "1");
        push(&mut args, "-use_timeline", "1");
        push(&mut args, "-dash_segment_type", "mp4");
        push(&mut args, "-init_seg_name", INIT);
        push(&mut args, "-media_seg_name", SEGMENT);
        if self.shared {
            push(&mut args, "-hls_playlist", "1");
            push(&mut args, "-hls_master_name", "master.m3u8");
        }
        args.push(path_arg(entry)?);
        Ok(args)
    }

    /// Encodes every representation in one FFmpeg run, validates the manifest against the
    /// generated files, and publishes them. The MPD goes to `target`, which needs an `.mpd`
    /// extension, and the media go to a new `media-*` directory beside it.
    pub fn save(&self, target: impl AsRef<Path>) -> Result<DashResult> {
        let target = target.as_ref();
        let engine = &self.media.engine;
        engine.report_phase(crate::ProgressPhase::Staging)?;
        let bundle = Bundle::new(&self.media, target, "mpd")?;
        let dir = bundle.stage();
        let entry = dir.join("entry.mpd");
        let args = self.command(&entry, false)?;
        engine.report_phase(crate::ProgressPhase::Probing)?;
        let altered = self
            .reps
            .iter()
            .flat_map(|r| r.filters.iter().chain(&r.settings.filters))
            .any(|f| crate::engine::changes_duration(f));
        let duration = if altered {
            None
        } else {
            super::progress_duration(&self.media, &self.inputs, self.clip)?
        };
        engine.run_pass(&args, crate::ProgressPhase::Encoding, duration, 1, 1)?;
        engine.report_phase(crate::ProgressPhase::Validation)?;
        let mut text = String::new();
        fs::File::open(&entry)?
            .take(16 * 1024 * 1024 + 1)
            .read_to_string(&mut text)?;
        if text.len() > 16 * 1024 * 1024 {
            return Err(Error::invalid("Oversized DASH manifest"));
        }
        let manifest = roxmltree::Document::parse(&text)
            .map_err(|e| Error::invalid(format!("Invalid DASH manifest: {e}")))?;
        if !manifest
            .root_element()
            .has_tag_name(("urn:mpeg:dash:schema:mpd:2011", "MPD"))
            || manifest.root_element().attribute("type") != Some("static")
        {
            return Err(Error::invalid("Expected a complete static DASH manifest"));
        }
        if manifest.descendants().any(|n| {
            n.is_element()
                && matches!(
                    n.tag_name().name(),
                    "BaseURL" | "Location" | "SegmentList" | "SegmentBase"
                )
        }) {
            return Err(Error::invalid("Unexpected DASH resource declaration"));
        }
        let set_names = self
            .reps
            .iter()
            .map(|r| r.adaptation_set.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let mut children = BTreeSet::new();
        let mut representations = BTreeMap::new();
        for rep in manifest
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "Representation")
        {
            let id = rep
                .attribute("id")
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|v| *v < self.reps.len())
                .ok_or_else(|| Error::invalid("Unknown DASH representation"))?;
            let spec = &self.reps[id];
            let set_id = rep
                .parent_element()
                .filter(|n| n.tag_name().name() == "AdaptationSet")
                .and_then(|n| n.attribute("id"))
                .and_then(|id| id.parse::<usize>().ok());
            if set_id.and_then(|id| set_names.get(id)).copied()
                != Some(spec.adaptation_set.as_str())
            {
                return Err(Error::invalid(
                    "DASH representation is in the wrong adaptation set",
                ));
            }
            if rep.attribute("mimeType") != Some(if spec.video { "video/mp4" } else { "audio/mp4" })
            {
                return Err(Error::invalid("Unexpected DASH representation type"));
            }
            let template = rep
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "SegmentTemplate")
                .ok_or_else(|| Error::invalid("Missing DASH template"))?;
            if template.attribute("initialization") != Some(INIT)
                || template.attribute("media") != Some(SEGMENT)
            {
                return Err(Error::invalid("Unexpected DASH segment template"));
            }
            let start = template
                .attribute("startNumber")
                .unwrap_or("1")
                .parse::<usize>()
                .map_err(|_| Error::invalid("Bad DASH start number"))?;
            let mut count = 0usize;
            for step in template
                .descendants()
                .filter(|n| n.is_element() && n.tag_name().name() == "S")
            {
                if step
                    .attribute("d")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0)
                    == 0
                {
                    return Err(Error::invalid("Invalid DASH segment duration"));
                }
                let run = step
                    .attribute("r")
                    .unwrap_or("0")
                    .parse::<usize>()
                    .map_err(|_| Error::invalid("Invalid DASH segment repeat"))?;
                count = count
                    .checked_add(run)
                    .and_then(|v| v.checked_add(1))
                    .filter(|n| *n <= 1_000_000)
                    .ok_or_else(|| Error::invalid("Oversized DASH timeline"))?;
            }
            if count == 0 {
                return Err(Error::invalid("Empty DASH timeline"));
            }
            let end = start
                .checked_add(count)
                .ok_or_else(|| Error::invalid("Invalid DASH end number"))?;
            let mut names = vec![format!("init-{id}.mp4")];
            names.extend((start..end).map(|i| format!("segment-{id}-{i:06}.m4s")));
            children.extend(names.iter().map(|n| dir.join(n)));
            if representations
                .insert(
                    spec.name.clone(),
                    names.iter().map(|n| bundle.assets.path().join(n)).collect(),
                )
                .is_some()
            {
                return Err(Error::invalid("Duplicate DASH representation ID"));
            }
        }
        if representations.len() != self.reps.len() {
            return Err(Error::invalid("DASH manifest is missing representations"));
        }
        let hls_playlist = if self.shared {
            let master = dir.join("master.m3u8");
            let input = super::read_playlist(&master)?;
            let mut lines = input.lines().peekable();
            let mut text = String::new();
            while let Some(line) = lines.next() {
                text.push_str(line);
                if line.starts_with("#EXT-X-STREAM-INF:") {
                    let id = lines
                        .peek()
                        .and_then(|uri| uri.strip_prefix("media_"))
                        .and_then(|uri| uri.strip_suffix(".m3u8"))
                        .and_then(|id| id.parse::<usize>().ok())
                        .and_then(|i| self.reps.get(i));
                    let rep = id.ok_or_else(|| {
                        Error::invalid("DASH HLS variant has no matching representation")
                    })?;
                    text.push_str(&format!(",STABLE-VARIANT-ID=\"{}\"", rep.name));
                }
                text.push('\n');
            }
            fs::write(&master, text)?;
            let inventory = Presentation::open(&master)?;
            for r in inventory.files() {
                let path = dir.join(r.id);
                if r.kind == super::ResourceKind::Playlist {
                    children.insert(path);
                } else if !children.contains(&path) {
                    return Err(Error::invalid(
                        "HLS references a segment outside the DASH presentation",
                    ));
                }
            }
            Some(bundle.assets.path().join("master.m3u8"))
        } else {
            None
        };
        let all = files_in(dir)?
            .into_iter()
            .filter(|p| p != &entry)
            .collect::<BTreeSet<_>>();
        if all != children {
            return Err(Error::invalid(
                "DASH artifact inventory differs from manifest",
            ));
        }
        // Preserve the muxer's exact timeline, adding the published namespace to its two verified templates.
        let text = text
            .replace(
                &format!("initialization=\"{INIT}\""),
                &format!("initialization=\"{}/{INIT}\"", bundle.namespace()),
            )
            .replace(
                &format!("media=\"{SEGMENT}\""),
                &format!("media=\"{}/{SEGMENT}\"", bundle.namespace()),
            );
        fs::write(&entry, text)?;
        let files = bundle.publish(&entry, &children.into_iter().collect::<Vec<_>>())?;
        let mut adaptation_sets: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for rep in &self.reps {
            adaptation_sets
                .entry(rep.adaptation_set.clone())
                .or_default()
                .push(rep.name.clone());
        }
        Ok(DashResult {
            files,
            manifest: target.into(),
            hls_playlist,
            representations,
            adaptation_sets,
        })
    }
}
