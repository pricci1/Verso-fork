//! Media overlay parser cases ported from KOReadalong, plus the real ZIP loader.

use super::*;
use std::io::{Cursor, Write};
use zip::{ZipWriter, write::SimpleFileOptions};

#[test]
fn chapter_transition_fixture_matches_the_opf_and_smil() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/chapter-transition.epub");
    let overlays = load(&fixture).unwrap().unwrap();
    let clips = [
        ("frontmatter", "front-one", 3, "001", 0.0, 0.6),
        ("frontmatter", "front-two", 3, "001", 0.6, 1.2),
        ("chapter-one", "chapter-one", 5, "002", 0.0, 0.6),
        ("chapter-one", "chapter-two", 5, "002", 0.6, 1.2),
    ]
    .map(|(text, fragment, spine_index, audio, clip_begin, clip_end)| Clip {
        text_path: format!("OEBPS/text/{text}.xhtml"),
        text_fragment: fragment.into(),
        spine_index,
        audio_path: format!("audio/{audio}.wav"),
        clip_begin,
        clip_end,
    });
    assert_eq!(overlays.timeline.clips, clips);
    assert_eq!(overlays.skipped_clips, 0);
    assert_eq!(overlays.content_hash, load(&fixture).unwrap().unwrap().content_hash);
    let mut edited = clips;
    edited[3].clip_end = 1.1;
    assert_ne!(overlays.content_hash, content_hash(&edited));
}

#[test]
fn accepts_supported_clocks_and_rejects_malformed_ones() {
    for (value, seconds) in [
        ("01:02:03.25", 3723.25),
        ("1:02.25", 62.25),
        ("75:01", 4501.0),
        (" 1.25 h ", 4500.0),
        ("0.5min", 30.0),
        ("1500ms", 1.5),
        ("2s", 2.0),
        ("12.5", 12.5),
    ] {
        assert_eq!(clock(value).unwrap(), seconds, "{value}");
    }
    for value in ["", "00:60:01", "03:60", "1:2", "1:02.", "NaN", ".5", "1e3", "-4s", "1.2.3s"] {
        assert!(clock(value).is_err(), "{value}");
    }
}

const OPF: &str = r#"<package><manifest>
  <item id="cover" href="cover.svg" media-type="image/svg+xml"/>
  <item id="no-href"/>
  <item id="chapter" href="text/chapter.xhtml" media-type="application/xhtml+xml" media-overlay="overlay"/>
  <item id="overlay" href="smil/chapter.smil"/>
  <item id="extra" href="extra.xhtml" media-type="application/xhtml+xml" media-overlay="not-in-spine"/>
</manifest><spine><itemref idref="cover" linear="no"/><itemref idref="no-href"/><itemref idref="chapter"/></spine></package>"#;

const SMIL: &str = r##"<smil xmlns="http://www.w3.org/ns/SMIL"><body><seq><seq>
  <par><text src="../text/./chapter.xhtml%23one"/><audio src="../../audio.wav" clipBegin="2s" clipEnd="3s"/></par>
  <par><text src="#two"/><audio src="../../audio.wav" clipBegin="3s" clipEnd="4s"/></par>
</seq></seq></body></smil>"##;

fn read(opf: &str, smil: Option<&str>) -> Result<Option<Overlays>> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in [
        (
            "META-INF/container.xml",
            Some(
                r#"<container><rootfiles><rootfile full-path="ignored.xml"/>
            <rootfile full-path="book/nested/package.opf" media-type="application/oebps-package+xml"/>
            </rootfiles></container>"#,
            ),
        ),
        ("book/nested/package.opf", Some(opf)),
        ("book/nested/smil/chapter.smil", smil),
        ("book/nested/text/chapter.xhtml", Some("")),
        ("book/nested/cover.svg", Some("")),
        ("book/audio.wav", Some("")),
    ] {
        if let Some(data) = data {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(data.as_bytes()).unwrap();
        }
    }
    load_archive(&mut ZipArchive::new(zip.finish().unwrap()).unwrap())
}

#[test]
fn resolves_only_spine_overlays_and_counts_linear_no_and_missing_href() {
    let overlays = read(OPF, Some(SMIL)).unwrap().unwrap();
    assert_eq!(overlays.timeline.clips.len(), 2);
    for (clip, fragment) in overlays.timeline.clips.iter().zip(["one", "two"]) {
        assert_eq!(clip.spine_index, 1);
        assert_eq!(clip.text_path, "book/nested/text/chapter.xhtml");
        assert_eq!(clip.text_fragment, fragment);
        assert_eq!(clip.audio_path, "book/audio.wav");
    }
    assert!(read(&OPF.replace(" media-overlay=\"overlay\"", ""), None).unwrap().is_none());
}

#[test]
fn skips_only_nonpositive_clips_and_counts_an_all_skipped_overlay() {
    let one = SMIL.replace("clipEnd=\"3s\"", "clipEnd=\"2s\"");
    let overlays = read(OPF, Some(&one)).unwrap().unwrap();
    assert_eq!(overlays.skipped_clips, 1);
    assert_eq!(overlays.timeline.clips.len(), 1);
    assert_eq!(overlays.timeline.clips[0].text_fragment, "two");
    let all = one.replace("clipEnd=\"4s\"", "clipEnd=\"1s\"");
    let overlays = read(OPF, Some(&all)).unwrap().unwrap();
    assert_eq!(overlays.skipped_clips, 2);
    assert!(overlays.timeline.is_empty());
}

#[test]
fn streams_ten_thousand_word_clips_past_library_xml_limits() {
    use std::fmt::Write as _;
    let mut smil = String::from("<smil><body><seq>");
    const COUNT: usize = 10_000;
    for i in 0..COUNT {
        writeln!(smil, r##"<par><text src="#word-{i}"/><audio src="../../audio.wav" clipBegin="{i}s" clipEnd="{}s"/>{:120}</par>"##, i + 1, "").unwrap();
    }
    smil.push_str("</seq></body></smil>");
    assert!(smil.len() as u64 > XML_LIMIT);
    let overlays = read(OPF, Some(&smil)).unwrap().unwrap();
    let clips = &overlays.timeline.clips;
    assert_eq!(clips.len(), COUNT);
    assert_eq!(clips[0].text_fragment, "word-0");
    assert_eq!(clips[COUNT - 1].text_fragment, "word-9999");
    assert_eq!(clips[COUNT - 1].clip_end, 10_000.0);
    assert_eq!(overlays.skipped_clips, 0);
    eprintln!("streamed {} clips from {} uncompressed SMIL bytes", clips.len(), smil.len());
}

#[test]
fn identifies_fatal_errors_only_when_the_opf_declares_overlays() {
    let broken = SMIL.replace("clipEnd=\"3s\"", "clipEnd=\"not-a-clock\"");
    let error = read(OPF, Some(&broken)).unwrap_err();
    assert!(error.is::<DeclaredOverlay>());
    assert!(format!("{error:#}").contains("clipEnd: invalid SMIL clock"));
    assert!(!format!("{error:#}").contains("not-a-clock"));
    let error = read(OPF, Some(SMIL.trim_end_matches("</smil>"))).unwrap_err();
    assert!(error.is::<DeclaredOverlay>());
    let plain = OPF.replace(" media-overlay=\"overlay\"", "").replace(" media-overlay=\"not-in-spine\"", "");
    assert!(read(&plain, Some(&broken)).unwrap().is_none());
    let broken_plain = plain.replace("idref=\"chapter\"", "idref=\"missing\"");
    assert!(!read(&broken_plain, Some(&broken)).unwrap_err().is::<DeclaredOverlay>());
}

#[test]
fn rejects_duplicate_ids_and_spine_hrefs_and_broken_references() {
    for (opf, smil, message) in [
        (OPF.replace("id=\"extra\"", "id=\"chapter\""), Some(SMIL), "duplicate manifest id"),
        (OPF.replace("</spine>", "<itemref idref=\"chapter\"/></spine>"), Some(SMIL), "duplicate spine content href"),
        (OPF.replace("idref=\"chapter\"", "idref=\"missing\""), Some(SMIL), "missing manifest item"),
        (OPF.replace("media-overlay=\"overlay\"", "media-overlay=\"missing\""), Some(SMIL), "missing media-overlay"),
        (OPF.into(), None, "missing EPUB entry book/nested/smil/chapter.smil"),
    ] {
        let error = read(&opf, smil).unwrap_err();
        assert!(format!("{error:#}").contains(message), "{error:#}");
    }
    for (smil, message) in [
        (SMIL.replace("clipEnd=\"3s\"", "clipEnd=\"1:90\""), "invalid SMIL clock"),
        (SMIL.replace("../../audio.wav", "../../missing.wav"), "missing EPUB entry book/missing.wav"),
        (SMIL.replace("../../audio.wav", "../../../../audio.wav"), "archive path escapes root"),
        (SMIL.replace("%23one", ""), "text src has no fragment"),
    ] {
        let error = read(OPF, Some(&smil)).unwrap_err();
        assert!(format!("{error:#}").contains(message), "{error:#}");
    }
}
