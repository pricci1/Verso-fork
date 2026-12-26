//! The overlay spine slots match the merged EPUB DOM, including a plain item
//! between two narrated items.

use super::*;

pub(super) fn fragment_checks(engine: &CreEngine, layout: &Layout) {
    two_page_checks(engine, layout);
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
        <p id="duplicate">same</p><p id="duplicate">same</p>
        <p id="before-container">Keep this.</p><div id="container"><p>same</p></div>
        <p id="empty-hidden">Read <span style="display:none"/>this.</p>
        <p id="inline-icon">Read <img src="missing.png" alt="icon"/>this.</p>
        <p id="hard-break">Read<br/>this.</p><p id="after-break">After.</p>
        <p id="hidden-text">Read <span style="display:none">skip </span>this.</p>
        <p id="block-icon"><img style="display:block" src="missing.png" alt="icon"/>Read this.</p>
        <p id="splitting-icon">Read <img style="display:block" src="missing.png" alt="icon"/>this.</p>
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

    let anchor = |id| doc.fragment_position(0, id).unwrap();
    assert!(doc.next_visible_char(&anchor("container")).is_some());
    let broken_line = TextRange {
        start: doc.next_visible_char(&anchor("hard-break")).unwrap(),
        end: doc.next_visible_char(&anchor("after-break")).unwrap(),
    };
    assert_eq!(doc.range_text(&broken_line).as_deref(), Some("Read\nthis."));
    assert_eq!(doc.target_text(&anchor("hard-break")).as_deref(), Some("Readthis."));
    let cases = [
        ("before-container", vec![self::clip(0, "container")], Some("Keep this.")),
        ("empty-hidden", vec![], Some("Read this.")),
        ("inline-icon", vec![], Some("Read this.")),
        ("hard-break", vec![], None),
        ("hidden-text", vec![], None),
        ("block-icon", vec![], Some("Read this.")),
        ("splitting-icon", vec![], None),
    ];
    let mismatches: Vec<_> = cases
        .into_iter()
        .filter_map(|(id, next, expected)| {
            let actual = resolve(id, &next).and_then(|range| doc.range_text(&range));
            eprintln!("resolver {id}: {actual:?}");
            (actual.as_deref() != expected).then_some((id, actual, expected))
        })
        .collect();
    assert!(mismatches.is_empty(), "unexpected resolved text: {mismatches:?}");
    drop(doc);
    long_passage(engine, layout, &dir.path().join("long.epub"));
}

/// A passage over several pages: where `verso-book` puts its breaks and which
/// passage a page starts at.
fn long_passage(engine: &CreEngine, layout: &Layout, path: &std::path::Path) {
    // Under the resolver's 4,096-character limit.
    let words = (0..500).map(|i| format!("wörd{i}")).collect::<Vec<_>>().join(" ");
    write_sections_epub(path, &[format!(r#"<p id="long">{words}</p><p id="after">After.</p>"#)]);
    let doc = engine.open(path, layout, None).expect("open long passage fixture");
    let clips = vec![clip(0, "long"), self::clip(0, "after")];
    let timeline = crate::readalong::timeline::Timeline::new(clips).unwrap();
    let overlays = crate::readalong::overlays::Overlays { timeline, content_hash: [0; 32], skipped_clips: 0 };

    let range = crate::readalong::resolver::passage(&doc, &overlays, 0).expect("the long passage");
    let pages = crate::readalong::crossing::pages(&doc, &range).expect("a full layout");
    assert!(pages.breaks.len() >= 2, "{pages:?}");
    assert_eq!(
        pages.breaks.iter().map(|b| b.1).collect::<Vec<_>>(),
        (pages.first + 1..=pages.last).collect::<Vec<_>>()
    );
    // Each share of the characters is close to the share of the lines drawn
    // before that page: a break off by a page would be 16 of 125 lines out.
    let lines: Vec<usize> =
        (pages.first..=pages.last).map(|page| doc.passage_rects(page, &range).unwrap().len()).collect();
    let total = lines.iter().sum::<usize>() as f64;
    let mut before = 0;
    for (on_page, (share, _)) in lines.iter().zip(&pages.breaks) {
        before += on_page;
        assert!((share - before as f64 / total).abs() <= 0.03, "{share} after {before} of {total} lines");
    }

    let start_at = |page| crate::readalong::lookup::on_or_after_page(&doc, &overlays, page);
    assert_eq!(start_at(pages.first), Some(0));
    assert_eq!(start_at(pages.first + 1), Some(0), "a page inside the passage");
    let after = crate::readalong::resolver::passage(&doc, &overlays, 1).unwrap();
    assert_eq!(crate::readalong::lookup::selected(&doc, &overlays, &after), Some(1));
    assert_eq!(crate::readalong::lookup::selected(&doc, &overlays, &range), Some(0));
}

/// Two pages per screen: a passage on the right page, and one running from
/// the left page onto it, are on their screen, rectangles and page start
/// included.
fn two_page_checks(engine: &CreEngine, layout: &Layout) {
    let landscape = Layout { width: 1200, height: 800, ..layout.clone() };
    let two = PageLayout { two_pages: true, ..PageLayout::default() };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spread.epub");
    let body: String = (0..60)
        .map(|i| format!(r#"<p id="p{i}">Paragraph {i}: {}</p>"#, "river lantern harbour morning stone ".repeat(4)))
        .collect();
    write_sections_epub(&path, &[body]);
    let typography = Typography::default();
    let doc = engine.open_with_language(&path, "en", &landscape, Some((&typography, &two))).expect("open spread");
    let gutter = 600;
    let (mut right_only, mut across) = (0, 0);
    for i in 0..60 {
        let id = format!("p{i}");
        let range = crate::readalong::resolver::resolve(&doc, &clip(0, &id), &[]).expect("a paragraph");
        let screen = doc.position_page(&range.start).unwrap();
        if doc.position_page(&range.end) != Some(screen) {
            continue;
        }
        let top = doc.page_start(screen).unwrap();
        assert_ne!(doc.compare_positions(&range.start, &top), Some(std::cmp::Ordering::Less), "p{i} before its screen");
        let boxes = doc.passage_rects(screen, &range).unwrap();
        assert!(!boxes.is_empty(), "p{i} is on screen {screen} but has no rectangles");
        let left = boxes.iter().any(|(r, _)| r.x < gutter);
        let right = boxes.iter().any(|(r, _)| r.x >= gutter);
        right_only += usize::from(right && !left);
        across += usize::from(right && left);
    }
    assert!(right_only > 0, "no paragraph on a right page");
    assert!(across > 0, "no paragraph across the gutter");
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
