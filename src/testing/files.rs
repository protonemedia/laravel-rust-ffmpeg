//! Writes and reads the files the fake produces: placeholders that carry FFprobe metadata, and
//! small black PNG and JPEG images that decoders and the crate's header checks accept.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use serde_json::{Value, json};

use super::{Failure, FakeMedia};

/// The first line of every placeholder, followed by its metadata and failure as JSON. The PHP
/// package writes the same format, so both fakes read each other's placeholders.
const MARKER: &[u8] = b"LARAVEL-FFMPEG-FAKE\n";

/// The contents of a placeholder media file that carries this metadata and failure.
pub(super) fn placeholder(metadata: &Value, failure: Option<&Failure>) -> Vec<u8> {
    let mut bytes = MARKER.to_vec();
    let document = json!({"metadata": metadata, "failure": failure.map(Failure::to_json)});
    bytes.extend(document.to_string().into_bytes());
    bytes.push(b'\n');
    bytes
}

/// Describes a file that describes itself: a placeholder, a real PNG or JPEG image, or an HLS
/// playlist of placeholder segments.
pub(super) fn describe(path: &Path) -> Option<FakeMedia> {
    let mut reader = BufReader::new(File::open(path).ok()?);
    let start = reader.fill_buf().ok()?;
    if start.starts_with(MARKER) {
        reader.consume(MARKER.len());
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let document: Value = serde_json::from_str(&line).ok()?;
        return Some(FakeMedia {
            metadata: document["metadata"].clone(),
            failure: Failure::from_json(&document["failure"]),
        });
    }
    if start.starts_with(b"\x89PNG") || start.starts_with(b"\xff\xd8") {
        let jpeg = start[0] == 0xff;
        let (width, height) =
            crate::media::image_size(path, if jpeg { "jpg" } else { "png" }).ok()?;
        return Some(FakeMedia::still(width, height, jpeg));
    }
    if start.starts_with(b"#EXTM3U") {
        let mut text = String::new();
        reader.read_to_string(&mut text).ok()?;
        return playlist(path, &text);
    }
    None
}

/// Describes an HLS playlist as the streams of its first segment for the playlist's duration.
fn playlist(path: &Path, text: &str) -> Option<FakeMedia> {
    let mut duration = 0.;
    let mut first = None;
    for line in text.lines() {
        if let Some(extinf) = line.strip_prefix("#EXTINF:") {
            duration += extinf.split(',').next()?.parse::<f64>().ok()?;
        } else if !line.is_empty() && !line.starts_with('#') {
            first.get_or_insert(line);
        }
    }
    let mut media = describe(&path.parent()?.join(first?))?;
    let text = format!("{duration:.6}");
    media.metadata["format"]["duration"] = json!(text);
    media.metadata["format"]["format_name"] = json!("hls");
    for stream in media.streams_mut() {
        stream.insert("duration".into(), json!(text));
    }
    Some(media)
}

/// A black PNG or baseline JPEG image of this size.
pub(super) fn image(width: u32, height: u32, jpeg: bool) -> Vec<u8> {
    if jpeg {
        self::jpeg(width, height)
    } else {
        png(width, height)
    }
}

/// An 8-bit grayscale PNG. Every byte of its image data is zero, the filter byte of each row
/// included, so one literal and repeated copies of it compress the whole image.
fn png(width: u32, height: u32) -> Vec<u8> {
    let raw = u64::from(height) * (u64::from(width) + 1);
    let mut bits = Bits::default();
    // A final block with fixed Huffman codes.
    bits.push(1, 1);
    bits.push(1, 2);
    bits.code(0b0011_0000, 8);
    let mut remaining = raw - 1;
    while remaining >= 258 {
        // Length 258 is symbol 285, and distance 1 is distance code 0.
        bits.code(0b1100_0101, 8);
        bits.code(0, 5);
        remaining -= 258;
    }
    for _ in 0..remaining {
        bits.code(0b0011_0000, 8);
    }
    bits.code(0, 7);
    let mut zlib = vec![0x78, 0x01];
    zlib.extend(bits.finish());
    // The Adler-32 of n zero bytes: the first sum stays 1 and the second adds 1 per byte.
    let adler = ((raw % 65521) as u32) << 16 | 1;
    zlib.extend(adler.to_be_bytes());

    let mut header = Vec::new();
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    header.extend([8, 0, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in [(b"IHDR", header), (b"IDAT", zlib), (b"IEND", vec![])] {
        png.extend((data.len() as u32).to_be_bytes());
        let start = png.len();
        png.extend(kind);
        png.extend(&data);
        png.extend(crc32(&png[start..]).to_be_bytes());
    }
    png
}

/// A grayscale baseline JPEG. Every 8x8 block of a flat image has only a zero DC difference and
/// an end of block, so tables with one 1-bit code per class encode each block as two zero bits.
fn jpeg(width: u32, height: u32) -> Vec<u8> {
    let blocks = u64::from(width.div_ceil(8)) * u64::from(height.div_ceil(8));
    let bits = 2 * blocks;
    let mut scan = vec![0; (bits / 8) as usize];
    if bits % 8 != 0 {
        scan.push((1u8 << (8 - bits % 8)) - 1);
    }
    let table = [&[1u8][..], &[0; 15], &[0]].concat();
    let mut frame = vec![8];
    frame.extend((height as u16).to_be_bytes());
    frame.extend((width as u16).to_be_bytes());
    frame.extend([1, 1, 0x11, 0]);
    let mut jpeg = vec![0xff, 0xd8];
    for (marker, data) in [
        (0xdb, [&[0u8][..], &[1; 64]].concat()),
        (0xc0, frame),
        (0xc4, [&[0x00][..], &table].concat()),
        (0xc4, [&[0x10][..], &table].concat()),
        (0xda, vec![1, 1, 0, 0, 0x3f, 0]),
    ] {
        jpeg.extend([0xff, marker]);
        jpeg.extend(((data.len() + 2) as u16).to_be_bytes());
        jpeg.extend(data);
    }
    jpeg.extend(scan);
    jpeg.extend([0xff, 0xd9]);
    jpeg
}

/// Packs a deflate stream, which fills each byte from its least significant bit.
#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    current: u8,
    used: u8,
}

impl Bits {
    /// Appends the low `count` bits of a value, least significant first.
    fn push(&mut self, value: u32, count: u8) {
        for bit in 0..count {
            self.current |= (((value >> bit) & 1) as u8) << self.used;
            self.used += 1;
            if self.used == 8 {
                self.bytes.push(self.current);
                (self.current, self.used) = (0, 0);
            }
        }
    }

    /// Appends a Huffman code, which deflate stores most significant bit first.
    fn code(&mut self, code: u32, length: u8) {
        for bit in (0..length).rev() {
            self.push(code >> bit, 1);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.used > 0 {
            self.bytes.push(self.current);
        }
        self.bytes
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}
