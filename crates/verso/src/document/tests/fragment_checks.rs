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
}
