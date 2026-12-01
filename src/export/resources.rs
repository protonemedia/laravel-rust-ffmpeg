use super::{Export, Output, Settings, options, valid_color};
use crate::{Error, Result, Workspace};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ResourceKind {
    File,
    Text,
    Subtitle,
}
#[derive(Clone, Debug)]
pub(super) enum Resource {
    File(PathBuf),
    Text(String),
    Subtitle(PathBuf),
}
impl Resource {
    fn kind(&self) -> ResourceKind {
        match self {
            Self::File(_) => ResourceKind::File,
            Self::Text(_) => ResourceKind::Text,
            Self::Subtitle(_) => ResourceKind::Subtitle,
        }
    }
    fn extension(&self) -> &str {
        match self {
            Self::File(p) | Self::Subtitle(p) => p
                .extension()
                .and_then(|v| v.to_str())
                .filter(|v| v.len() <= 32 && v.bytes().all(|c| c.is_ascii_alphanumeric()))
                .unwrap_or("bin"),
            Self::Text(_) => "txt",
        }
    }
}
impl Export {
    /// Declares a local font or LUT file that a filter references as `{{name}}`, the whole value
    /// of `drawtext`'s `fontfile` or `lut3d`'s `file` option. The file is copied into the private
    /// workspace before encoding. Names must be distinct identifiers, and every declared
    /// resource must be used.
    pub fn resource(self, name: &str, path: impl AsRef<Path>) -> Self {
        self.declare(name, Resource::File(path.as_ref().into()))
    }
    /// Declares a standalone subtitle file for the `subtitles` filter's `filename` option,
    /// referenced as `{{name}}`. FFprobe must find only subtitle streams in it.
    pub fn subtitle_resource(self, name: &str, path: impl AsRef<Path>) -> Self {
        self.declare(name, Resource::Subtitle(path.as_ref().into()))
    }
    /// Declares literal text for the `drawtext` filter's `textfile` option, referenced as
    /// `{{name}}`. The filter must also set `expansion=none`, and the text cannot contain NUL.
    pub fn text_resource(self, name: &str, text: impl Into<String>) -> Self {
        self.declare(name, Resource::Text(text.into()))
    }
    fn declare(mut self, name: &str, resource: Resource) -> Self {
        if !options::matches(r"^[A-Za-z][A-Za-z0-9_]*$", name)
            || self.state.resources.insert(name.into(), resource).is_some()
        {
            self.settings
                .error("Resource names must be distinct identifiers");
        }
        self
    }
}
impl<C> Output<C> {
    /// Draws `text` literally with the font file at `font`, at font size `size`, `x`, `y` pixels
    /// from the top-left corner, in `color`, such as `white` or `#RRGGBB`. The font and text
    /// are staged privately. Needs an FFmpeg build with the `drawtext` filter.
    pub fn draw_text(
        self,
        text: impl Into<String>,
        font: impl AsRef<Path>,
        size: u32,
        x: i32,
        y: i32,
        color: &str,
    ) -> Self {
        self.change(|s|{
            if size==0 || !valid_color(color){s.error("Invalid text size or color");return;}
            let font=resource_filter(s,Resource::File(font.as_ref().into()));
            let text=resource_filter(s,Resource::Text(text.into()));
            s.require_video=true;
            s.video.filters.push(format!("drawtext=fontfile={font}:textfile={text}:expansion=none:reload=0:fontsize={size}:x={x}:y={y}:fontcolor={color}"));
        })
    }
    /// Renders the standalone subtitle file at `path`, such as an SRT file, into the video.
    /// The file is staged privately. Needs an FFmpeg build with the `subtitles` filter.
    pub fn burn_subtitles(self, path: impl AsRef<Path>) -> Self {
        self.change(|s| {
            let res = resource_filter(s, Resource::Subtitle(path.as_ref().into()));
            s.require_video = true;
            s.video.filters.push(format!("subtitles=filename={res}"));
        })
    }
    /// Applies the 3D color lookup table at `path`, such as a `.cube` file, with the `lut3d`
    /// filter. The file is staged privately.
    pub fn lut3d(self, path: impl AsRef<Path>) -> Self {
        self.change(|s| {
            let res = resource_filter(s, Resource::File(path.as_ref().into()));
            s.require_video = true;
            s.video.filters.push(format!("lut3d=file={res}"));
        })
    }
}
fn resource_filter(settings: &mut Settings, resource: Resource) -> String {
    let n = settings.resources.len();
    settings.resources.push(resource);
    format!("{{{{_local{n}}}}}")
}

pub(super) struct Resources<'a> {
    items: BTreeMap<String, (&'a Resource, PathBuf)>,
    used: BTreeSet<String>,
}
impl<'a> Resources<'a> {
    pub(super) fn new(
        named: &'a BTreeMap<String, Resource>,
        outputs: &[(&Path, &'a Settings)],
        workspace: Option<&Workspace>,
    ) -> Self {
        let root = workspace.map_or(Path::new(""), |w| w.path());
        let mut items = BTreeMap::new();
        let mut register = |id: String, res: &'a Resource| {
            let path = root.join(format!("resource-{}.{}", items.len(), res.extension()));
            items.insert(id, (res, path));
        };
        for (name, res) in named {
            register(name.clone(), res);
        }
        for (i, (_, settings)) in outputs.iter().enumerate() {
            for (j, res) in settings.resources.iter().enumerate() {
                register(format!("{i}:_local{j}"), res);
            }
        }
        Self {
            items,
            used: BTreeSet::new(),
        }
    }
    pub(super) fn validate_usage(&self) -> Result<()> {
        for (id, (r, _)) in &self.items {
            if !self.used.contains(id) {
                return Err(Error::invalid(format!("Unused filter resource {id}")));
            }
            if matches!(r, Resource::Text(text) if text.contains('\0')) {
                return Err(Error::invalid("Text resources cannot contain NUL"));
            }
        }
        Ok(())
    }
    pub(super) fn stage(&self, engine: &crate::Ffmpeg) -> Result<()> {
        for (res, path) in self.items.values() {
            match res {
                Resource::Text(text) => {
                    std::fs::write(path, text)?;
                }
                Resource::File(input) => {
                    std::fs::copy(input, path)?;
                }
                Resource::Subtitle(input) => {
                    std::fs::copy(input, path)?;
                    let meta = engine.open(path).probe()?;
                    if meta.streams.is_empty()
                        || meta.streams.iter().any(|s| {
                            s.get("codec_type").and_then(|v| v.as_str()) != Some("subtitle")
                        })
                    {
                        return Err(Error::invalid("Expected a standalone subtitle resource"));
                    }
                }
            }
        }
        Ok(())
    }
    pub(super) fn compile(&mut self, expr: &str, output: Option<usize>) -> Result<String> {
        super::settings::validate_filter(expr)?;
        if !expr.contains("{{") && !expr.contains("}}") {
            return Ok(expr.into());
        }
        let mut result = String::new();
        for (chain, sep) in split(expr, ",;") {
            result.push_str(&self.filter(chain, output)?);
            if let Some(c) = sep {
                result.push(c);
            }
        }
        Ok(result)
    }
    fn filter(&mut self, expr: &str, output: Option<usize>) -> Result<String> {
        if !expr.contains("{{") && !expr.contains("}}") {
            return Ok(expr.into());
        }
        let invalid = || Error::invalid("Invalid filter resource placeholder");
        let (prefix, args) = expr.split_once('=').ok_or_else(invalid)?;
        let filter = prefix
            .rsplit(']')
            .next()
            .unwrap()
            .trim()
            .split('@')
            .next()
            .unwrap();
        let (args, label) = args
            .find('[')
            .map_or((args, ""), |i| (&args[..i], &args[i..]));
        let mut keys = BTreeMap::new();
        for (arg, _) in split(args, ":") {
            let (key, val) = arg.split_once('=').ok_or_else(invalid)?;
            if keys.insert(key, val).is_some() {
                return Err(invalid());
            }
        }
        let mut args_out = Vec::new();
        for (arg, _) in split(args, ":") {
            let (key, val) = arg.split_once('=').unwrap();
            if !val.contains("{{") && !val.contains("}}") {
                args_out.push(arg.into());
                continue;
            }
            let name = val
                .strip_prefix("{{")
                .and_then(|v| v.strip_suffix("}}"))
                .ok_or_else(invalid)?;
            let id = if name.starts_with("_local") {
                format!("{}:{name}", output.ok_or_else(invalid)?)
            } else {
                name.into()
            };
            let (res, path) = self.items.get(&id).ok_or_else(invalid)?;
            let valid = match (filter, key, res.kind()) {
                ("drawtext", "fontfile", ResourceKind::File) => true,
                ("drawtext", "textfile", ResourceKind::Text) => {
                    keys.get("expansion") == Some(&"none")
                        && keys.get("reload").is_none_or(|v| *v == "0")
                        && !keys.contains_key("text")
                }
                ("subtitles", "filename", ResourceKind::Subtitle) => !keys.contains_key("f"),
                ("lut3d", "file", ResourceKind::File) => true,
                _ => false,
            };
            if !valid {
                return Err(invalid());
            }
            let path = path
                .to_str()
                .ok_or_else(|| Error::invalid("Filter resource paths must be UTF-8"))?;
            args_out.push(format!("{key}={}", escape_filter_path(path)));
            self.used.insert(id);
        }
        Ok(format!("{prefix}={}{label}", args_out.join(":")))
    }
}

/// Tokenize only top-level separators. FFmpeg owns the actual filter grammar.
pub(super) fn split<'a>(s: &'a str, separators: &str) -> Vec<(&'a str, Option<char>)> {
    let mut list = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if c == '\'' {
            quoted = !quoted;
            continue;
        }
        if !quoted && separators.contains(c) {
            list.push((&s[start..i], Some(c)));
            start = i + c.len_utf8();
        }
    }
    list.push((&s[start..], None));
    list
}
fn escape_filter_path(s: &str) -> String {
    let esc = |v: &str, special: &str| {
        let mut out = String::new();
        for c in v.chars() {
            if c.is_whitespace() || special.contains(c) {
                out.push('\\');
            }
            out.push(c);
        }
        out
    };
    esc(&esc(s, "\\': "), "\\'[],; ")
}
