//! Scope and arity checks for caller-supplied FFmpeg argument lists.
use std::collections::BTreeSet;

use regex::Regex;

use crate::{Error, Result};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Scope {
    Input,
    Output,
    Global,
}

pub(super) fn matches(pattern: &str, value: &str) -> bool {
    Regex::new(pattern)
        .expect("static validation pattern")
        .is_match(value)
}

fn listed(list: &str, name: &str) -> bool {
    list.split_whitespace().any(|entry| entry == name)
}

const RESERVED: &str = "i y n progress stats stdin loglevel v hide_banner xerror protocol_whitelist map map_metadata map_chapters filter filter_complex filter_script filter_complex_script lavfi vf af pass passlogfile";
const SWITCHES: &str = "accurate_seek an auto_conversion_filters autorotate autoscale benchmark benchmark_all bitexact copy_unknown copyinkf copyts debug_ts display_hflip display_vflip dn dump find_stream_info fix_sub_duration fix_sub_duration_heartbeat force_fps hex hide_banner hwaccels ignore_unknown n print_graphs re recast_media report shortest sn start_at_zero stats stdin vn vstats xerror y";
const GLOBAL: &str = "filter_threads filter_complex_threads init_hw_device filter_hw_device";
const INPUT: &str = "probesize analyzeduration thread_queue_size hwaccel hwaccel_device hwaccel_output_format ignore_loop";
pub(super) const VIDEO: &str = "preset tune profile level pix_fmt maxrate minrate bufsize g keyint_min sc_threshold bf refs x264-params x265-params svtav1-params cpu-used deadline row-mt rc cq rc-lookahead spatial-aq temporal-aq aq-strength color_primaries color_trc colorspace color_range";
pub(super) const AUDIO: &str = "ar ac q sample_fmt channel_layout compression_level strict";
const OTHER: &str = "f movflags fps_mode threads disposition streamid tag r fpsmax shortest c bsf avoid_negative_ts max_muxing_queue_size muxdelay muxpreload flush_packets video_track_timescale frag_duration min_frag_duration cluster_time_limit cluster_size_limit write_crc32";

pub(super) fn encoder_option(name: &str, kind: &str) -> bool {
    listed(if kind == "v" { VIDEO } else { AUDIO }, name)
}

pub(super) fn validate(tokens: &[String], scope: Scope, restricted: bool) -> Result<()> {
    let mut seen = BTreeSet::new();
    let mut devices = BTreeSet::new();
    let mut filter_device = None;
    let mut iter = tokens.iter();
    while let Some(flag) = iter.next() {
        let Some(body) = flag.strip_prefix('-') else {
            return Err(Error::invalid(
                "Expected an FFmpeg option starting with '-'",
            ));
        };
        let mut parts = body.split(':');
        let name = parts.next().unwrap();
        let stream = parts.next();
        let track = parts.next();
        if !matches(r"^[a-z0-9_][a-z0-9_-]*$", name)
            || stream.is_some_and(|s| !listed("a v s d t", s))
            || track.is_some_and(|s| !digits(s))
            || parts.next().is_some()
        {
            return Err(Error::invalid(format!("Invalid FFmpeg option {flag}")));
        }
        let positive = name.strip_prefix("no").unwrap_or(name);
        if listed(RESERVED, name) || listed(RESERVED, positive) {
            return Err(Error::invalid(format!(
                "{flag} is controlled by the package"
            )));
        }
        let allowed = match scope {
            Scope::Input => listed(INPUT, name) && stream.is_none(),
            Scope::Global => listed(GLOBAL, name) && stream.is_none(),
            Scope::Output => listed(VIDEO, name) || listed(AUDIO, name) || listed(OTHER, name),
        };
        if restricted && (!allowed || !valid_stream(name, stream)) {
            return Err(Error::invalid(format!(
                "Unsupported FFmpeg option {flag} in this scope"
            )));
        }
        if restricted && !seen.insert(flag) && !listed("streamid init_hw_device", name) {
            return Err(Error::invalid(format!("Repeated option {flag}")));
        }
        if listed(SWITCHES, name) || listed(SWITCHES, positive) {
            continue;
        }
        let value = iter
            .next()
            .ok_or_else(|| Error::invalid(format!("{flag} requires a value")))?;
        if value.contains(['\n', '\r', '\0'])
            || value
                .strip_prefix('-')
                .is_some_and(|v| !v.starts_with(|c: char| c.is_ascii_digit() || c == '.'))
        {
            return Err(Error::invalid(format!("{flag} requires a single argument")));
        }
        if !restricted {
            continue;
        }
        if !valid_value(name, value, stream) {
            return Err(Error::invalid(format!("Invalid value for {flag}")));
        }
        if name == "init_hw_device" {
            let device = value.split_once('=').unwrap().1;
            let id = device.split(['@', ':']).next().unwrap();
            if device
                .split_once('@')
                .is_some_and(|(_, parent)| !devices.contains(parent))
                || !devices.insert(id)
            {
                return Err(Error::invalid("Duplicate or undefined hardware device"));
            }
        }
        if name == "filter_hw_device" {
            filter_device = Some(value.as_str());
        }
    }
    if filter_device.is_some_and(|device| !devices.contains(device)) {
        return Err(Error::invalid(
            "Filter hardware device has not been declared",
        ));
    }
    Ok(())
}

/// Removes each option named in `flags` together with its value, so a helper called again
/// replaces its earlier tokens instead of repeating them.
pub(crate) fn remove(tokens: &mut Vec<String>, flags: &[&str]) {
    let mut kept = Vec::with_capacity(tokens.len());
    let mut iter = std::mem::take(tokens).into_iter();
    while let Some(token) = iter.next() {
        if flags.contains(&token.as_str()) {
            iter.next();
        } else {
            kept.push(token);
        }
    }
    *tokens = kept;
}

pub(super) fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())
}

pub(super) fn bitrate(s: &str) -> bool {
    matches(r"^[0-9]+(?:\.[0-9]+[kKmMgG]|[kKmMgG])?$", s)
        && s.trim_end_matches(['k', 'K', 'm', 'M', 'g', 'G'])
            .parse::<f64>()
            .is_ok_and(|v| v.is_finite() && v > 0.0)
}

fn valid_stream(name: &str, stream: Option<&str>) -> bool {
    let Some(s) = stream else {
        return true;
    };
    if listed(
        "avoid_negative_ts muxdelay muxpreload flush_packets video_track_timescale frag_duration min_frag_duration cluster_time_limit cluster_size_limit write_crc32 shortest f streamid",
        name,
    ) {
        return false;
    }
    if listed(
        "x264-params x265-params svtav1-params cpu-used deadline row-mt rc cq rc-lookahead spatial-aq temporal-aq aq-strength color_primaries color_trc colorspace color_range fpsmax",
        name,
    ) {
        return s == "v";
    }
    if listed("compression_level sample_fmt channel_layout strict", name) {
        return s == "a";
    }
    true
}

fn valid_value(name: &str, v: &str, stream: Option<&str>) -> bool {
    match name {
        "filter_threads" | "filter_complex_threads" | "probesize" | "thread_queue_size" | "g" | "keyint_min" | "refs" | "ar" | "ac" | "threads" | "max_muxing_queue_size" | "video_track_timescale" | "frag_duration" | "min_frag_duration" | "cluster_time_limit" | "cluster_size_limit" => digits(v) && v.bytes().any(|c| c != b'0'),
        "analyzeduration" | "sc_threshold" | "bf" | "q" | "cpu-used" | "rc-lookahead" | "aq-strength" | "compression_level" => digits(v),
        "ignore_loop" | "row-mt" | "spatial-aq" | "temporal-aq" | "flush_packets" | "write_crc32" => listed("0 1", v),
        "init_hw_device" => matches(r"^(cuda|vaapi|qsv|vulkan|videotoolbox|d3d11va)=[A-Za-z][A-Za-z0-9_]*(?::(?:[0-9]+|/dev/dri/renderD[0-9]+)|@[A-Za-z][A-Za-z0-9_]*)?$",v),
        "filter_hw_device" => matches(r"^[A-Za-z][A-Za-z0-9_]*$", v),
        "hwaccel" => listed("cuda vaapi qsv vulkan videotoolbox d3d11va dxva2", v),
        "hwaccel_device" => matches(r"^[A-Za-z0-9_/.:][A-Za-z0-9_/.:-]*$", v),
        "maxrate" | "minrate" | "bufsize" | "fpsmax" | "r" => matches(r"^[0-9]+(?:\.[0-9]+)?(?:[kKmMgG]|/[1-9][0-9]*)?$", v) && v.split('/').next().unwrap().trim_end_matches(['k','K','m','M','g','G']).parse::<f64>().is_ok_and(|n| n.is_finite() && n > 0.0),
        "f" => stream.is_none() && listed("mp4 mov matroska webm mpegts mp3 adts ogg wav flac avi nut",v),
        "fps_mode" => listed("passthrough cfr vfr auto",v),
        "c" => stream == Some("s") && matches(r"^[a-zA-Z0-9_]+$",v),
        "streamid" => matches(r"^[0-9]+:[0-9]+$", v),
        "x264-params" | "x265-params" | "svtav1-params" => valid_params(name, v),
        "deadline" => listed("best good realtime",v),
        "rc" => listed("constqp vbr cbr",v),
        "cq" => v.parse::<f64>().is_ok_and(|n| (0.0..=63.0).contains(&n)),
        "color_primaries" => listed("bt709 bt470m bt470bg smpte170m smpte240m film bt2020 smpte428 smpte431 smpte432 unspecified",v),
        "color_trc" => listed("bt709 gamma22 gamma28 smpte170m smpte240m linear iec61966-2-1 bt2020-10 bt2020-12 smpte2084 arib-std-b67 unspecified",v),
        "colorspace" => listed("rgb bt709 bt470bg smpte170m smpte240m bt2020nc bt2020c unspecified",v),
        "color_range" => listed("tv pc limited full unspecified",v),
        "sample_fmt" => listed("u8 s16 s32 s64 flt dbl u8p s16p s32p s64p fltp dblp",v),
        "channel_layout" => listed("mono stereo 2.1 3.0 4.0 quad 5.0 5.1 5.1(side) 7.1 7.1(wide)",v),
        "bsf" => stream.is_none_or(|s| listed("a v", s)) && v.split(',').all(|f| listed("aac_adtstoasc h264_mp4toannexb hevc_mp4toannexb extract_extradata remove_extra vp9_superframe av1_frame_merge null", f)),
        "avoid_negative_ts" => listed("auto disabled make_non_negative make_zero",v),
        "muxdelay" | "muxpreload" => matches(r"^[0-9]+(?:\.[0-9]+)?$",v) && v.parse::<f64>().is_ok_and(f64::is_finite),
        "strict" => v == "experimental",
        _ => matches(r"^[A-Za-z0-9_.,+][A-Za-z0-9_.,+-]*$",v),
    }
}

fn valid_params(name: &str, v: &str) -> bool {
    const COMMON: &str = "keyint min-keyint scenecut bframes b-adapt ref rc-lookahead aq-mode aq-strength qcomp psy-rd deblock vbv-maxrate vbv-bufsize vbv-init crf qp open-gop repeat-headers aud annexb weightp weightb";
    let mut seen = BTreeSet::new();
    v.split(':').all(|p| {
        p.split_once('=').is_some_and(|(key, value)| {
            let allowed = if name == "svtav1-params" {
                key == "lp"
            } else {
                listed(COMMON, key)
                    || (name == "x265-params"
                        && listed("pools frame-threads wpp sao rect amp rd ctu log-level", key))
            };
            allowed
                && seen.insert(key)
                && matches(r"^-?[0-9]+(?:\.[0-9]+)?$", value)
                && value.parse::<f64>().is_ok_and(f64::is_finite)
        })
    })
}
