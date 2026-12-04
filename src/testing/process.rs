//! Answers one FFmpeg or FFprobe command the way the binary would, without starting a process.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::streams::{self, Command, Endpoint, Stream};
use super::{Failure, FailureKind, FailurePhase, Recording, files, format_name};
use crate::{Ffmpeg, ProgressPhase, Result};

/// The capability categories a test may add names to.
pub(super) const CAPABILITIES: &[&str] = &[
    "encoders",
    "muxers",
    "filters",
    "bitstream_filters",
    "hardware_accelerators",
    "input_protocols",
    "output_protocols",
];

/// The release the fake binaries report.
const RELEASE: &str = "9.0.2";

/// The options that ask a binary for its version or one of its capability listings.
const LISTINGS: &[&str] = &[
    "-version",
    "-protocols",
    "-encoders",
    "-muxers",
    "-filters",
    "-bsfs",
    "-hwaccels",
];

const INPUT_PROTOCOLS: &[&str] = &[
    "concat", "crypto", "data", "file", "http", "https", "pipe", "rtmp", "rtp", "rtsp", "tcp",
    "tls", "udp",
];

const OUTPUT_PROTOCOLS: &[&str] = &[
    "crypto", "file", "http", "https", "pipe", "rtp", "tcp", "tls", "udp",
];

const ENCODERS: &[(char, &[&str])] = &[
    (
        'V',
        &[
            "libx264",
            "libx265",
            "libvpx",
            "libvpx-vp9",
            "libsvtav1",
            "libaom-av1",
            "mjpeg",
            "png",
            "gif",
            "ffv1",
        ],
    ),
    (
        'A',
        &[
            "aac",
            "libmp3lame",
            "libopus",
            "libvorbis",
            "flac",
            "pcm_s16le",
            "pcm_s24le",
            "pcm_f64le",
        ],
    ),
    ('S', &["webvtt", "mov_text", "ass", "srt"]),
];

const MUXERS: &[&str] = &[
    "adts",
    "dash",
    "flac",
    "gif",
    "hls",
    "image2",
    "image2pipe",
    "ipod",
    "matroska",
    "mov",
    "mp3",
    "mp4",
    "mpegts",
    "null",
    "nut",
    "ogg",
    "opus",
    "s16le",
    "f64le",
    "wav",
    "webm",
    "webvtt",
];

const FILTERS: &[&str] = &[
    "adelay",
    "aformat",
    "amix",
    "anull",
    "apad",
    "aresample",
    "asetpts",
    "atempo",
    "atrim",
    "colorchannelmixer",
    "concat",
    "crop",
    "drawbox",
    "drawtext",
    "format",
    "fps",
    "hstack",
    "loudnorm",
    "overlay",
    "pad",
    "palettegen",
    "paletteuse",
    "rotate",
    "scale",
    "setpts",
    "setsar",
    "settb",
    "showwavespic",
    "split",
    "subtitles",
    "tile",
    "tpad",
    "transpose",
    "trim",
    "unsharp",
    "volume",
    "volumedetect",
    "vstack",
];

const BITSTREAM_FILTERS: &[&str] = &[
    "aac_adtstoasc",
    "h264_mp4toannexb",
    "hevc_mp4toannexb",
    "null",
];

/// The FFprobe options that take no value.
const PROBE_FLAGS: &[&str] = &[
    "show_format",
    "show_streams",
    "show_chapters",
    "show_packets",
    "show_frames",
    "show_data",
    "count_frames",
    "count_packets",
    "hide_banner",
    "show_programs",
    "show_error",
];

/// What a faked process wrote and how it exited.
pub(crate) struct Answer {
    pub(crate) exit: Exit,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: String,
    /// Seconds of media the command encoded, which its progress reports cover.
    pub(crate) duration: Option<f64>,
}

/// How a faked process ended.
pub(crate) enum Exit {
    Code(i32),
    Signal(i32),
    Timeout,
}

impl Answer {
    fn output(stdout: Vec<u8>) -> Self {
        Self {
            exit: Exit::Code(0),
            stdout,
            stderr: String::new(),
            duration: None,
        }
    }

    fn error(diagnostics: String) -> Self {
        Self {
            exit: Exit::Code(1),
            stdout: Vec::new(),
            stderr: diagnostics,
            duration: None,
        }
    }

    fn failure(failure: &Failure) -> Self {
        let exit = match failure.kind {
            FailureKind::Exit => Exit::Code(1),
            FailureKind::Timeout => Exit::Timeout,
            FailureKind::Signal => Exit::Signal(9),
        };
        Self {
            exit,
            ..Self::error(failure.diagnostics.clone())
        }
    }
}

impl Recording {
    /// Answers a command for `engine`. `ffprobe` tells whether the engine ran its FFprobe binary,
    /// and `phase` is the phase of an FFmpeg pass.
    pub(crate) fn answer(
        &self,
        engine: &Ffmpeg,
        ffprobe: bool,
        args: &[String],
        phase: Option<ProgressPhase>,
    ) -> Result<Answer> {
        let tool = if ffprobe { "ffprobe" } else { "ffmpeg" };
        if let Some(listing) = self.listing(tool, args) {
            return Ok(Answer::output(listing.into_bytes()));
        }
        if ffprobe
            || args.iter().any(|arg| {
                matches!(
                    arg.as_str(),
                    "-print_format" | "-of" | "-show_streams" | "-show_entries"
                )
            })
        {
            return self.probe(args);
        }
        let phase = match phase {
            Some(ProgressPhase::Analysis) => FailurePhase::Analysis,
            _ => FailurePhase::Encoding,
        };
        self.encode(engine, args, phase)
    }

    /// The version or capability listing the command asks for, if it asks for one.
    fn listing(&self, tool: &str, args: &[String]) -> Option<String> {
        let option = args.iter().find(|arg| LISTINGS.contains(&arg.as_str()))?;
        let listed = |category: &str, defaults: &[&str]| {
            let mut names: Vec<String> = defaults.iter().map(|name| (*name).to_owned()).collect();
            for name in self.capabilities(category) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            names
        };
        let table =
            |header: &str, rows: Vec<String>| format!("{header}\n ------\n{}\n", rows.join("\n"));
        Some(match option.as_str() {
            "-version" => {
                format!("{tool} version {RELEASE} Copyright (c) 2000-2026 the FFmpeg developers\n")
            }
            "-protocols" => format!(
                "Supported file protocols:\nInput:\n  {}\nOutput:\n  {}\n",
                listed("input_protocols", INPUT_PROTOCOLS).join("\n  "),
                listed("output_protocols", OUTPUT_PROTOCOLS).join("\n  ")
            ),
            "-encoders" => {
                let mut rows = Vec::new();
                for (kind, names) in ENCODERS {
                    for name in *names {
                        rows.push(format!(" {kind}....D {name:<20} Fake encoder"));
                    }
                }
                // The crate reads only the names, so added encoders are listed as video.
                for name in self.capabilities("encoders") {
                    if !ENCODERS
                        .iter()
                        .any(|(_, names)| names.contains(&name.as_str()))
                    {
                        rows.push(format!(" V....D {name:<20} Fake encoder"));
                    }
                }
                table(
                    "Encoders:\n V..... = Video\n A..... = Audio\n S..... = Subtitle",
                    rows,
                )
            }
            "-muxers" => table(
                "Formats:",
                listed("muxers", MUXERS)
                    .iter()
                    .map(|name| format!("  E  {name:<15} Fake muxer"))
                    .collect(),
            ),
            "-filters" => table(
                "Filters:",
                listed("filters", FILTERS)
                    .iter()
                    .map(|name| format!(" .. {name:<16} V->V       Fake filter"))
                    .collect(),
            ),
            "-bsfs" => format!(
                "Bitstream filters:\n{}\n",
                listed("bitstream_filters", BITSTREAM_FILTERS).join("\n")
            ),
            "-hwaccels" => format!(
                "Hardware acceleration methods:\n{}\n",
                listed("hardware_accelerators", &[]).join("\n")
            ),
            _ => return None,
        })
    }

    /// Answers an FFprobe command with the metadata of its input, and a probe query with the
    /// packets and frames of its read interval.
    fn probe(&self, args: &[String]) -> Result<Answer> {
        let mut flags = Vec::new();
        let mut options = Vec::new();
        let mut input = None;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.strip_prefix('-') {
                Some("i") => input = args.next(),
                Some(name) if PROBE_FLAGS.contains(&name) => flags.push(name),
                Some(name) => options.push((name, args.next().map_or("", String::as_str))),
                None => input = Some(arg),
            }
        }
        let Some(input) = input else {
            return Ok(Answer::error("No input file was given\n".into()));
        };
        let media = self.media_for(input)?;
        if let Some(failure) = &media.failure
            && failure.phase == FailurePhase::Probing
        {
            return Ok(Answer::failure(failure));
        }
        let option = |name: &str| {
            options
                .iter()
                .rev()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| *value)
        };
        let entries = option("show_entries")
            .map(parse_entries)
            .unwrap_or_default();
        let shows = |section: &str, flag: &str| {
            flags.contains(&flag)
                || entries
                    .iter()
                    .any(|(name, _)| name.split('_').next() == Some(section))
        };

        let metadata = media.metadata;
        let selected = option("select_streams").map(|spec| streams::selected(&metadata, spec));
        let (mut rows, simulated): (Vec<Value>, Vec<Stream>) = metadata["streams"]
            .as_array()
            .into_iter()
            .flatten()
            .zip(Stream::read(&metadata, &[]))
            .filter(|(_, stream)| selected.as_ref().is_none_or(|s| s.contains(&stream.index)))
            .map(|(row, stream)| (row.clone(), stream))
            .unzip();
        for row in &mut rows {
            describe_codec(row, flags.contains(&"show_data"));
        }

        let mut packets = Vec::new();
        let mut frames = Vec::new();
        if let Some(interval) = option("read_intervals") {
            let (start, end) = interval.split_once("%+").unwrap_or((interval, ""));
            let start = start.parse::<f64>().unwrap_or(0.);
            let limit = end.strip_prefix('#').and_then(|n| n.parse::<usize>().ok());
            let until = match limit {
                Some(_) => f64::INFINITY,
                None => start + end.parse::<f64>().unwrap_or(f64::INFINITY),
            };
            let keyframes = option("skip_frame") == Some("nokey");
            for (row, stream) in rows.iter_mut().zip(&simulated) {
                let step = stream.packet_duration();
                let length = if stream.duration.is_finite() {
                    stream.duration
                } else {
                    10.
                };
                let end = until.min(length);
                // A video keyframe every two seconds.
                let interval = ((2. / step).round() as usize).max(1);
                let mut read = (0, 0);
                for n in 0.. {
                    let time = start + n as f64 * step;
                    if time >= end - 1e-9 || limit.is_some_and(|limit| n >= limit) {
                        break;
                    }
                    let key = stream.kind != "video" || n % interval == 0;
                    let packet = json!({
                        "stream_index": stream.index,
                        "pts_time": format!("{time:.6}"),
                        "duration_time": format!("{step:.6}"),
                        "key_frame": i32::from(key),
                        "flags": if key { "K__" } else { "___" },
                    });
                    read.0 += 1;
                    if key || !keyframes {
                        frames.push(packet.clone());
                        read.1 += 1;
                    }
                    packets.push(packet);
                }
                if flags.contains(&"count_packets") {
                    row["nb_read_packets"] = json!(read.0.to_string());
                }
                if flags.contains(&"count_frames") {
                    row["nb_read_frames"] = json!(read.1.to_string());
                }
            }
        }

        let mut data = Map::new();
        if shows("stream", "show_streams") {
            data.insert("streams".into(), Value::Array(rows));
        }
        if shows("packet", "show_packets") {
            data.insert("packets".into(), Value::Array(packets));
        }
        if shows("frame", "show_frames") {
            data.insert("frames".into(), Value::Array(frames));
        }
        if shows("chapter", "show_chapters") {
            let chapters = metadata.get("chapters").cloned().unwrap_or(json!([]));
            data.insert("chapters".into(), chapters);
        }
        if shows("format", "show_format") {
            data.insert("format".into(), metadata["format"].clone());
        }
        let mut data = Value::Object(data);
        select_entries(&mut data, &entries, &flags);
        Ok(Answer::output(serde_json::to_vec(&data)?))
    }

    /// Answers an FFmpeg command by writing the outputs it would write.
    fn encode(&self, engine: &Ffmpeg, args: &[String], phase: FailurePhase) -> Result<Answer> {
        let command = Command::parse(args);
        let mut inputs = Vec::new();
        let mut sources = Vec::new();
        let mut carried = None;
        for input in &command.inputs {
            let (streams, metadata, failure) = self.read(input)?;
            if let Some(failure) = failure {
                // A corrupt input fails every command that reads it.
                if failure.phase == FailurePhase::Probing || failure.phase == phase {
                    return Ok(Answer::failure(&failure));
                }
                carried.get_or_insert(failure);
            }
            inputs.push(streams);
            sources.push(metadata);
        }
        if phase == FailurePhase::Encoding
            && let Some(failure) = &engine.fake.failure
        {
            return Ok(Answer::failure(failure));
        }
        // An analysis pass writes the intermediate file a later pass reads, such as the prepared
        // audio of loudness normalization, so that file carries the failure of its input.
        let carried = carried.filter(|_| phase == FailurePhase::Analysis);
        let labels = streams::graph(command.global("filter_complex"), &inputs);
        let mut stdout = Vec::new();
        let mut stderr = String::new();
        let mut duration = 0_f64;
        for (number, output) in command.outputs.iter().enumerate() {
            let extension = extension(output);
            let streams = streams::output(output, &extension, &inputs, &labels);
            if streams.is_empty() {
                return Ok(Answer::error(format!(
                    "[out#{number}] Output file does not contain any stream\n"
                )));
            }
            duration = duration.max(longest(&streams));
            stderr.push_str(&reports(&command, output, &streams));
            if let Err(error) = self.write(
                output,
                &extension,
                &streams,
                &sources,
                carried.as_ref(),
                &mut stdout,
            ) {
                return Ok(Answer::error(format!(
                    "[out#{number}] Error opening output {}: {error}\n",
                    output.path
                )));
            }
        }
        Ok(Answer {
            stdout,
            stderr,
            duration: Some(duration),
            ..Answer::output(Vec::new())
        })
    }

    /// The streams of an input, its FFprobe metadata and its failure, if any.
    fn read(&self, input: &Endpoint) -> Result<(Vec<Stream>, Value, Option<Failure>)> {
        if input.value("f") == Some("lavfi") {
            let stream = Stream::generated(&input.path).clip(&input.options);
            let metadata = json!({"format": {}, "streams": [], "chapters": []});
            return Ok((vec![stream], metadata, None));
        }
        let media = self.media_for(&input.path)?;
        let streams = Stream::read(&media.metadata, &input.options);
        Ok((streams, media.metadata, media.failure))
    }

    /// Writes one output: a placeholder, images, or an HLS playlist with its segments.
    fn write(
        &self,
        output: &Endpoint,
        extension: &str,
        streams: &[Stream],
        sources: &[Value],
        carried: Option<&Failure>,
        stdout: &mut Vec<u8>,
    ) -> io::Result<()> {
        self.write_pass_log(output)?;
        let format = output.value("f");
        if format == Some("null") {
            return Ok(());
        }
        if format == Some("hls") {
            return self.hls(output, streams);
        }
        if format == Some("dash") {
            return self.dash(output, streams);
        }
        if let Some(width) = format.and_then(sample_bytes) {
            // Silence of the length of the audio, which a sparse file holds in no space at all.
            let bytes = streams.iter().find(|s| s.kind == "audio").map_or(0, |s| {
                let frames = (s.duration * s.sample_rate.unwrap_or(48000) as f64).round();
                frames as u64 * s.channels.unwrap_or(1) * width
            });
            if matches!(output.path.as_str(), "-" | "pipe:" | "pipe:1") {
                stdout.resize(stdout.len() + bytes as usize, 0);
                return Ok(());
            }
            fs::File::create(&output.path)?.set_len(bytes)?;
            self.wrote(Path::new(&output.path));
            return Ok(());
        }
        let image = match streams {
            [still] if still.kind == "video" => match still.codec.as_deref() {
                Some("png") => Some((still, false)),
                Some("mjpeg") => Some((still, true)),
                _ => None,
            },
            _ => None,
        }
        .filter(|_| {
            matches!(extension, "png" | "jpg" | "jpeg" | "image2" | "image2pipe")
                || matches!(format, Some("image2" | "image2pipe"))
        });
        let bytes = image
            .map(|(still, jpeg)| files::image(pixels(still.width), pixels(still.height), jpeg));
        if matches!(output.path.as_str(), "-" | "pipe:" | "pipe:1") {
            stdout.extend(bytes.unwrap_or_default());
            return Ok(());
        }
        match (image, bytes) {
            (Some((still, _)), Some(bytes)) if output.path.contains('%') => {
                let start = output
                    .value("start_number")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(1);
                let frames = (still.duration * still.fps - 1e-6).ceil().max(1.) as u64;
                for n in start..start + frames {
                    self.put(Path::new(&numbered(&output.path, n)), &bytes)?;
                }
                Ok(())
            }
            (_, Some(bytes)) => self.put(Path::new(&output.path), &bytes),
            _ => {
                let document = document(output, extension, streams, sources);
                self.put(
                    Path::new(&output.path),
                    &files::placeholder(&document, carried),
                )
            }
        }
    }

    /// Writes the statistics file of a first encoding pass, which the second pass reads.
    fn write_pass_log(&self, output: &Endpoint) -> io::Result<()> {
        let first = output
            .options
            .iter()
            .any(|(key, value)| key.split(':').next() == Some("pass") && value == "1");
        let prefix = output
            .options
            .iter()
            .rev()
            .find(|(key, _)| key.split(':').next() == Some("passlogfile"));
        if let (true, Some((_, prefix))) = (first, prefix) {
            fs::write(format!("{prefix}-0.log"), "# Fake two-pass statistics\n")?;
        }
        Ok(())
    }

    /// Writes an HLS playlist with one segment per segment duration, and its master playlist
    /// when the command names one.
    fn hls(&self, output: &Endpoint, streams: &[Stream]) -> io::Result<()> {
        let playlist = Path::new(&output.path);
        let dir = playlist.parent().unwrap_or(Path::new("."));
        let name = playlist
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("playlist");
        let seconds = output
            .value("hls_time")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| *v > 0.)
            .unwrap_or(2.);
        let fragmented = output.value("hls_segment_type") == Some("fmp4");
        let (extension, container) = if fragmented {
            ("m4s", "mp4")
        } else {
            ("ts", "ts")
        };
        let pattern = output.value("hls_segment_filename").map_or_else(
            || {
                dir.join(format!("{name}%d.{extension}"))
                    .to_string_lossy()
                    .into_owned()
            },
            str::to_owned,
        );
        let start = output
            .value("start_number")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let duration = Some(longest(streams)).filter(|d| *d > 0.).unwrap_or(10.);
        let mut text = format!(
            "#EXTM3U\n#EXT-X-VERSION:{}\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{start}\n",
            if fragmented { 7 } else { 3 },
            seconds.min(duration).ceil() as u64
        );
        match output.value("hls_playlist_type") {
            Some("vod") => text.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n"),
            Some("event") => text.push_str("#EXT-X-PLAYLIST-TYPE:EVENT\n"),
            _ => (),
        }
        if fragmented {
            let init = dir.join(output.value("hls_fmp4_init_filename").unwrap_or("init.mp4"));
            self.put(
                &init,
                &files::placeholder(&segment(streams, None, "mp4"), None),
            )?;
            text.push_str(&format!("#EXT-X-MAP:URI=\"{}\"\n", relative(dir, &init)));
        }
        for (n, length) in (start..).zip(lengths(duration, seconds)) {
            let path = PathBuf::from(numbered(&pattern, n));
            let document = segment(streams, Some(length), container);
            self.put(&path, &files::placeholder(&document, None))?;
            text.push_str(&format!("#EXTINF:{length:.6},\n{}\n", relative(dir, &path)));
        }
        text.push_str("#EXT-X-ENDLIST\n");
        self.put(playlist, text.as_bytes())?;
        if let Some(master) = output.value("master_pl_name") {
            let bandwidth = match streams.iter().filter_map(|s| s.bitrate).sum::<u64>() {
                0 => 1_000_000,
                sum => sum,
            };
            let mut attributes = format!("BANDWIDTH={bandwidth}");
            if let Some(video) = streams.iter().find(|s| s.kind == "video") {
                attributes.push_str(&format!(
                    ",RESOLUTION={}x{}",
                    pixels(video.width),
                    pixels(video.height)
                ));
            }
            let text = format!(
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:{attributes}\n{}\n\n",
                relative(dir, playlist)
            );
            self.put(&dir.join(master), text.as_bytes())?;
        }
        Ok(())
    }

    /// Writes a DASH manifest with an initialization file and segments per stream, and with
    /// `-hls_playlist 1`, the HLS master playlist and a media playlist per stream, laid out the
    /// way FFmpeg's DASH muxer lays them out.
    fn dash(&self, output: &Endpoint, streams: &[Stream]) -> io::Result<()> {
        let manifest = Path::new(&output.path);
        let dir = manifest.parent().unwrap_or(Path::new("."));
        let seconds = output
            .value("seg_duration")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| *v > 0.)
            .unwrap_or(5.);
        let init = output
            .value("init_seg_name")
            .unwrap_or("init-stream$RepresentationID$.m4s");
        let media = output
            .value("media_seg_name")
            .unwrap_or("chunk-stream$RepresentationID$-$Number%05d$.m4s");
        let hls = output.value("hls_playlist") == Some("1");
        let video = streams.iter().any(|s| s.kind == "video");
        let mut sets = String::new();
        let mut renditions = String::new();
        let mut variants = String::new();
        let mut total = 0_f64;
        for (set, members) in adaptation_sets(output.value("adaptation_sets"), streams)
            .iter()
            .enumerate()
        {
            sets.push_str(&format!(
                "\t\t<AdaptationSet id=\"{set}\" contentType=\"{}\" startWithSAP=\"1\" segmentAlignment=\"true\">\n",
                streams[members[0]].kind
            ));
            for &id in members {
                let stream = &streams[id];
                let duration = Some(stream.duration)
                    .filter(|d| d.is_finite() && *d > 0.)
                    .unwrap_or(10.);
                total = total.max(duration);
                let only = std::slice::from_ref(stream);
                let first = template(init, id, 0);
                self.put(
                    &dir.join(&first),
                    &files::placeholder(&segment(only, None, "mp4"), None),
                )?;
                let lengths = lengths(duration, seconds);
                let mut playlist = format!(
                    "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:1\n#EXT-X-MAP:URI=\"{first}\"\n",
                    seconds.min(duration).ceil() as u64
                );
                for (n, length) in (1..).zip(&lengths) {
                    let name = template(media, id, n);
                    let document = segment(only, Some(*length), "m4s");
                    self.put(&dir.join(&name), &files::placeholder(&document, None))?;
                    playlist.push_str(&format!("#EXTINF:{length:.6},\n{name}\n"));
                }
                playlist.push_str("#EXT-X-ENDLIST\n");
                let bits = bandwidth(stream);
                let codecs = codec_string(stream.codec.as_deref())
                    .map(|codec| format!(" codecs=\"{codec}\""))
                    .unwrap_or_default();
                let attributes = if stream.kind == "video" {
                    format!(
                        "width=\"{}\" height=\"{}\" sar=\"1:1\">\n",
                        pixels(stream.width),
                        pixels(stream.height)
                    )
                } else {
                    format!(
                        "audioSamplingRate=\"{}\">\n\t\t\t\t<AudioChannelConfiguration schemeIdUri=\"urn:mpeg:dash:23003:3:audio_channel_configuration:2011\" value=\"{}\" />\n",
                        stream.sample_rate.unwrap_or(48000),
                        stream.channels.unwrap_or(2)
                    )
                };
                sets.push_str(&format!(
                    "\t\t\t<Representation id=\"{id}\" mimeType=\"{}/mp4\"{codecs} bandwidth=\"{bits}\" {attributes}\t\t\t\t<SegmentTemplate timescale=\"1000\" initialization=\"{}\" media=\"{}\" startNumber=\"1\">\n\t\t\t\t\t<SegmentTimeline>\n{}\t\t\t\t\t</SegmentTimeline>\n\t\t\t\t</SegmentTemplate>\n\t\t\t</Representation>\n",
                    stream.kind,
                    init,
                    media,
                    timeline(&lengths),
                ));
                if !hls {
                    continue;
                }
                let name = format!("media_{id}.m3u8");
                self.put(&dir.join(&name), playlist.as_bytes())?;
                let codecs = codec_string(stream.codec.as_deref())
                    .map(|codec| format!(",CODECS=\"{codec}\""))
                    .unwrap_or_default();
                if video && stream.kind == "audio" {
                    // With video, FFmpeg lists the audio as renditions of one group.
                    renditions.push_str(&format!(
                        "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"group_A1\",NAME=\"audio_{id}\",DEFAULT={},CHANNELS=\"{}\",URI=\"{name}\"\n",
                        if renditions.is_empty() { "YES" } else { "NO" },
                        stream.channels.unwrap_or(2)
                    ));
                } else if stream.kind == "video" {
                    let audio = streams
                        .iter()
                        .filter(|s| s.kind == "audio")
                        .map(bandwidth)
                        .max();
                    variants.push_str(&format!(
                        "#EXT-X-STREAM-INF:BANDWIDTH={},RESOLUTION={}x{}{codecs}{}\n{name}\n\n",
                        bits + audio.unwrap_or(0),
                        pixels(stream.width),
                        pixels(stream.height),
                        if audio.is_some() {
                            ",AUDIO=\"group_A1\""
                        } else {
                            ""
                        }
                    ));
                } else {
                    variants.push_str(&format!(
                        "#EXT-X-STREAM-INF:BANDWIDTH={bits}{codecs}\n{name}\n\n"
                    ));
                }
            }
            sets.push_str("\t\t</AdaptationSet>\n");
        }
        self.put(
            manifest,
            format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" profiles=\"urn:mpeg:dash:profile:isoff-live:2011\" type=\"static\" mediaPresentationDuration=\"PT{total:.1}S\" maxSegmentDuration=\"PT{seconds:.1}S\" minBufferTime=\"PT{seconds:.1}S\">\n\t<Period id=\"0\" start=\"PT0.0S\">\n{sets}\t</Period>\n</MPD>\n"
            )
            .as_bytes(),
        )?;
        if hls {
            let master = output.value("hls_master_name").unwrap_or("master.m3u8");
            self.put(
                &dir.join(master),
                format!("#EXTM3U\n#EXT-X-VERSION:7\n{renditions}{variants}").as_bytes(),
            )?;
        }
        Ok(())
    }

    fn put(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        fs::write(path, bytes)?;
        self.wrote(path);
        Ok(())
    }
}

/// What the analysis filters of an output write to stderr: the volumes `volumedetect` measures
/// and the JSON report of `loudnorm` with `print_format=json`.
fn reports(command: &Command, output: &Endpoint, streams: &[Stream]) -> String {
    static FILTER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[,;\]])\s*(volumedetect|loudnorm)(?:=([^,;\[]*))?").unwrap()
    });
    let audio = streams.iter().find(|s| s.kind == "audio");
    let graphs = output
        .options
        .iter()
        .filter(|(key, _)| matches!(key.split(':').next(), Some("af" | "filter")))
        .map(|(_, graph)| graph.as_str())
        .chain(command.global("filter_complex"));
    let mut text = String::new();
    for captures in graphs.flat_map(|graph| FILTER.captures_iter(graph)) {
        if &captures[1] == "volumedetect" {
            let samples = audio.map_or(0., |s| {
                (s.duration * s.sample_rate.unwrap_or(48000) as f64).round()
                    * s.channels.unwrap_or(1) as f64
            });
            for line in [
                format!("n_samples: {samples}"),
                "mean_volume: -20.0 dB".into(),
                "max_volume: -3.0 dB".into(),
            ] {
                text.push_str(&format!("[Parsed_volumedetect_0 @ 0x5f3a2c0] {line}\n"));
            }
            continue;
        }
        let options: Vec<(&str, &str)> = captures
            .get(2)
            .map_or("", |m| m.as_str())
            .split(':')
            .filter_map(|option| option.split_once('='))
            .collect();
        let option = |name: &str, default: f64| {
            options
                .iter()
                .find(|(key, _)| *key == name)
                .and_then(|(_, value)| value.parse::<f64>().ok())
                .unwrap_or(default)
        };
        if !options.contains(&("print_format", "json")) {
            continue;
        }
        let linear = !options.contains(&("linear", "false"));
        let integrated = option("I", -24.);
        let report = json!({
            "input_i": "-20.00",
            "input_tp": "-3.00",
            "input_lra": "5.00",
            "input_thresh": "-30.00",
            "output_i": format!("{integrated:.2}"),
            "output_tp": format!("{:.2}", option("TP", -2.)),
            "output_lra": format!("{:.2}", option("LRA", 7.)),
            "output_thresh": format!("{:.2}", integrated - 10.),
            "normalization_type": if linear { "linear" } else { "dynamic" },
            "target_offset": "0.00",
        });
        text.push_str(&format!(
            "[Parsed_loudnorm_0 @ 0x5f3a2c0] \n{}\n",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        ));
    }
    text
}

/// The bytes of one sample of a raw PCM format, such as two for `s16le`.
fn sample_bytes(format: &str) -> Option<u64> {
    match format {
        "s16le" => Some(2),
        "f64le" => Some(8),
        _ => None,
    }
}

/// The lengths of the segments of `duration` seconds cut every `seconds`, the last one shorter.
fn lengths(duration: f64, seconds: f64) -> Vec<f64> {
    let count = (duration / seconds - 1e-9).ceil().max(1.) as u64;
    (0..count)
        .map(|n| (duration - n as f64 * seconds).min(seconds))
        .collect()
}

/// The output streams of each DASH adaptation set, from a value such as
/// `id=0,streams=0,1 id=1,streams=a`, or one set per stream without one.
fn adaptation_sets(value: Option<&str>, streams: &[Stream]) -> Vec<Vec<usize>> {
    let Some(value) = value else {
        return (0..streams.len()).map(|id| vec![id]).collect();
    };
    value
        .split_whitespace()
        .filter_map(|set| set.split_once("streams="))
        .map(|(_, members)| {
            members
                .split(',')
                .flat_map(|member| {
                    (0..streams.len())
                        .filter(move |id| streams[*id].is(member) || member.parse() == Ok(*id))
                })
                .collect::<Vec<_>>()
        })
        .filter(|members| !members.is_empty())
        .collect()
}

/// The name of file `n` of a DASH representation from a template such as
/// `segment-$RepresentationID$-$Number%06d$.m4s`.
fn template(template: &str, id: usize, n: u64) -> String {
    let pattern = template
        .replace("$RepresentationID$", &id.to_string())
        .replace("$Number$", "%d")
        .replace("$Number", "")
        .replace('$', "");
    numbered(&pattern, n)
}

/// The `S` elements of a DASH segment timeline in milliseconds, with repeats folded together.
fn timeline(lengths: &[f64]) -> String {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for length in lengths {
        let d = ((length * 1000.).round() as u64).max(1);
        match runs.last_mut() {
            Some((last, repeat)) if *last == d => *repeat += 1,
            _ => runs.push((d, 0)),
        }
    }
    runs.iter()
        .enumerate()
        .map(|(index, (d, r))| {
            let start = if index == 0 { "t=\"0\" " } else { "" };
            let repeat = if *r > 0 {
                format!(" r=\"{r}\"")
            } else {
                String::new()
            };
            format!("\t\t\t\t\t\t<S {start}d=\"{d}\"{repeat} />\n")
        })
        .collect()
}

/// The bits per second of a stream, from its bitrate or a typical one for its kind.
fn bandwidth(stream: &Stream) -> u64 {
    stream.bitrate.unwrap_or(if stream.kind == "video" {
        2_000_000
    } else {
        128_000
    })
}

/// The RFC 6381 string of a codec, as manifests and playlists name it.
fn codec_string(codec: Option<&str>) -> Option<&'static str> {
    Some(match codec? {
        "h264" => "avc1.640028",
        "hevc" => "hvc1.1.6.L93.90",
        "av1" => "av01.0.08M.08",
        "vp9" => "vp09.00.40.08",
        "aac" => "mp4a.40.2",
        "mp3" => "mp4a.40.34",
        "ac3" => "ac-3",
        "eac3" => "ec-3",
        "opus" => "opus",
        "flac" => "fLaC",
        _ => return None,
    })
}

/// The extension that decides the default codecs of an output, or its format for a pipe.
fn extension(output: &Endpoint) -> String {
    Path::new(&output.path)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|_| !output.path.starts_with("pipe:"))
        .or(output.value("f"))
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Adds the fields FFprobe reports for the codec, such as the profile that RFC 6381 codec
/// strings need, and with `-show_data`, the H.264 decoder configuration.
fn describe_codec(row: &mut Value, data: bool) {
    let Some(row) = row.as_object_mut() else {
        return;
    };
    match row.get("codec_name").and_then(Value::as_str) {
        Some("aac") => {
            row.entry("profile").or_insert(json!("LC"));
        }
        Some("h264") => {
            row.entry("profile").or_insert(json!("High"));
            if data {
                row.entry("extradata").or_insert(json!(
                    "00000000: 0164 001f ffe1 0000                      .d......\n"
                ));
            }
        }
        _ => (),
    }
}

/// The sections and fields of a `-show_entries` value such as `stream=index,codec_type:format`.
fn parse_entries(entries: &str) -> Vec<(String, Option<Vec<String>>)> {
    entries
        .split(':')
        .map(|entry| match entry.split_once('=') {
            Some((section, fields)) => (
                section.to_owned(),
                Some(fields.split(',').map(str::to_owned).collect()),
            ),
            None => (entry.to_owned(), None),
        })
        .collect()
}

/// Keeps only the fields that `-show_entries` selects from each section, as FFprobe does. A
/// section the command also shows in full keeps its tags and dispositions.
fn select_entries(data: &mut Value, entries: &[(String, Option<Vec<String>>)], flags: &[&str]) {
    let named = |section: &str| {
        entries
            .iter()
            .find(|(name, _)| name == section)
            .and_then(|(_, fields)| fields.as_ref())
    };
    let select = |row: &mut Value, section: &str, shown: bool| {
        let Some(row) = row.as_object_mut() else {
            return;
        };
        if let Some(fields) = named(section) {
            row.retain(|key, _| {
                fields.contains(key) || (shown && matches!(key.as_str(), "tags" | "disposition"))
            });
        }
        for part in ["tags", "disposition"] {
            if let Some(fields) = named(&format!("{section}_{part}"))
                && let Some(inner) = row.get_mut(part).and_then(Value::as_object_mut)
            {
                inner.retain(|key, _| fields.contains(key));
            }
        }
    };
    for (key, section) in [
        ("streams", "stream"),
        ("packets", "packet"),
        ("frames", "frame"),
        ("chapters", "chapter"),
    ] {
        let shown = flags.contains(&format!("show_{key}").as_str());
        for row in data
            .get_mut(key)
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            select(row, section, shown);
        }
    }
    if let Some(format) = data.get_mut("format") {
        select(format, "format", flags.contains(&"show_format"));
    }
}

/// The FFprobe metadata of an output: its streams, with the tags and chapters of the input its
/// options name.
fn document(output: &Endpoint, extension: &str, streams: &[Stream], sources: &[Value]) -> Value {
    let metadata = output.value("map_metadata");
    let keep = metadata != Some("-1");
    let source = |value: Option<&str>| sources.get(value.and_then(|v| v.parse().ok()).unwrap_or(0));
    let mut tags = source(metadata)
        .filter(|_| keep)
        .and_then(|input| input["format"]["tags"].as_object().cloned())
        .unwrap_or_default();
    for (key, value) in &output.options {
        if key == "metadata" || key == "metadata:g" {
            let (key, value) = value.split_once('=').unwrap_or((value, ""));
            if value.is_empty() {
                tags.remove(key);
            } else {
                tags.insert(key.into(), json!(value));
            }
        }
    }
    let chapters = match output.value("map_chapters") {
        Some("-1") => json!([]),
        other => source(other)
            .and_then(|input| input.get("chapters"))
            .filter(|chapters| chapters.is_array())
            .cloned()
            .unwrap_or(json!([])),
    };
    let rows = streams
        .iter()
        .enumerate()
        .map(|(index, stream)| stream.to_json(index, keep))
        .collect();
    container(
        rows,
        longest(streams),
        format_name(extension),
        tags,
        chapters,
    )
}

/// The FFprobe metadata of an HLS segment of this length, or of an initialization segment.
fn segment(streams: &[Stream], length: Option<f64>, extension: &str) -> Value {
    let rows = streams
        .iter()
        .enumerate()
        .map(|(index, stream)| {
            let mut stream = stream.clone();
            stream.duration = length.map_or(f64::INFINITY, |l| stream.duration.min(l));
            stream.to_json(index, true)
        })
        .collect();
    let duration = length.unwrap_or(f64::INFINITY);
    container(
        rows,
        duration,
        format_name(extension),
        Map::new(),
        json!([]),
    )
}

fn container(
    streams: Vec<Value>,
    duration: f64,
    format: &str,
    tags: Map<String, Value>,
    chapters: Value,
) -> Value {
    let streams: Vec<Value> = streams;
    let mut format = json!({
        "filename": "",
        "nb_streams": streams.len(),
        "format_name": format,
        "start_time": "0.000000",
        "probe_score": 100,
        "tags": tags,
    });
    if duration.is_finite() && duration > 0. {
        format["duration"] = json!(format!("{duration:.6}"));
    }
    json!({"streams": streams, "chapters": chapters, "format": format})
}

/// The longest finite duration of these streams, or zero.
fn longest(streams: &[Stream]) -> f64 {
    streams
        .iter()
        .map(|stream| stream.duration)
        .filter(|duration| duration.is_finite())
        .fold(0., f64::max)
}

fn pixels(size: f64) -> u32 {
    size.round().clamp(1., f64::from(u16::MAX)) as u32
}

/// The path of file `n` of a numbered pattern such as `segment-%06d.ts`.
fn numbered(pattern: &str, n: u64) -> String {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"%(0?)(\d*)d").unwrap());
    NUMBER
        .replace(pattern, |captures: &regex::Captures<'_>| {
            let width = captures[2].parse().unwrap_or(0);
            if captures[1].is_empty() {
                format!("{n:width$}")
            } else {
                format!("{n:0width$}")
            }
        })
        .into_owned()
}

/// The URI of `path` in a playlist in `dir`.
fn relative(dir: &Path, path: &Path) -> String {
    path.strip_prefix(dir)
        .ok()
        .or_else(|| path.file_name().map(Path::new))
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}
