//! Port of KOReadalong's EPUB package and SMIL parsing. Only referenced SMIL
//! is streamed; audio and text targets are checked against the ZIP directory.
//! SHA-256 v1 hashes the ordered clip fields (length-prefixed UTF-8, little-
//! endian u64 spine slots and IEEE-754 times), not ZIP bytes or skipped clips.

use super::timeline::Timeline;
use crate::library::epub::{Node, XML_LIMIT, entry, resolve, xml};
use anyhow::{Context, Result, ensure};
use quick_xml::{
    Reader, XmlVersion,
    events::{BytesStart, Event},
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::Path;
use zip::ZipArchive;

const SMIL_LIMIT: u64 = 32 * 1024 * 1024;
const CLIP_LIMIT: usize = 1_000_000;

/// Error context that distinguishes known narration failures from failures
/// inspecting a book whose narration status is unknown.
#[derive(Debug)]
pub struct DeclaredOverlay;

impl std::fmt::Display for DeclaredOverlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("declared EPUB media overlay")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    pub text_path: String,
    pub text_fragment: String,
    pub spine_index: usize,
    pub audio_path: String,
    pub clip_begin: f64,
    pub clip_end: f64,
}

#[derive(Debug)]
pub struct Overlays {
    pub timeline: Timeline,
    #[allow(dead_code)] // The saved-place check will consume this in Phase 4.
    pub content_hash: [u8; 32],
    pub skipped_clips: usize,
}

pub fn load(path: &Path) -> Result<Option<Overlays>> {
    load_archive(&mut ZipArchive::new(File::open(path)?)?)
}

fn load_archive(zip: &mut ZipArchive<impl Read + Seek>) -> Result<Option<Overlays>> {
    let container = xml(&entry(zip, "META-INF/container.xml", XML_LIMIT)?)?;
    let rootfiles = container.find("rootfiles").context("container has no rootfiles")?;
    let rootfile = rootfiles
        .all("rootfile")
        .find(|r| r.attr("media-type") == "application/oebps-package+xml")
        .or_else(|| rootfiles.find("rootfile"))
        .context("container has no rootfile")?;
    let opf_path = resolve("", required(rootfile, "full-path")?)?;
    let opf = xml(&entry(zip, &opf_path, XML_LIMIT)?)?;
    let declared =
        opf.find("manifest").is_some_and(|m| m.all("item").any(|item| item.attribute("media-overlay").is_some()));
    let parsed = parse(&opf, &opf_path, zip);
    if declared { parsed.context(DeclaredOverlay) } else { parsed }
}

fn required<'a>(node: &'a Node, attribute: &str) -> Result<&'a str> {
    node.attribute(attribute)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("{} is missing {attribute}", node.name))
}

fn parse(opf: &Node, opf_path: &str, zip: &mut ZipArchive<impl Read + Seek>) -> Result<Option<Overlays>> {
    let manifest = opf.find("manifest").context("OPF has no manifest")?;
    let spine = opf.find("spine").context("OPF has no spine")?;
    let mut items = HashMap::new();
    let mut xhtml_paths = HashSet::new();
    for item in manifest.all("item") {
        if let Some(id) = item.attribute("id") {
            ensure!(items.insert(id, item).is_none(), "duplicate manifest id {id}");
        }
        if item.attr("media-type") == "application/xhtml+xml" {
            let href = item.attr("href");
            if !href.is_empty() {
                let path = resolve(opf_path, href)?;
                ensure!(xhtml_paths.insert(path.clone()), "duplicate XHTML content href {path}");
            }
            if item.attribute("media-overlay").is_some() {
                required(item, "id")?;
            }
        }
    }

    let mut spine_paths = HashSet::new();
    let mut has_overlay = false;
    let mut clips = Vec::new();
    let mut skipped = 0;
    // Like crengine's relaxed spine, every resolved item with an ID and href
    // consumes a slot, regardless of media type, overlay, or linear="no".
    // Like KOReadalong's parser, fail rather than return a timeline for a
    // broken idref (crengine itself would simply omit its slot).
    for itemref in spine.all("itemref") {
        let id = required(itemref, "idref")?;
        let item = items.get(id).with_context(|| format!("spine references missing manifest item {id}"))?;
        let spine_index = spine_paths.len();
        let overlay = item.attribute("media-overlay");
        let href = item.attr("href");
        if href.is_empty() && overlay.is_none() {
            continue;
        }
        let path = resolve(opf_path, required(item, "href")?)?;
        ensure!(spine_paths.insert(path.clone()), "duplicate spine content href {path}");
        let Some(overlay) = overlay else { continue };
        let smil = items.get(overlay).with_context(|| format!("missing media-overlay {overlay}"))?;
        let smil_path = resolve(opf_path, required(smil, "href")?)?;
        has_overlay = true;
        let mut chapter = Vec::new();
        {
            let file = zip.by_name(&smil_path).with_context(|| format!("missing EPUB entry {smil_path}"))?;
            ensure!(file.size() <= SMIL_LIMIT, "SMIL exceeds {SMIL_LIMIT} bytes");
            stream_smil(BufReader::new(file.take(SMIL_LIMIT + 1)), &smil_path, &path, spine_index, |clip| {
                ensure!(clips.len() + skipped + chapter.len() < CLIP_LIMIT, "EPUB exceeds {CLIP_LIMIT} overlay clips");
                chapter.push(clip);
                Ok(())
            })
            .context("invalid SMIL")?;
        }
        // ZIP directory lookups must wait until the stream releases its borrow.
        for clip in chapter {
            for target in [&clip.text_path, &clip.audio_path] {
                ensure!(zip.index_for_name(target).is_some(), "missing EPUB entry {target}");
            }
            if clip.clip_end > clip.clip_begin {
                clips.push(clip);
            } else {
                skipped += 1;
            }
        }
    }
    if !has_overlay {
        return Ok(None);
    }
    let content_hash = content_hash(&clips);
    Ok(Some(Overlays { timeline: Timeline::new(clips)?, content_hash, skipped_clips: skipped }))
}

fn stream_smil(
    input: impl BufRead,
    smil: &str,
    content: &str,
    spine_index: usize,
    mut clip: impl FnMut(Clip) -> Result<()>,
) -> Result<()> {
    let mut reader = Reader::from_reader(input);
    reader.config_mut().expand_empty_elements = true;
    let mut buffer = Vec::new();
    let (mut depth, mut root, mut body, mut saw_body) = (0, false, false, false);
    struct Par {
        depth: usize,
        text: Option<String>,
        audio: Option<(String, f64, f64)>,
    }
    let mut par: Option<Par> = None;
    loop {
        let event = reader.read_event_into(&mut buffer);
        ensure!(reader.buffer_position() <= SMIL_LIMIT, "SMIL exceeds {SMIL_LIMIT} bytes");
        // XML errors can contain arbitrary document data; do not log them.
        match event.map_err(|_| anyhow::anyhow!("unreadable or malformed SMIL XML"))? {
            Event::Start(element) => {
                depth += 1;
                let name = element.local_name();
                if depth == 1 {
                    ensure!(!root, "SMIL has more than one root");
                    root = true;
                }
                if depth == 2 && name.as_ref() == b"body" && !saw_body {
                    body = true;
                    saw_body = true;
                } else if body {
                    if let Some(par) = &mut par {
                        if depth == par.depth + 1 {
                            let decoder = reader.decoder();
                            match name.as_ref() {
                                b"text" if par.text.is_none() => par.text = Some(smil_attr(&element, b"src", decoder)?),
                                b"audio" if par.audio.is_none() => {
                                    let src = smil_attr(&element, b"src", decoder)?;
                                    let begin =
                                        clock(&smil_attr(&element, b"clipBegin", decoder)?).context("clipBegin")?;
                                    let end = clock(&smil_attr(&element, b"clipEnd", decoder)?).context("clipEnd")?;
                                    par.audio = Some((src, begin, end));
                                }
                                _ => {}
                            }
                        }
                    } else if name.as_ref() == b"par" {
                        par = Some(Par { depth, text: None, audio: None });
                    }
                }
            }
            Event::End(_) => {
                ensure!(depth > 0, "unexpected SMIL end tag");
                if let Some(Par { text, audio, .. }) = par.take_if(|par| par.depth == depth) {
                    let (audio, begin, end) = audio.context("par has no audio")?;
                    let src = text.context("par has no text")?;
                    let (text_path, text_fragment) = text_target(&src, smil, content)?;
                    clip(Clip {
                        text_path,
                        text_fragment,
                        spine_index,
                        audio_path: resolve(smil, &audio)?,
                        clip_begin: begin,
                        clip_end: end,
                    })?;
                }
                if depth == 2 {
                    body = false;
                }
                depth -= 1;
            }
            Event::DocType(doctype) => ensure!(!doctype.contains(&b'['), "SMIL entity declarations are unsupported"),
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    ensure!(depth == 0 && saw_body, "SMIL is incomplete or has no body");
    Ok(())
}

fn smil_attr(element: &BytesStart<'_>, name: &[u8], decoder: quick_xml::Decoder) -> Result<String> {
    for attr in element.attributes() {
        let attr = attr.map_err(|_| anyhow::anyhow!("malformed SMIL attribute"))?;
        if attr.key.local_name().as_ref() == name {
            let value = attr
                .decoded_and_normalized_value(XmlVersion::Implicit1_0, decoder)
                .map_err(|_| anyhow::anyhow!("invalid SMIL attribute value"))?;
            if !value.is_empty() {
                return Ok(value.into_owned());
            }
            break;
        }
    }
    anyhow::bail!("SMIL element is missing {}", String::from_utf8_lossy(name))
}

fn text_target(src: &str, smil: &str, content: &str) -> Result<(String, String)> {
    let (i, len) = src
        .match_indices('#')
        .chain(src.match_indices("%23"))
        .map(|(i, separator)| (i, separator.len()))
        .min()
        .context("text src has no fragment")?;
    let (path, fragment) = (&src[..i], &src[i + len..]);
    ensure!(!fragment.is_empty(), "text src has no fragment");
    let text_path = if path.is_empty() { content.to_owned() } else { resolve(smil, path)? };
    Ok((text_path, fragment.to_owned()))
}

fn clock(value: &str) -> Result<f64> {
    fn digits(value: &str) -> bool {
        !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
    }
    fn decimal(value: &str) -> Option<f64> {
        let (whole, fraction) = value.split_once('.').map_or((value, None), |(w, f)| (w, Some(f)));
        if digits(whole) && fraction.is_none_or(digits) { value.parse().ok() } else { None }
    }
    fn seconds(value: &str) -> Option<f64> {
        let whole = value.split('.').next()?;
        decimal(value).filter(|_| whole.len() == 2 && whole < "60")
    }
    let value = value.trim();
    let parsed = (|| {
        if let Some((first, rest)) = value.split_once(':') {
            if !digits(first) {
                return None;
            }
            let prefix: f64 = first.parse().ok()?;
            return if let Some((minutes, sec)) = rest.split_once(':') {
                if minutes.len() != 2 || !digits(minutes) || minutes >= "60" {
                    return None;
                }
                let min: f64 = minutes.parse().ok()?;
                Some(prefix * 3600.0 + min * 60.0 + seconds(sec)?)
            } else {
                Some(prefix * 60.0 + seconds(rest)?)
            };
        }
        for (suffix, factor) in [("ms", 0.001), ("min", 60.0), ("h", 3600.0), ("s", 1.0)] {
            if let Some(number) = value.strip_suffix(suffix) {
                return Some(decimal(number.trim_end())? * factor);
            }
        }
        decimal(value)
    })();
    parsed.filter(|n| n.is_finite()).context("invalid SMIL clock")
}

fn content_hash(clips: &[Clip]) -> [u8; 32] {
    let mut hash = Sha256::new_with_prefix(b"verso-media-overlays-v1\0");
    for clip in clips {
        for field in [&clip.text_path, &clip.text_fragment, &clip.audio_path] {
            hash.update((field.len() as u64).to_le_bytes());
            hash.update(field.as_bytes());
        }
        hash.update((clip.spine_index as u64).to_le_bytes());
        hash.update(clip.clip_begin.to_le_bytes());
        hash.update(clip.clip_end.to_le_bytes());
    }
    hash.finalize().into()
}

#[cfg(test)]
mod tests;
