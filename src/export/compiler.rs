use super::options::{Scope, matches as matches_pattern};
use super::resources::{Resources, split};
use super::*;
use crate::{Ffmpeg, ProbeResult, ProgressPhase};
use std::collections::{BTreeMap, BTreeSet};

type Outputs<'a> = Vec<(&'a Path, &'a Settings)>;

fn add(args: &mut Vec<String>, flag: impl Into<String>, value: impl Into<String>) {
    args.push(flag.into());
    args.push(value.into());
}
fn path_string(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::invalid("An FFmpeg path is not UTF-8"))
}
fn ext(path: &Path) -> String {
    path.extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}
fn audio_only(path: &Path) -> bool {
    matches!(
        ext(path).as_str(),
        "aac"
            | "aif"
            | "aiff"
            | "caf"
            | "flac"
            | "m4a"
            | "m4b"
            | "mka"
            | "mp3"
            | "oga"
            | "ogg"
            | "opus"
            | "wav"
    )
}
fn source(n: Option<usize>) -> String {
    n.map_or_else(|| "-1".into(), |x| x.to_string())
}
fn destination_identity(path: &Path) -> Result<PathBuf> {
    // Canonicalize the existing ancestor, including symlinks, to catch path aliases.
    let mut existing = path;
    let mut missing = Vec::new();
    while !existing.exists() {
        let n = existing
            .file_name()
            .ok_or_else(|| Error::invalid("Invalid destination path"))?;
        missing.push(n);
        existing = existing
            .parent()
            .filter(|v| !v.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
    }
    let mut key = existing.canonicalize()?;
    key.extend(missing.into_iter().rev());
    Ok(key)
}

impl Export {
    fn engine(&self) -> &Ffmpeg {
        &self.state.inputs[0].engine
    }
    fn destinations<'a>(&'a self, path: Option<&'a Path>) -> Result<Outputs<'a>> {
        if let Some(e) = &self.settings.invalid {
            return Err(Error::invalid(e));
        }
        if self.state.outputs.is_empty() {
            let dest = path
                .ok_or_else(|| Error::invalid("Pass a destination to save or declare outputs"))?;
            return Ok(vec![(dest, &self.settings)]);
        }
        if path.is_some() || self.settings.configured {
            return Err(Error::invalid(
                "Configure each declared output independently and use save_outputs()",
            ));
        }
        Ok(self
            .state
            .outputs
            .iter()
            .map(|(p, o)| (p.as_path(), &o.settings))
            .collect())
    }

    /// Inspect input and output positions without accessing source or destination files.
    pub fn inspect(&self) -> Result<Vec<String>> {
        let path = self
            .state
            .outputs
            .is_empty()
            .then_some(Path::new("inspection.mp4"));
        self.inspect_for(path)
    }
    /// Returns the redacted FFmpeg arguments for saving to `path`, or for the declared outputs
    /// with `None`, without accessing files. Inputs appear as `[input:N]` and outputs as
    /// `[output:N]`.
    pub fn inspect_for(&self, path: Option<&Path>) -> Result<Vec<String>> {
        let outputs = self.destinations(path)?;
        self.describe(&outputs)
    }
    fn describe(&self, outputs: &Outputs<'_>) -> Result<Vec<String>> {
        let mut res = Resources::new(&self.state.resources, outputs, None);
        let inputs = self
            .state
            .inputs
            .iter()
            .enumerate()
            .map(|(i, m)| m.inspect_input_args(i))
            .collect::<Result<Vec<_>>>()?;
        let output_paths = (0..outputs.len())
            .map(|n| format!("[output:{n}]"))
            .collect::<Vec<_>>();
        let command = self.compile(outputs, &inputs, &output_paths, &mut res, None, None)?;
        Ok(self.engine().redact_args(&command))
    }
    /// Encodes to a private workspace, validates the result and publishes it to the local
    /// file `path`. Fails when outputs were declared with [`Output::output`].
    pub fn save(&self, path: impl AsRef<Path>) -> Result<ExportResult> {
        self.execute(Some(path.as_ref()))
    }
    /// Encodes every output declared with [`Output::output`] or [`Output::with_output`]
    /// together, validates them, then publishes them in order. A failure after the first
    /// publication returns [`Error::Publication`].
    pub fn save_outputs(&self) -> Result<ExportResult> {
        self.execute(None)
    }
    fn execute(&self, path: Option<&Path>) -> Result<ExportResult> {
        let state = &self.state;
        if state.timeout.is_none() && state.idle_timeout.is_none() && state.cancellation.is_none() {
            return self.execute_scoped(path);
        }
        let mut scoped = self.clone();
        let now = std::time::Instant::now();
        let deadline = state
            .timeout
            .map(|duration| {
                now.checked_add(duration)
                    .ok_or_else(|| Error::invalid("Operation timeout is too large"))
            })
            .transpose()?;
        for media in &mut scoped.state.inputs {
            if let Some(deadline) = deadline {
                media.engine = media.engine.clone().with_deadline(deadline);
            }
            if let Some(idle) = state.idle_timeout {
                media.engine.config.idle_timeout = Some(
                    media
                        .engine
                        .config
                        .idle_timeout
                        .map_or(idle, |old| idle.min(old)),
                );
            }
            if let Some(cancel) = state.cancellation.clone() {
                media.engine = media.engine.clone().cancel_when(move || cancel());
            }
        }
        scoped.execute_scoped(path)
    }
    fn execute_scoped(&self, path: Option<&Path>) -> Result<ExportResult> {
        self.engine().check()?;
        let outputs = self.destinations(path)?;
        self.describe(&outputs)?;
        let mut unique = BTreeSet::new();
        for (path, _) in &outputs {
            if path.is_dir() || !unique.insert(destination_identity(path)?) {
                return Err(Error::invalid("Output destinations must be distinct files"));
            }
        }
        let engine = self.engine();
        engine.report_phase(ProgressPhase::Staging)?;
        let work = Workspace::new(engine)?;
        let inputs = self
            .state
            .inputs
            .iter()
            .map(Media::input_args)
            .collect::<Result<Vec<_>>>()?;
        if inputs.len() > 1 || outputs.len() > 1 {
            for path in inputs
                .iter()
                .filter_map(|args| args.last())
                .map(Path::new)
                .filter(|p| p.is_absolute())
            {
                if unique.contains(&path.canonicalize()?) {
                    return Err(Error::invalid(
                        "A composition destination cannot replace an input",
                    ));
                }
            }
        }
        engine.report_phase(ProgressPhase::Probing)?;
        let cover_track = self.check_overlays()?;
        let mut res = Resources::new(&self.state.resources, &outputs, Some(&work));
        let paths = outputs
            .iter()
            .enumerate()
            .map(|(i, (p, _))| {
                let ext = ext(p);
                if !ext.bytes().all(|c| c.is_ascii_alphanumeric()) {
                    return Err(Error::invalid("Invalid output extension"));
                }
                let mut path = work.path().join(format!("output-{i}"));
                if !ext.is_empty() {
                    path.set_extension(ext);
                }
                Ok(path)
            })
            .collect::<Result<Vec<_>>>()?;
        let dests = paths
            .iter()
            .map(|p| path_string(p))
            .collect::<Result<Vec<_>>>()?;
        let argv = self.compile(
            &outputs,
            &inputs,
            &dests,
            &mut res,
            Some(work.path()),
            cover_track,
        )?;
        res.stage(engine)?;
        let mut selections = BTreeMap::new();
        let expected = outputs
            .iter()
            .map(|(p, s)| self.expected_streams(p, s, &mut selections))
            .collect::<Result<Vec<_>>>()?;
        let duration = self.progress_duration(&outputs)?;
        let total_passes = if self.state.two_pass { 2 } else { 1 };
        if self.state.two_pass {
            let mut pass1 = Vec::new();
            for (i, t) in argv.iter().enumerate() {
                if i > 0 && argv[i - 1] == "-pass:v" {
                    pass1.push("1".into());
                } else if let Some(pos) = dests.iter().position(|v| v == t) {
                    add(&mut pass1, "-f", "null");
                    pass1.push(path_string(
                        &work.path().join(format!("analysis-{pos}.null")),
                    )?);
                } else {
                    pass1.push(t.clone());
                }
            }
            engine.run_pass(&pass1, ProgressPhase::Encoding, duration, 1, total_passes)?;
            for i in 0..outputs.len() {
                let prefix = format!("pass-{i}-");
                if !std::fs::read_dir(work.path())?
                    .filter_map(|entry| entry.ok())
                    .any(|entry| {
                        entry.file_name().to_string_lossy().starts_with(&prefix)
                            && entry.metadata().is_ok_and(|m| m.is_file() && m.len() > 0)
                    })
                {
                    return Err(Error::invalid("First pass produced no encoder statistics"));
                }
            }
        }
        engine.run_pass(
            &argv,
            ProgressPhase::Encoding,
            duration,
            total_passes,
            total_passes,
        )?;
        engine.report_phase(ProgressPhase::Validation)?;
        for ((staged, (_, settings)), expected) in paths.iter().zip(&outputs).zip(expected) {
            if !staged.is_file() || staged.metadata()?.len() == 0 {
                return Err(Error::invalid(
                    "FFmpeg produced an empty or missing artifact",
                ));
            }
            let meta = engine.open(staged).probe()?;
            check_tracks(&meta, settings, &expected)?;
        }
        engine.report_phase(ProgressPhase::Publication)?;
        let mut published = Vec::new();
        for (staged, (destination, _)) in paths.iter().zip(outputs) {
            if let Err(source) = engine
                .check()
                .and_then(|_| work.publish(staged, destination))
            {
                if published.is_empty() {
                    return Err(source);
                }
                return Err(Error::Publication {
                    published,
                    source: Box::new(source),
                });
            }
            published.push(destination.to_path_buf());
        }
        Ok(ExportResult::new(published))
    }
    fn progress_duration(&self, outputs: &Outputs<'_>) -> Result<Option<f64>> {
        if !self.state.graph.is_empty()
            || outputs.iter().any(|(_, s)| {
                s.audio
                    .filters
                    .iter()
                    .chain(&s.video.filters)
                    .chain(
                        s.audio_tracks
                            .values()
                            .chain(s.video_tracks.values())
                            .flat_map(|v| v.filters.iter()),
                    )
                    .any(|filter| crate::engine::changes_duration(filter))
            })
        {
            return Ok(None);
        }
        let inputs = if self.state.cover.is_some() || !self.state.watermarks.is_empty() {
            &self.state.inputs[..1]
        } else {
            &self.state.inputs[..]
        };
        let Some(longest) = self.engine().input_durations(inputs)? else {
            return Ok(None);
        };
        let duration = outputs
            .iter()
            .map(|(_, s)| match s.clip {
                None => longest,
                Some((start, length, _)) => {
                    length.unwrap_or(longest).min((longest - start).max(0.))
                }
            })
            .reduce(f64::max);
        Ok(duration.filter(|d| *d > 0.))
    }

    fn maps(&self, path: &Path, s: &Settings) -> Result<Vec<String>> {
        if let Some(i) = self.state.cover {
            return Ok(vec!["0:V?".into(), "0:a?".into(), format!("{i}:v:0")]);
        }
        if !s.maps.is_empty() {
            return s
                .maps
                .iter()
                .map(|map| match map {
                    Map::Spec(value) => Ok(value.clone()),
                    Map::Probed(stream, input, optional) => {
                        let index = stream
                            .index()
                            .ok_or_else(|| Error::invalid("Mapped stream has no source index"))?;
                        let id = stream.source_identity().ok_or_else(|| {
                            Error::invalid("Mapped stream must come from a media probe")
                        })?;
                        let matches = self
                            .state
                            .inputs
                            .iter()
                            .enumerate()
                            .filter(|(i, m)| {
                                m.identity() == id && input.is_none_or(|wanted| wanted == *i)
                            })
                            .map(|(i, _)| i)
                            .collect::<Vec<_>>();
                        let [source] = matches.as_slice() else {
                            return Err(Error::invalid(
                                "The mapped stream must identify exactly one input",
                            ));
                        };
                        Ok(format!(
                            "{source}:{index}{}",
                            if *optional { "?" } else { "" }
                        ))
                    }
                })
                .collect();
        }
        if audio_only(path) {
            return Ok(vec!["0:a:0".into()]);
        }
        let mut maps = Vec::new();
        if !s.omit_video {
            maps.push(
                if (s.require_video && !s.video.copying()) || !self.state.watermarks.is_empty() {
                    "0:V:0"
                } else {
                    "0:V:0?"
                }
                .into(),
            );
        }
        if !s.omit_audio {
            maps.push("0:a:0?".into());
        }
        Ok(maps)
    }

    fn compile(
        &self,
        outputs: &Outputs<'_>,
        inputs: &[Vec<String>],
        destinations: &[String],
        res: &mut Resources<'_>,
        work: Option<&Path>,
        cover_track: Option<usize>,
    ) -> Result<Vec<String>> {
        let state = &self.state;
        let engine = self.engine();
        options::validate(&state.global, Scope::Global, engine.config.restrict_options)?;
        let mut args = state.global.clone();
        let mut graphs = state
            .graph
            .iter()
            .map(|s| res.compile(s, None))
            .collect::<Result<Vec<_>>>()?;
        let composing = state.cover.is_none()
            && state.watermarks.is_empty()
            && (inputs.len() > 1 || !graphs.is_empty());
        if state.cover.is_some()
            && (inputs.len() != 2
                || outputs.len() != 1
                || !graphs.is_empty()
                || state.two_pass
                || !state.watermarks.is_empty())
        {
            return Err(Error::invalid(
                "Cover art requires one input, one output, and a single pass",
            ));
        }
        if !state.watermarks.is_empty()
            && (!graphs.is_empty()
                || inputs.len() != state.watermarks.len() + 1
                || state.watermarks.iter().any(|(_, m)| m.invalid))
        {
            return Err(Error::invalid(
                "Watermarks require one source and valid overlay settings",
            ));
        }
        let mut labels = Vec::new();
        let mut output_args = Vec::new();
        let mut seek = None;
        for (i, (path, s)) in outputs.iter().enumerate() {
            let audio_only = audio_only(path);
            if matches!(
                ext(path).as_str(),
                "m3u8" | "m3u" | "mpd" | "ffconcat" | "ism" | "ismv" | "ismc" | "segment"
            ) {
                return Err(Error::invalid(
                    "Use a streaming builder for a multi-file destination",
                ));
            }
            if s.clip.is_some_and(|(start, duration, _)| {
                !start.is_finite()
                    || start < 0.
                    || duration.is_some_and(|v| !v.is_finite() || v <= 0.)
            }) {
                return Err(Error::invalid("Invalid clip range"));
            }
            if let Some(e) = &s.invalid {
                return Err(Error::invalid(e));
            }
            if s.fast_start && !matches!(ext(path).as_str(), "mp4" | "m4v" | "m4a" | "mov" | "3gp")
            {
                return Err(Error::invalid(
                    "Fast start requires an MP4, M4V, M4A, MOV or 3GP destination",
                ));
            }
            if composing && s.maps.is_empty() {
                return Err(Error::invalid("Composition requires explicit stream maps"));
            }
            if inputs.len() > 1 && composing && (s.chapters_from.is_none() || !s.explicit_metadata)
            {
                return Err(Error::invalid(
                    "Multi-input composition requires explicit metadata and chapter sources",
                ));
            }
            let video_skipped = s.omit_video || audio_only;
            if (!s.maps.is_empty() && (s.omit_video || s.omit_audio))
                || (s.omit_audio && video_skipped && s.maps.is_empty())
            {
                return Err(Error::invalid(
                    "Output contains incompatible stream selections",
                ));
            }
            if s.metadata_from.is_some_and(|n| n >= inputs.len())
                || s.chapters_from.flatten().is_some_and(|n| n >= inputs.len())
            {
                return Err(Error::invalid("Unknown metadata or chapter input"));
            }
            let accurate = s.clip.is_some_and(|(_, _, mode)| mode == Seek::Accurate);
            s.video.validate("v", accurate)?;
            s.audio.validate("a", accurate)?;
            options::validate(&s.options, Scope::Output, engine.config.restrict_options)?;
            validate_copy_options(s)?;
            let settings_default = |t: &Track| {
                t.filters.is_empty() && (t.params.is_empty() || t.copying() && t.params.len() == 1)
            };
            if state.cover.is_some()
                && (!matches!(ext(path).as_str(), "mp3" | "m4a" | "mp4")
                    || !s.maps.is_empty()
                    || s.omit_video
                    || s.omit_audio
                    || !settings_default(&s.video)
                    || !settings_default(&s.audio)
                    || !s.video_tracks.is_empty()
                    || !s.audio_tracks.is_empty()
                    || !s.options.is_empty()
                    || !s.dispositions.is_empty()
                    || s.clip.is_some())
            {
                return Err(Error::invalid(
                    "Cover art requires MP3, M4A or MP4 with original unmodified streams",
                ));
            }
            if !state.watermarks.is_empty()
                && (video_skipped
                    || !s.maps.is_empty()
                    || s.video.copying()
                    || s.video_tracks.iter().any(|(n, t)| *n != 0 || t.copying()))
            {
                return Err(Error::invalid(
                    "Watermarks require a transcoded video output",
                ));
            }
            if state.two_pass
                && (video_skipped
                    || s.video.copying()
                    || !s.video.params.contains_key("c")
                    || !s.video.params.contains_key("b")
                    || !s.video_tracks.is_empty())
            {
                return Err(Error::invalid(
                    "Two-pass encoding requires a video encoder and a target bitrate on each output",
                ));
            }

            let mut maps = self.maps(path, s)?;
            let watermark = !state.watermarks.is_empty();
            if watermark {
                let mut main = s.video.filters.clone();
                if let Some(t) = s.video_tracks.get(&0) {
                    main.extend(t.filters.clone());
                }
                let chain = filters(&main, res, i)?;
                graphs.push(format!(
                    "[0:V:0]{}[wm{i}_0]",
                    if chain.is_empty() { "null" } else { &chain }
                ));
                for (j, (index, m)) in state.watermarks.iter().enumerate() {
                    let edit = if m.filters.is_empty() {
                        "format=rgba".into()
                    } else {
                        m.filters.join(",")
                    };
                    graphs.push(format!("[{index}:v:0]{edit}[wm{i}_image{j}]"));
                    graphs.push(format!("[wm{i}_{j}][wm{i}_image{j}]overlay=x={}:y={}:eof_action=repeat:repeatlast=1:shortest={}[wm{i}_{}]",m.x,m.y,i32::from(m.looping),j+1));
                }
                maps[0] = format!("[wm{i}_{}]", state.watermarks.len());
            }
            let out = &mut output_args;
            if let Some((start, duration, mode)) = s.clip {
                if mode == Seek::Keyframe {
                    if inputs.len() != 1 || outputs.len() != 1 || !graphs.is_empty() {
                        return Err(Error::invalid(
                            "Keyframe seeking needs a single source, output and no complex graph",
                        ));
                    }
                    seek = Some(start);
                } else {
                    add(out, "-ss", timestamp(start));
                }
                if let Some(d) = duration {
                    add(out, "-t", timestamp(d));
                }
            }
            for map in &maps {
                validate_map(map, inputs.len())?;
                if let Some(label) = map.strip_prefix('[') {
                    labels.push(label.trim_end_matches(']').to_owned());
                }
                let compiled = map
                    .strip_suffix('?')
                    .map_or_else(|| map.clone(), |s| format!("{}:?", s.trim_end_matches(':')));
                add(out, "-map", compiled);
            }
            add(out, "-map_metadata", source(s.metadata_from));
            add(
                out,
                "-map_chapters",
                source(
                    s.chapters_from
                        .unwrap_or(if s.clip.is_none() { Some(0) } else { None }),
                ),
            );
            if state.cover.is_some() {
                add(out, "-c", "copy");
                add(
                    out,
                    format!(
                        "-disposition:v:{}",
                        cover_track.map_or_else(|| "[cover-video-track]".into(), |n| n.to_string())
                    ),
                    "attached_pic",
                );
            } else {
                for (kind, base, tracks) in [
                    ("v", &s.video, &s.video_tracks),
                    ("a", &s.audio, &s.audio_tracks),
                ] {
                    if kind == "v" && video_skipped && s.maps.is_empty() {
                        continue;
                    }
                    encode(out, kind, base, None, base, s, i, res, watermark)?;
                    for (n, t) in tracks {
                        let merged = base.merged(t);
                        merged.validate(kind, accurate)?;
                        encode(out, kind, t, Some(*n), &merged, s, i, res, watermark)?;
                    }
                }
            }
            tags(out, s)?;
            if self.state.cover.is_none()
                && !video_skipped
                && !s.video.copying()
                && !s
                    .options
                    .iter()
                    .any(|v| matches!(v.split(':').next(), Some("-r" | "-fpsmax" | "-fps_mode")))
            {
                add(out, "-fps_mode:v", "passthrough");
            }
            if let Some(threads) = engine.config.threads
                && !s.options.iter().any(|v| v == "-threads")
            {
                add(out, "-threads", threads.to_string());
            }
            out.extend(s.options.clone());
            if state.two_pass {
                add(out, "-pass:v", "2");
                add(
                    out,
                    "-passlogfile:v",
                    path_string(&work.unwrap_or(Path::new("")).join(format!("pass-{i}")))?,
                );
            }
            out.push(destinations[i].clone());
        }
        validate_graph(&graphs, &labels, inputs.len())?;
        res.validate_usage()?;
        for (i, input) in inputs.iter().enumerate() {
            if i == 0
                && let Some(s) = seek
            {
                add(&mut args, "-ss", timestamp(s));
            }
            if let Some((_, mark)) = state.watermarks.iter().find(|(index, _)| *index == i)
                && mark.looping
            {
                add(&mut args, "-stream_loop", "-1");
            }
            args.extend(input.iter().cloned());
        }
        if !graphs.is_empty() {
            add(
                &mut args,
                "-filter_complex",
                graphs
                    .iter()
                    .map(|g| g.trim_end().trim_end_matches(';'))
                    .collect::<Vec<_>>()
                    .join(";"),
            );
        }
        args.extend(output_args);
        Ok(args)
    }
}

fn filters(list: &[String], res: &mut Resources<'_>, i: usize) -> Result<String> {
    Ok(list
        .iter()
        .map(|f| res.compile(f, Some(i)))
        .collect::<Result<Vec<_>>>()?
        .join(","))
}

#[allow(clippy::too_many_arguments)]
fn encode(
    args: &mut Vec<String>,
    kind: &str,
    track: &Track,
    n: Option<usize>,
    merged: &Track,
    s: &Settings,
    i: usize,
    res: &mut Resources<'_>,
    watermark: bool,
) -> Result<()> {
    let scope = n.map_or_else(|| kind.to_owned(), |n| format!("{kind}:{n}"));
    let default_pixel_format = kind == "v"
        && merged.default_pixel_format()
        && !s
            .options
            .iter()
            .any(|v| v == "-pix_fmt" || v.starts_with("-pix_fmt:"));
    track.append_params(args, &scope, default_pixel_format);
    if !track.filters.is_empty() && !(watermark && kind == "v") {
        add(
            args,
            format!("-filter:{scope}"),
            filters(&merged.filters, res, i)?,
        );
    }
    Ok(())
}
fn validate_copy_options(s: &Settings) -> Result<()> {
    for flag in s.options.iter().filter_map(|v| v.strip_prefix('-')) {
        let mut parts = flag.split(':');
        let name = parts.next().unwrap();
        if !options::encoder_option(name, "a")
            && !options::encoder_option(name, "v")
            && !matches!(name, "r" | "fpsmax")
        {
            continue;
        }
        let stream = parts.next();
        let n = parts.next().and_then(|v| v.parse::<usize>().ok());
        for (kind, base, tracks) in [
            ("v", &s.video, &s.video_tracks),
            ("a", &s.audio, &s.audio_tracks),
        ] {
            if stream.is_some_and(|k| k != kind) {
                continue;
            }
            let copied = match n {
                Some(i) => tracks
                    .get(&i)
                    .map_or_else(|| base.copying(), |t| base.merged(t).copying()),
                None => base.copying() || tracks.values().any(|t| base.merged(t).copying()),
            };
            if copied {
                return Err(Error::invalid(
                    "Encoder options cannot target a copied stream",
                ));
            }
        }
    }
    Ok(())
}
fn tags(out: &mut Vec<String>, s: &Settings) -> Result<()> {
    const SELECTOR: &str = r"^(?:[0-9]+|[vasdt](?::[0-9]+)?)$";
    for (selector, key, val) in &s.tags {
        if val.contains('\0')
            || !matches_pattern(r"^[A-Za-z0-9_.:-]+$", key)
            || selector
                .as_ref()
                .is_some_and(|s| !matches_pattern(SELECTOR, s))
        {
            return Err(Error::invalid("Invalid metadata selector or tag"));
        }
        add(
            out,
            selector
                .as_ref()
                .map_or_else(|| "-metadata".into(), |s| format!("-metadata:s:{s}")),
            format!("{key}={val}"),
        );
    }
    for (selector, flags) in &s.dispositions {
        const FLAGS: &str = "default dub original comment lyrics karaoke forced hearing_impaired visual_impaired clean_effects attached_pic timed_thumbnails non_diegetic captions descriptions metadata dependent still_image multilayer";
        if !matches_pattern(SELECTOR, selector)
            || (!flags.is_empty()
                && flags != "0"
                && !flags
                    .split('+')
                    .all(|f| FLAGS.split_whitespace().any(|s| f == s)))
        {
            return Err(Error::invalid("Invalid disposition selector or flags"));
        }
        add(
            out,
            format!("-disposition:{selector}"),
            if flags.is_empty() { "0" } else { flags },
        );
    }
    Ok(())
}
fn validate_map(map: &str, count: usize) -> Result<()> {
    if matches_pattern(r"^\[[A-Za-z_][A-Za-z0-9_]*\]$", map) {
        return Ok(());
    }
    if !matches_pattern(r"^-?[0-9]+(?::[^\x00\r\n?\[\]]+)?\??$", map)
        || map
            .trim_start_matches('-')
            .split([':', '?'])
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .is_none_or(|i| i >= count)
    {
        return Err(Error::invalid("Invalid stream map or input index"));
    }
    Ok(())
}

fn validate_graph(graphs: &[String], maps: &[String], inputs: usize) -> Result<()> {
    let mut labels: BTreeMap<&str, (u32, u32)> = BTreeMap::new();
    for graph in graphs {
        for (filter, _) in split(graph, ",;") {
            let mut quoted = false;
            let mut escaped = false;
            let mut input_position = true;
            let mut it = filter.char_indices().peekable();
            while let Some((i, c)) = it.next() {
                if escaped {
                    escaped = false;
                    input_position = false;
                    continue;
                }
                match c {
                    '\\' => {
                        escaped = true;
                    }
                    '\'' => {
                        quoted = !quoted;
                        input_position = false;
                    }
                    '[' if !quoted => {
                        let (end, _) = it
                            .by_ref()
                            .find(|(_, c)| *c == ']')
                            .ok_or_else(|| Error::invalid("Unclosed graph label"))?;
                        let label = &filter[i + 1..end];
                        if let Some(n) = label
                            .split(':')
                            .next()
                            .and_then(|n| n.parse::<usize>().ok())
                        {
                            if !input_position || n >= inputs {
                                return Err(Error::invalid("Unknown graph input"));
                            }
                        } else {
                            if !matches_pattern(r"^[A-Za-z_][A-Za-z0-9_]*$", label) {
                                return Err(Error::invalid("Invalid graph label"));
                            }
                            let count = labels.entry(label).or_default();
                            if input_position {
                                count.1 += 1;
                            } else {
                                count.0 += 1;
                            }
                        }
                    }
                    c if !c.is_whitespace() => input_position = false,
                    _ => (),
                }
            }
            if quoted || escaped {
                return Err(Error::invalid("Unterminated graph quote or escape"));
            }
        }
    }
    for label in maps {
        labels.entry(label).or_default().1 += 1;
    }
    if labels.values().any(|&count| count != (1, 1)) {
        return Err(Error::invalid(
            "A graph label must have one producer and one consumer; split streams explicitly",
        ));
    }
    Ok(())
}

impl Export {
    fn check_overlays(&self) -> Result<Option<usize>> {
        let state = &self.state;
        let check = |i: usize, allow_gif: bool, looping: bool| -> Result<()> {
            let probe = state.inputs[i].probe()?;
            let format = probe.get("format.format_name").and_then(|v| v.as_str());
            let stream = probe
                .video()
                .ok_or_else(|| Error::invalid("Overlay has no image stream"))?;
            let gif = format == Some("gif") && stream.codec() == Some("gif");
            let still = matches!(format, Some("png_pipe" | "jpeg_pipe" | "image2"))
                && matches!(stream.codec(), Some("png" | "mjpeg"));
            if probe.streams.len() != 1
                || (!still && !(allow_gif && gif))
                || (!gif && looping)
                || stream
                    .get("width")
                    .and_then(|n| n.as_u64())
                    .unwrap_or_default()
                    == 0
            {
                return Err(Error::invalid(
                    "Expected a decodable, standalone cover or watermark image",
                ));
            }
            Ok(())
        };
        for (i, mark) in &state.watermarks {
            check(*i, true, mark.looping)?;
        }
        if let Some(i) = state.cover {
            check(i, false, false)?;
            let probe = state.inputs[0].probe()?;
            if probe
                .streams
                .iter()
                .any(|s| !matches!(s.codec_type(), Some("video" | "audio")) || s.is_cover_art())
            {
                return Err(Error::invalid(
                    "Cover art requires a source containing only motion video and audio",
                ));
            }
            return Ok(Some(
                probe
                    .streams
                    .iter()
                    .filter(|s| s.codec_type() == Some("video"))
                    .count(),
            ));
        }
        Ok(None)
    }
    fn expected_streams(
        &self,
        path: &Path,
        s: &Settings,
        cache: &mut BTreeMap<(u64, String), Vec<SelectedStream>>,
    ) -> Result<Vec<Option<String>>> {
        let mut streams = Vec::new();
        for map in self.maps(path, s)? {
            if map.starts_with('[') {
                streams.push((None, None));
                continue;
            }
            let key = map
                .trim_end_matches('?')
                .trim_end_matches(':')
                .trim_start_matches('-');
            let (n, spec) = key.split_once(':').unwrap_or((key, ""));
            let i = n
                .parse::<usize>()
                .map_err(|_| Error::invalid("Invalid stream input index"))?;
            let media = &self.state.inputs[i];
            let key = (media.identity(), spec.to_owned());
            let found = match cache.entry(key) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(select_streams(media, spec)?)
                }
            };
            if found.is_empty() && !map.starts_with('-') && !map.ends_with('?') {
                return Err(Error::invalid("A required stream map matched no streams"));
            }
            for stream in found {
                let id = Some((i, stream.index));
                if map.starts_with('-') {
                    streams.retain(|(old, _)| *old != id);
                } else {
                    streams.push((id, Some(stream.codec_type.clone())));
                }
            }
        }
        if streams.is_empty() {
            return Err(Error::invalid("Stream maps selected no output streams"));
        }
        let expected = streams
            .into_iter()
            .map(|(_, kind)| kind)
            .collect::<Vec<_>>();
        if self.state.two_pass
            && !expected
                .iter()
                .any(|v| v.as_deref().is_none_or(|v| v == "video"))
        {
            return Err(Error::invalid(
                "Two-pass encoding requires a selected video stream",
            ));
        }
        Ok(expected)
    }
}
#[derive(serde::Deserialize)]
struct SelectedStream {
    index: u64,
    codec_type: String,
}
fn select_streams(media: &Media, spec: &str) -> Result<Vec<SelectedStream>> {
    #[derive(serde::Deserialize)]
    struct Response {
        #[serde(default)]
        streams: Vec<SelectedStream>,
    }
    let mut args = [
        "-v",
        "error",
        "-of",
        "json",
        "-show_entries",
        "stream=index,codec_type",
    ]
    .map(String::from)
    .to_vec();
    if !spec.is_empty() {
        add(&mut args, "-select_streams", spec);
    }
    args.extend(media.probe_args()?);
    let response: Response = serde_json::from_slice(&media.engine.run_probe(&args)?.stdout)?;
    Ok(response.streams)
}
fn check_tracks(
    probe: &ProbeResult,
    settings: &Settings,
    expected: &[Option<String>],
) -> Result<()> {
    if expected.len() != probe.streams.len()
        || expected
            .iter()
            .zip(&probe.streams)
            .any(|(e, actual)| e.as_deref().is_some_and(|s| Some(s) != actual.codec_type()))
    {
        return Err(Error::invalid(
            "Encoded streams do not match the output maps",
        ));
    }
    for (kind, tracks) in [
        ("audio", &settings.audio_tracks),
        ("video", &settings.video_tracks),
    ] {
        let count = probe
            .streams
            .iter()
            .filter(|s| s.codec_type() == Some(kind))
            .count();
        if tracks.keys().any(|&n| n >= count) {
            return Err(Error::invalid(format!("Unknown output {kind} track")));
        }
    }
    Ok(())
}
