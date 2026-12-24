//! The overlay spine slots match the merged EPUB DOM, including a plain item
//! between two narrated items.

use super::*;

pub(super) fn fragment_checks(engine: &CreEngine, layout: &Layout) {
    let book = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/chapter-transition.epub");
    let mut doc = engine.open(&book, layout, None).expect("open chapter transition fixture");
    let page = doc.current_page();
    for (spine, fragment, wrapper) in [(3, "front-one", "DocFragment[4]"), (5, "chapter-one", "DocFragment[6]")] {
        let position = doc.fragment_position(spine, fragment).unwrap_or_else(|| panic!("missing {spine}#{fragment}"));
        assert!(position.0.split('/').any(|part| part == wrapper), "{spine}#{fragment}: {}", position.0);
        eprintln!("{spine}#{fragment}: {}", position.0);
    }
    assert_eq!(doc.fragment_position(4, "chapter-one"), None);
    assert_eq!(doc.current_page(), page);

    let found = doc.fragment_position(3, "front-one").unwrap();
    let clip = clip(3, "front-one");
    let text = crate::readalong::resolver::resolve(&doc, &clip, &[]).expect("fixture heading");
    let target_page = doc.position_page(&text.start).unwrap();
    assert_ne!(target_page, page);
    assert_eq!(doc.position_page(&doc.page_start(target_page).unwrap()), Some(target_page));
    let range = TextRange { start: found, end: text.end.clone() };
    let boxes = doc.passage_rects(target_page, &range).unwrap();
    assert!(!boxes.is_empty());
    assert_eq!(doc.current_page(), page);
    assert!(doc.passage_rects(page, &range).unwrap().is_empty());
    let selection = doc.select(target_page, &SelectionQuery::Geometry(text)).unwrap().unwrap();
    assert_eq!(boxes.iter().map(|(r, _)| *r).collect::<Vec<_>>(), selection.rects);
    drop(doc);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("exact.epub");
    let body = format!(
        r#"<p><span id="one">x</span><span id="soft">co&#173;<em>op</em><strong>erate</strong>.</span><span id="rest"> Other.</span></p>
        <p><span id="repeat1">same</span> <span id="repeat2">same</span></p>
        <p><span id="empty"></span><span id="space">&#160;</span><span id="hidden" style="display:none">same</span><span id="invisible" style="visibility:hidden">same</span><span id="repeat3">same</span></p>
        <p><span id="image"><img src="missing.png" alt="same" /></span><span id="repeat4">same</span></p>
        <p id="duplicate">same</p><p id="duplicate">same</p><div id="container"><p>same</p></div>
        <p><span id="outer">one <span id="inner">two</span></span></p>
        <p id="long">{}</p>"#,
        "a".repeat(4097)
    );
    write_sections_epub(&path, &[body]);
    let doc = engine.open(&path, layout, None).expect("open exact matching fixture");
    let resolve = |id, next: &[crate::readalong::overlays::Clip]| {
        crate::readalong::resolver::resolve(&doc, &self::clip(0, id), next)
    };
    let soft = resolve("soft", &[self::clip(0, "soft"), self::clip(0, "rest")]).expect("inline formatting");
    assert_eq!(doc.range_text(&soft).as_deref(), Some("co\u{ad}operate."));
    let one = resolve("one", &[self::clip(0, "soft")]).unwrap();
    assert_eq!(doc.range_text(&one).as_deref(), Some("x"));
    assert_ne!(resolve("repeat1", &[]).unwrap().start, resolve("repeat2", &[]).unwrap().start);
    for id in
        ["empty", "space", "hidden", "invisible", "image", "duplicate", "container", "long", "missing", ":~:text=same"]
    {
        assert!(resolve(id, &[]).is_none(), "accepted {id}");
    }
    assert!(resolve("outer", &[self::clip(0, "inner")]).is_none(), "cannot cross the next target");
    assert!(resolve("soft", &[self::clip(0, "one")]).is_none(), "next target is backwards");
    assert!(resolve("soft", &[self::clip(1, "missing"), self::clip(0, "one")]).is_some(), "stop at spine change");
    let mut other_path = self::clip(0, "missing");
    other_path.text_path = "other.xhtml".into();
    assert!(resolve("soft", &[other_path, self::clip(0, "one")]).is_some(), "stop at path change");
}

fn clip(spine_index: usize, text_fragment: &str) -> crate::readalong::overlays::Clip {
    crate::readalong::overlays::Clip {
        text_path: "text.xhtml".into(),
        text_fragment: text_fragment.into(),
        spine_index,
        audio_path: "silent.wav".into(),
        clip_begin: 0.,
        clip_end: 1.,
    }
}
