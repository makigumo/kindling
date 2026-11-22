//! Internal link resolution, end to end (issue #50).
//!
//! An EPUB's footnote markers are ordinary hrefs, and neither Kindle format
//! follows an href: MOBI6 follows `filepos`, a byte offset into the merged
//! text blob, and KF8 follows `kindle:pos:fid:FFFF:off:OOOOOOOOOO`, a
//! fragment plus a base-32 byte offset inside it. These tests build the
//! `footnote_links` fixture and check that every link lands on the element
//! the source EPUB named.
//!
//! The fixture exists to make the failure modes distinguishable. Its three
//! documents deliberately reuse fragment names — `top`, `ref-1` and `local`
//! all appear in more than one — because a resolver that looks fragments up
//! in one table across the whole book sends every chapter's first footnote
//! to the same place and still looks plausible. Each assertion below names
//! the marker text it expects to find, so a wrong-but-valid offset fails
//! rather than passing.
//!
//! Chapter one carries an image, and it sits between a link and that link's
//! target on purpose. Rewriting an image `src` to a `recindex` shortens the
//! document by nine bytes here, so if that rewrite ever moves back to after
//! the offsets are measured, every target past the image is wrong by exactly
//! that much and `legacy_mobi_filepos_targets_land_on_the_named_element`
//! fails. Without the image the fixture cannot tell the two orderings apart.

mod common;

use common::*;

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn fixture_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// Build the fixture, optionally as a legacy dual-format `.mobi`, and parse
/// the result.
///
/// `slot` names a directory of this test's own: cargo runs the tests in
/// this file on parallel threads, and a shared output directory means one
/// test deletes the file another is reading.
fn build_footnote_fixture(legacy: bool, slot: &str) -> ParsedMobi {
    let opf = fixture_dir("footnote_links").join("footnote_links.opf");
    let tmp = std::env::temp_dir().join("kindling_links").join(slot);
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let out = tmp.join(if legacy { "out.mobi" } else { "out.azw3" });

    let mut cmd = Command::new(kindling_bin());
    cmd.arg("build")
        .arg(&opf)
        .arg("-o")
        .arg(&out)
        .arg("--no-validate");
    if legacy {
        cmd.arg("--legacy-mobi");
    }
    let run = cmd.output().expect("failed to spawn kindling-cli");
    assert!(
        run.status.success(),
        "build failed: {:?}\n--stderr--\n{}",
        run.status.code(),
        String::from_utf8_lossy(&run.stderr)
    );
    let raw = fs::read(&out).unwrap_or_else(|e| panic!("read {}: {e}", out.display()));
    parse_mobi_file(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", out.display()))
}

/// Decode a zero-padded base-32 value in Kindle's `0-9A-V` alphabet.
fn decode_base32(s: &str) -> usize {
    s.chars().fold(0usize, |acc, c| {
        let digit = match c {
            '0'..='9' => c as usize - '0' as usize,
            'A'..='V' => c as usize - 'A' as usize + 10,
            _ => panic!("{s:?} is not base-32"),
        };
        acc * 32 + digit
    })
}

/// The immediate text content of the element whose `<` is at `at`: the bytes
/// between that tag's `>` and the next `<`.
///
/// Every assertion below is written against this rather than a window of the
/// blob, because a window wide enough to hold an element is also wide enough
/// to reach the next one, and would accept an offset that is merely close.
fn element_text(blob: &str, at: usize) -> String {
    let tail = &blob[at..];
    let close = tail.find('>').map(|i| i + 1).unwrap_or(0);
    let end = tail[close..].find('<').map(|i| close + i).unwrap_or(close);
    tail[close..end].to_string()
}

/// The link's own text, which the fixture uses as its name.
fn link_label(blob: &str, at: usize) -> String {
    element_text(blob, at)
}

// ---------------------------------------------------------------------------
// MOBI6 / KF7: filepos
// ---------------------------------------------------------------------------

/// One rewritten link in the merged MOBI6 blob.
#[derive(Debug)]
struct Kf7Link {
    /// The link's own text, which the fixture uses as its name.
    label: String,
    /// Byte offset of the `<a` that carries it.
    tag_start: usize,
    /// Byte offset it points at, or `None` when it was left unresolved.
    target: Option<usize>,
}

/// Every `filepos` in the merged blob, in document order.
fn kf7_links(blob: &str) -> Vec<Kf7Link> {
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = blob[from..].find("filepos=") {
        let at = from + rel;
        let value = &blob[at + "filepos=".len()..at + "filepos=".len() + 10];
        let tag_start = blob[..at].rfind('<').expect("filepos outside a tag");
        out.push(Kf7Link {
            label: link_label(blob, tag_start),
            tag_start,
            target: value.parse::<usize>().ok(),
        });
        from = at + "filepos=".len() + 10;
    }
    out
}

#[test]
fn legacy_mobi_rewrites_every_internal_link_to_a_filepos() {
    let parsed = build_footnote_fixture(true, "rewrites");
    let kf7 = &parsed.kf7;
    let blob = extract_text_blob(&parsed, kf7);
    let blob = String::from_utf8(blob).expect("KF7 blob is UTF-8");

    // A MOBI6 reader ignores href entirely, so an internal link that still
    // has one is dead. Only the external link may keep it.
    let remaining: Vec<&str> = blob
        .match_indices("<a ")
        .filter_map(|(i, _)| {
            let tag_end = blob[i..].find('>').map(|e| i + e)?;
            let tag = &blob[i..tag_end];
            tag.contains("href=").then_some(tag)
        })
        .collect();
    assert_eq!(
        remaining,
        vec![r#"<a href="https://example.org/""#, "<a href=\"\""],
        "only the external link and the empty one should keep an href"
    );

    // Four cross-document fragment links, three same-document ones, one
    // whole-document link, one to another document's body id, and the two
    // the fixture makes unresolvable. The empty href is not among them.
    let links = kf7_links(&blob);
    assert_eq!(
        links.len(),
        11,
        "expected eleven rewritten links: {links:?}"
    );
}

#[test]
fn legacy_mobi_sends_a_document_link_to_the_start_of_that_document() {
    let parsed = build_footnote_fixture(true, "documentlinks");
    let kf7 = &parsed.kf7;
    let blob = String::from_utf8(extract_text_blob(&parsed, kf7)).unwrap();
    let links = kf7_links(&blob);

    let target = |label: &str| -> usize {
        links
            .iter()
            .find(|l| l.label == label)
            .unwrap_or_else(|| panic!("no link labelled {label:?}"))
            .target
            .unwrap_or_else(|| panic!("{label:?} did not resolve"))
    };

    // A fragment naming a document's `<body id>` is a link to the document.
    // The wrapper tags do not survive the merge, so there is no element to
    // point at, and killing the link loses a destination that is not in
    // doubt. It lands where the whole-document link lands.
    assert_eq!(
        target("CH2_TO_CH1_BODY"),
        target("CH2_TO_CH1_WHOLE"),
        "a link to ch1's body id should reach ch1"
    );

    // `href="#"` is the top of the document that wrote it, which is what
    // kindlegen does. Chapter two's own heading is what it must reach.
    let at = target("CH2_BARE_HASH");
    assert_eq!(element_text(&blob, at).trim(), "CH2_HEADING");
}

#[test]
fn legacy_mobi_filepos_targets_land_on_the_named_element() {
    let parsed = build_footnote_fixture(true, "targets");
    let kf7 = &parsed.kf7;
    let blob = String::from_utf8(extract_text_blob(&parsed, kf7)).unwrap();

    // Each link's target must contain the marker text named here. The two
    // `#local` links are the discriminating pair: both documents declare a
    // `local`, so a resolver with one global fragment table sends both to
    // chapter one's.
    let expected: &[(&str, &str)] = &[
        ("CH1_SAMEFILE_LINK", "CH1_LOCAL_TARGET"),
        ("CH2_SAMEFILE_LINK", "CH2_LOCAL_TARGET"),
        ("CH2_TO_CH1_WHOLE", "CH1_HEADING"),
    ];

    let links = kf7_links(&blob);
    for (label, marker) in expected {
        let hits: Vec<&Kf7Link> = links.iter().filter(|l| l.label == *label).collect();
        assert!(!hits.is_empty(), "no link labelled {label:?} in the blob");
        for link in hits {
            let at = link
                .target
                .unwrap_or_else(|| panic!("{label:?} did not resolve"));
            assert_eq!(
                &blob[at..at + 1],
                "<",
                "{label:?} points at byte {at}, which is not the start of an element"
            );
            // The marker has to be the text of the element the offset names,
            // not merely somewhere after it.
            let text = element_text(&blob, at);
            assert_eq!(
                text.trim(),
                *marker,
                "{label:?} points at {at}, whose element reads {text:?}"
            );
        }
    }

    // Footnotes are a round trip, and closing it is the strongest check
    // available: each chapter's marker points at its own note, and that
    // note's back-link points at the marker that sent the reader there.
    // Both chapters name their marker `ref-1` and both notes are reached by
    // a link labelled "[1]", so a resolver with one global fragment table
    // collapses all four onto chapter one and still produces live links.
    let markers: Vec<&Kf7Link> = links.iter().filter(|l| l.label == "[1]").collect();
    assert_eq!(markers.len(), 2, "expected two footnote markers");
    for (i, note) in [r#"<p id="n1""#, r#"<p id="n2""#].iter().enumerate() {
        let at = markers[i].target.expect("footnote marker did not resolve");
        assert!(
            blob[at..].starts_with(note),
            "footnote marker {i} reached {:?}, expected {note:?}",
            &blob[at..at + 60]
        );
    }
    for (label, marker) in [("NOTE_ONE_BACKLINK", 0), ("NOTE_TWO_BACKLINK", 1)] {
        let back = links
            .iter()
            .find(|l| l.label == label)
            .unwrap_or_else(|| panic!("no link labelled {label:?}"));
        assert_eq!(
            back.target,
            Some(markers[marker].tag_start),
            "{label:?} should point back at the marker in its own chapter"
        );
    }
}

#[test]
fn legacy_mobi_marks_a_link_it_cannot_resolve_as_dead() {
    let parsed = build_footnote_fixture(true, "dead");
    let kf7 = &parsed.kf7;
    let blob = String::from_utf8(extract_text_blob(&parsed, kf7)).unwrap();

    // A fragment no element declares and a document outside the spine.
    // Both get the same inert, same-width marker kindlegen writes, rather
    // than an offset that would jump somewhere arbitrary.
    let dead: Vec<String> = kf7_links(&blob)
        .into_iter()
        .filter(|l| l.target.is_none())
        .map(|l| l.label)
        .collect();
    assert_eq!(dead.len(), 2, "expected exactly two dead links: {dead:?}");
    assert!(dead.iter().any(|d| d == "CH1_DANGLING"), "{dead:?}");
    assert!(dead.iter().any(|d| d == "NOTES_MISSING_FILE"), "{dead:?}");
    assert_eq!(blob.matches("filepos=XXXXXXXXXX").count(), 2);
}

// ---------------------------------------------------------------------------
// MOBI6 / KF7: the guide
// ---------------------------------------------------------------------------

/// One `<reference .../>` in the head of a merged MOBI6 blob.
#[derive(Debug)]
struct GuideRef {
    title: String,
    type_: String,
    /// Byte offset the reference points at, or `None` while it still holds
    /// the ten-`X` placeholder kindlegen leaves for a reference it cannot
    /// resolve.
    target: Option<usize>,
}

/// Every guide reference in the blob, in stored order.
fn kf7_guide(blob: &str) -> Vec<GuideRef> {
    let Some(open) = blob.find("<guide>") else {
        return Vec::new();
    };
    let close = blob[open..]
        .find("</guide>")
        .map(|i| open + i)
        .unwrap_or(blob.len());
    let mut out = Vec::new();
    let mut from = open;
    while let Some(rel) = blob[from..close].find("<reference ") {
        let at = from + rel;
        let tag_end = blob[at..]
            .find("/>")
            .map(|i| at + i)
            .expect("unterminated reference");
        let tag = &blob[at..tag_end];
        let attr = |name: &str| -> String {
            let key = format!("{name}=\"");
            let start = tag
                .find(&key)
                .unwrap_or_else(|| panic!("{tag:?} has no {name}"))
                + key.len();
            let rest = &tag[start..];
            rest[..rest.find('"').expect("unterminated attribute")].to_string()
        };
        let value =
            &tag[tag.find("filepos=").expect("reference without filepos") + "filepos=".len()..];
        out.push(GuideRef {
            title: attr("title"),
            type_: attr("type"),
            target: value[..10].parse::<usize>().ok(),
        });
        from = tag_end;
    }
    out
}

/// Build `tests/fixtures/<dir>/content.opf` as a legacy dual-format `.mobi`
/// and return the parsed file with its KF7 text blob as a string.
fn build_guide_fixture(dir: &str, slot: &str) -> (ParsedMobi, String) {
    let opf = fixture_dir(dir).join("content.opf");
    let tmp = std::env::temp_dir().join("kindling_links").join(slot);
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let out = tmp.join("out.mobi");

    let run = Command::new(kindling_bin())
        .arg("build")
        .arg(&opf)
        .arg("-o")
        .arg(&out)
        .arg("--no-validate")
        .arg("--legacy-mobi")
        .output()
        .expect("failed to spawn kindling-cli");
    assert!(
        run.status.success(),
        "build {} failed: {:?}\n--stderr--\n{}",
        opf.display(),
        run.status.code(),
        String::from_utf8_lossy(&run.stderr)
    );
    let raw = fs::read(&out).unwrap_or_else(|e| panic!("read {}: {e}", out.display()));
    let parsed = parse_mobi_file(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", out.display()));
    let blob =
        String::from_utf8(extract_text_blob(&parsed, &parsed.kf7)).expect("KF7 blob is UTF-8");
    (parsed, blob)
}

#[test]
fn legacy_mobi_writes_the_opf_guide_with_resolved_filepos_targets() {
    let (_parsed, blob) = build_guide_fixture("guide_items", "guide_items");

    // kindlegen's MOBI6 head carries the guide as its first child, and a
    // MOBI6 reader builds the guide menu from it. Before this the book path
    // wrote no guide at all, so "Go To" was empty in a legacy `.mobi`.
    assert!(
        blob.starts_with("<html><head><guide>"),
        "the guide must be the head's first child: {:?}",
        &blob[..60]
    );

    let refs = kf7_guide(&blob);
    let items: Vec<(&str, &str)> = refs
        .iter()
        .map(|r| (r.title.as_str(), r.type_.as_str()))
        .collect();
    assert_eq!(
        items,
        vec![
            ("Table of Contents", "toc"),
            ("First Chapter", "text"),
            ("Deep Anchor", "text"),
            // The OPF spells this title `Preface &amp; Notes`; the head
            // carries exactly one level of escaping, so what the reader
            // shows is `Preface & Notes`.
            ("Preface &amp; Notes", "faq"),
        ],
        "every OPF guide item, in OPF order, with its own title and type"
    );

    // An entity in the title is unescaped when the package is read and
    // escaped once on the way into the head. `&amp;amp;` is what a title
    // escaped twice shows the reader instead of `&`.
    assert!(
        blob.contains(r#"title="Preface &amp; Notes""#),
        "the title must be escaped exactly once"
    );
    assert!(
        !blob.contains("&amp;amp;"),
        "a title must not be escaped twice"
    );

    // The NCX is not a content document, so there is no byte to jump to.
    // kindlegen leaves the reference's ten X's in place, and so does this.
    assert_eq!(refs[0].target, None, "the NCX reference cannot resolve");

    // Every other reference lands where a link to the same place lands: the
    // document itself for a bare href, and the element carrying the fragment
    // for `#anchor` — not the start of the document that holds it.
    let first = refs[1].target.expect("doc1.html must resolve");
    assert_eq!(element_text(&blob, first), "First Chapter");
    let anchor = refs[2].target.expect("doc2.html#anchor must resolve");
    assert!(
        blob[anchor..].starts_with(r#"<h2 id="anchor">"#),
        "the fragment must land on its own element: {:?}",
        &blob[anchor..anchor + 30]
    );
    assert_eq!(element_text(&blob, anchor), "Deep Anchor");
    let second = refs[3].target.expect("doc2.html must resolve");
    assert_eq!(element_text(&blob, second), "Second Chapter");
    assert!(
        second < anchor,
        "the document reference must land on the document's start ({second}), \
         before the anchor inside it ({anchor})"
    );
}

#[test]
fn legacy_mobi_writes_an_empty_guide_when_the_opf_has_none() {
    let (_parsed, blob) = build_guide_fixture("guide_no_guide", "guide_none");

    // kindlegen writes `<guide></guide>` for a book whose package declares no
    // guide, so its absence here would be a difference from the reference
    // build rather than a correctness win.
    assert!(
        blob.starts_with("<html><head><guide></guide>"),
        "an empty guide still belongs in the head: {:?}",
        &blob[..60]
    );
    assert!(kf7_guide(&blob).is_empty());
    assert_eq!(blob.matches("<reference").count(), 0);
}

// ---------------------------------------------------------------------------
// KF8: kindle:pos
// ---------------------------------------------------------------------------

/// Byte offset just past the `<body ...>` tag in a reconstructed part —
/// where that part's fragment content begins, which is what a
/// `kindle:pos` offset counts from.
fn body_content_start(part: &str) -> usize {
    let open = part.find("<body").expect("reconstructed part has a body");
    part[open..].find('>').expect("unterminated body tag") + open + 1
}

/// Resolve a `kindle:pos:fid:FFFF:off:OOOOOOOOOO` target to a byte in a
/// reconstructed document, the way a reader does: the fragment id names a
/// FRAG row, which says which spine file the fragment belongs to and where
/// its bytes start inside that file's payload.
///
/// The id is NOT the spine file number. A payload longer than one chunk is
/// split into several fragments, so a late chapter or a deep anchor names a
/// later chunk of the same file.
fn resolve_pos(
    frags: &[(usize, usize, usize)],
    parts: &[String],
    fid: usize,
    off: usize,
) -> (usize, usize) {
    let (file, chunk_start, chunk_len) = frags.get(fid).copied().unwrap_or_else(|| {
        panic!(
            "fragment {fid} is not in the FRAG index ({} rows)",
            frags.len()
        )
    });
    assert!(
        off < chunk_len,
        "offset {off} is outside fragment {fid} of document {file} ({chunk_len} bytes)"
    );
    (file, body_content_start(&parts[file]) + chunk_start + off)
}

#[test]
fn kf8_resolves_fragment_links_to_a_real_offset() {
    let parsed = build_footnote_fixture(false, "kf8_offsets");
    let frags = kf8_fragment_spans(&parsed).expect("KF8 fragment index");
    let parts = reconstruct_parts_from_mobi(&parsed).expect("reconstruct KF8 parts");
    let parts: Vec<String> = parts
        .into_iter()
        .map(|p| String::from_utf8(p).expect("KF8 part is UTF-8"))
        .collect();

    // A reader resolves `kindle:pos:fid:F:off:O` by finding fragment F in
    // the FRAG index, which names the document it belongs to and where its
    // bytes start, then walking O bytes into it. `resolve_pos` is that
    // arithmetic.
    // The two `#local` links are the discriminating pair here, as in the
    // MOBI6 test: both documents declare a `local`.
    let expected: &[(&str, &str)] = &[
        ("CH1_SAMEFILE_LINK", "CH1_LOCAL_TARGET"),
        ("CH2_SAMEFILE_LINK", "CH2_LOCAL_TARGET"),
    ];
    // Each note's back-link must reach the chapter that cites it, which the
    // fragment id alone settles.
    let backlinks: &[(&str, usize)] = &[("NOTE_ONE_BACKLINK", 0), ("NOTE_TWO_BACKLINK", 1)];

    let mut seen = 0usize;
    let mut backlinks_seen = 0usize;
    let mut note_targets: Vec<(usize, usize)> = Vec::new();
    for part in &parts {
        let mut from = 0usize;
        while let Some(rel) = part[from..].find("kindle:pos:fid:") {
            let at = from + rel;
            let fid = decode_base32(&part[at + 15..at + 19]);
            let off = decode_base32(&part[at + 24..at + 34]);
            let tag_start = part[..at].rfind('<').unwrap();
            let label = link_label(part, tag_start);

            let (file, pos) = resolve_pos(&frags, &parts, fid, off);
            let target = &parts[file];
            assert!(
                pos < target.len(),
                "{label:?} resolves past the end of document {file}"
            );

            if let Some((_, marker)) = expected.iter().find(|(l, _)| *l == label) {
                assert_eq!(
                    &target[pos..pos + 1],
                    "<",
                    "{label:?} points at byte {pos} of document {fid}, \
                     which is not the start of an element"
                );
                let text = element_text(target, pos);
                assert_eq!(
                    text.trim(),
                    *marker,
                    "{label:?} resolved to {pos} in document {fid}, \
                     whose element reads {text:?}"
                );
                seen += 1;
            }
            if let Some((_, chapter)) = backlinks.iter().find(|(l, _)| *l == label) {
                assert_eq!(
                    file, *chapter,
                    "{label:?} should land in document {chapter}, not {file}"
                );
                assert!(
                    target[pos..].starts_with("<a "),
                    "{label:?} should reach the marker anchor, got {:?}",
                    &target[pos..(pos + 60).min(target.len())]
                );
                backlinks_seen += 1;
            }
            if label == "[1]" {
                note_targets.push((file, pos));
            }
            from = at + 34;
        }
    }
    assert_eq!(seen, expected.len(), "not every expected link was found");
    assert_eq!(backlinks_seen, backlinks.len(), "a back-link was missing");

    // Same discriminator as the MOBI6 test: the two footnote markers share
    // a label and a fragment name but must reach different notes.
    assert_eq!(note_targets.len(), 2, "expected two footnote markers");
    for (i, expect) in [r#"<p id="n1""#, r#"<p id="n2""#].iter().enumerate() {
        let (file, pos) = note_targets[i];
        assert!(
            parts[file][pos..].starts_with(expect),
            "footnote marker {i} reached {:?}, expected {expect:?}",
            &parts[file][pos..pos + 60]
        );
    }
}

#[test]
fn kf8_leaves_no_bare_fragment_links_behind() {
    let parsed = build_footnote_fixture(false, "kf8_bare");
    let kf8 = parsed.kf8_or_kf7();
    let blob = String::from_utf8(extract_text_blob(&parsed, kf8)).unwrap();

    // A KF8 reader cannot follow `href="#local"`: the document it was
    // written in no longer exists as a separate file.
    assert!(
        !blob.contains(r##"href="#"##),
        "a same-document fragment link survived into the KF8 text"
    );
    // The external link is the one href that should still be an href.
    assert!(blob.contains(r#"href="https://example.org/""#));
    // A whole-document link is offset zero, not a dead link.
    assert!(blob.contains("kindle:pos:fid:0000:off:0000000000"));
}

// ---------------------------------------------------------------------------
// Fragment chunking: a payload larger than one fragment
// ---------------------------------------------------------------------------
//
// kindlegen writes one FRAG row per skeleton only while the payload is small;
// past ~8 KB it splits the payload into chunks and writes a row per chunk,
// each one claiming a distinct span of the same skeleton. A jump target is
// then addressed as `(chunk, offset within that chunk)`, so the fragment id
// is no longer the spine file number. These tests pin both halves: the rows
// tile the payload, and an anchor in a late chunk is addressed by that chunk
// and reaches the element the source named.

const LONG_CHAPTER_PARAGRAPHS: usize = 4000;
const LONG_CHAPTER_HEADING_EVERY: usize = 250;
/// kindling's fragment chunk size (kindling::kf8::FRAG_CHUNK_BYTES): the
/// observed behavior this test pins, duplicated here on purpose so a change to
/// the constant has to change the test too.
const FRAG_CHUNK_BYTES: usize = 8192;

/// Build a one-spine-file book whose text is several fragment chunks long.
/// Every `LONG_CHAPTER_HEADING_EVERY` paragraphs a heading gets both a nav
/// entry and a link from the top of the document, so the same anchors are
/// addressed by the TOC and by a `kindle:pos` link.
fn build_long_chapter(slot: &str) -> ParsedMobi {
    let tmp = std::env::temp_dir().join("kindling_links").join(slot);
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let opf = tmp.join("content.opf");
    let out = tmp.join("long.azw3");

    let mut links = String::new();
    let mut body = String::from("<p>Chapter one.</p>");
    let mut points = String::new();
    let mut headings = 0usize;
    for i in 0..LONG_CHAPTER_PARAGRAPHS {
        if i % LONG_CHAPTER_HEADING_EVERY == 0 {
            let id = format!("h{headings}");
            body.push_str(&format!(r#"<h1 id="{id}">Heading {headings}</h1>"#));
            points.push_str(&format!(
                r#"<navPoint id="n{headings}" playOrder="{}"><navLabel><text>Heading {headings}</text></navLabel><content src="book.xhtml#{id}"/></navPoint>"#,
                headings + 1
            ));
            if headings > 0 {
                links.push_str(&format!(r##"<a href="#{id}">to heading {headings}</a> "##));
            }
            headings += 1;
        }
        body.push_str(&format!(
            "<p id=\"p{i}\">Paragraph {i} filler filler filler filler filler.</p>"
        ));
    }
    fs::write(
        tmp.join("book.xhtml"),
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><html xmlns="http://www.w3.org/1999/xhtml"><head><title>Long</title></head><body><p>{links}</p>{body}</body></html>"#
        ),
    )
    .unwrap();
    fs::write(
        tmp.join("toc.ncx"),
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1"><head><meta name="dtb:uid" content="long"/></head><docTitle><text>Long</text></docTitle><navMap>{points}</navMap></ncx>"#
        ),
    )
    .unwrap();
    fs::write(
        &opf,
        r#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="uid">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>Long</dc:title><dc:language>en</dc:language><dc:identifier id="uid">long</dc:identifier></metadata>
<manifest><item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/><item id="c" href="book.xhtml" media-type="application/xhtml+xml"/></manifest>
<spine toc="ncx"><itemref idref="c"/></spine></package>"#,
    )
    .unwrap();

    let run = Command::new(kindling_bin())
        .args([
            "build",
            opf.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--no-validate",
        ])
        .output()
        .expect("failed to spawn kindling-cli");
    assert!(
        run.status.success(),
        "build failed: {:?}\n--stderr--\n{}",
        run.status.code(),
        String::from_utf8_lossy(&run.stderr)
    );
    let raw = fs::read(&out).unwrap_or_else(|e| panic!("read {}: {e}", out.display()));
    parse_mobi_file(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", out.display()))
}

/// The NCX index entries of a KF8 file as `(flow offset, fid, offset in
/// fragment)`, in entry order.
fn kf8_ncx_targets(parsed: &ParsedMobi) -> Vec<(usize, usize, usize)> {
    let kf8 = parsed.kf8_or_kf7();
    let raw = kf8.header.ncx_index;
    assert_ne!(raw, 0xFFFFFFFF, "the book has no KF8 NCX index");
    let ncx = parse_indx(parsed, kf8.record_idx + raw as usize).expect("parse the NCX index");
    ncx.entries
        .iter()
        .map(|e| {
            (
                e.tag_value(1, 0).expect("NCX entry tag 1 (flow offset)") as usize,
                e.tag_value(6, 0)
                    .expect("NCX entry tag 6 idx 0 (fragment id)") as usize,
                e.tag_value(6, 1)
                    .expect("NCX entry tag 6 idx 1 (offset in fragment)") as usize,
            )
        })
        .collect()
}

#[test]
fn a_long_chapter_is_split_into_fragments_that_tile_its_payload() {
    let parsed = build_long_chapter("kf8_chunks");
    let frags = kf8_fragment_spans(&parsed).expect("KF8 fragment index");
    assert!(
        frags.len() > 3,
        "the fixture should need several chunks, got {}",
        frags.len()
    );
    let parts: Vec<String> = reconstruct_parts_from_mobi(&parsed)
        .expect("reconstruct KF8 parts")
        .into_iter()
        .map(|p| String::from_utf8(p).expect("KF8 part is UTF-8"))
        .collect();
    let part = &parts[0];
    let base = body_content_start(part);

    let mut next_start = 0usize;
    for (id, (file, start, len)) in frags.iter().enumerate() {
        assert_eq!(*file, 0, "fragment {id} should belong to the only document");
        assert_eq!(
            *start, next_start,
            "fragment {id} starts at {start}, so it would leave a gap or overlap"
        );
        assert!(*len > 0, "fragment {id} claims no bytes");
        assert!(
            part.is_char_boundary(base + next_start),
            "fragment {id} begins inside a character at {next_start}"
        );
        if id + 1 < frags.len() {
            // A chunk starts at an element tag, never at a fixed width: the
            // reader parses one fragment at a time, so a fragment that opens
            // on the tail of a tag (`p aid="2S">`) is read as text.
            assert!(
                *len >= FRAG_CHUNK_BYTES,
                "fragment {id} is {len} bytes, under one chunk"
            );
            let at = base + next_start;
            let from = at.saturating_sub(12);
            let to = (at + 12).min(part.len());
            assert_eq!(
                part.as_bytes()[at],
                b'<',
                "fragment {id} begins at {next_start}, which is not an element start: {:?}",
                &part[from..to]
            );
        }
        next_start += len;
    }
    assert_eq!(
        Some(base + next_start),
        part.find("</body>"),
        "the chunks should cover the document's body content exactly"
    );

    // The skeleton index must promise the reader exactly the chunks that
    // follow: a wrong count makes it attach another skeleton's payload.
    let kf8 = parsed.kf8_or_kf7();
    let skel_raw = kf8.header.skeleton_index;
    assert_ne!(skel_raw, 0xFFFFFFFF, "the book has no KF8 skeleton index");
    let skel = parse_indx(&parsed, kf8.record_idx + skel_raw as usize).expect("parse SKEL");
    assert_eq!(skel.entries.len(), 1, "one spine file, one skeleton");
    let chunk_count = skel.entries[0]
        .tag_value(1, 0)
        .expect("SKEL entry tag 1 (chunk count)") as usize;
    assert_eq!(
        chunk_count,
        frags.len(),
        "SKEL claims {chunk_count} chunks, the FRAG index has {}",
        frags.len()
    );
}

#[test]
fn a_jump_target_in_a_late_chunk_is_addressed_by_that_chunk() {
    let parsed = build_long_chapter("kf8_chunk_targets");
    let frags = kf8_fragment_spans(&parsed).expect("KF8 fragment index");
    let parts: Vec<String> = reconstruct_parts_from_mobi(&parsed)
        .expect("reconstruct KF8 parts")
        .into_iter()
        .map(|p| String::from_utf8(p).expect("KF8 part is UTF-8"))
        .collect();
    let part = &parts[0];
    let base = body_content_start(part);

    // The table of contents. Tag 6 must name the same byte as tag 1 does:
    // the flow offset a reader uses for the reading position and the
    // (chunk, offset) pair a "Go To" jump uses are two views of one place.
    let targets = kf8_ncx_targets(&parsed);
    assert!(targets.len() > 3, "expected several nav entries");
    let mut late_chunks = 0usize;
    for (flow_offset, fid, off) in &targets {
        let (file, pos) = resolve_pos(&frags, &parts, *fid, *off);
        assert_eq!(file, 0, "the fixture has one document");
        if *flow_offset == 0 {
            // The base node keeps its span at the skeleton start so the
            // nodes tile the whole book (issue #15), and jumps to this
            // document's first anchor.
            assert!(
                part[pos..].starts_with("<h1 id=\"h0\""),
                "the base node should jump to the first heading, got {:?}",
                &part[pos..(pos + 30).min(part.len())]
            );
        } else {
            assert_eq!(
                pos, *flow_offset,
                "nav target (chunk {fid}, offset {off}) lands at part byte {pos}, \
                 but the entry's flow offset says {flow_offset}"
            );
        }
        assert!(
            part[pos..].starts_with("<h1 id=\"h"),
            "nav target {pos} is not a heading start: {:?}",
            &part[pos..(pos + 30).min(part.len())]
        );
        if *fid > 0 {
            late_chunks += 1;
        }
    }
    assert!(
        late_chunks > 0,
        "no nav target needed a later chunk, so the fixture proves nothing"
    );

    // And the links in the text, which take the same route out of the writer.
    let mut checked = 0usize;
    let mut from = 0usize;
    while let Some(rel) = part[from..].find("kindle:pos:fid:") {
        let at = from + rel;
        let fid = decode_base32(&part[at + 15..at + 19]);
        let off = decode_base32(&part[at + 24..at + 34]);
        let tag_start = part[..at].rfind('<').unwrap();
        let label = link_label(part, tag_start);
        if let Some(n) = label.trim().strip_prefix("to heading ") {
            let (file, pos) = resolve_pos(&frags, &parts, fid, off);
            assert_eq!(file, 0, "the link should stay in the document");
            let expected = format!("<h1 id=\"h{n}\"");
            assert!(
                part[pos..].starts_with(&expected),
                "{label:?} (chunk {fid}, offset {off}) reached {:?}, \
                 expected {expected:?}",
                &part[pos..(pos + 30).min(part.len())]
            );
            checked += 1;
        }
        from = at + 34;
    }
    assert!(checked > 0, "no fixture link was checked");
    assert!(
        part[base..].len() > FRAG_CHUNK_BYTES,
        "the fixture is not longer than one chunk"
    );
}

// ---------------------------------------------------------------------------
// Dictionary cross-references (issue #54)
// ---------------------------------------------------------------------------

/// Build the dictionary cross-reference fixture as a KF8 `.azw3` and parse it.
fn build_dict_xrefs(slot: &str) -> ParsedMobi {
    let opf = fixture_dir("dict_xrefs").join("dict_xrefs.opf");
    // Its own directory per test: these run on parallel threads, and a
    // shared output path means one test deletes the file another is reading.
    let tmp = std::env::temp_dir().join("kindling_links").join(slot);
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let out = tmp.join("out.mobi");
    let run = Command::new(kindling_bin())
        .arg("build")
        .arg(&opf)
        .arg("-o")
        .arg(&out)
        .arg("--no-validate")
        .arg("--no-compress")
        .output()
        .expect("failed to spawn kindling-cli");
    assert!(
        run.status.success(),
        "build failed: {:?}\n--stderr--\n{}",
        run.status.code(),
        String::from_utf8_lossy(&run.stderr)
    );
    let raw = fs::read(&out).unwrap_or_else(|e| panic!("read {}: {e}", out.display()));
    parse_mobi_file(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", out.display()))
}

fn dict_blob(slot: &str) -> String {
    let parsed = build_dict_xrefs(slot);
    let kf7 = &parsed.kf7;
    String::from_utf8(extract_text_blob(&parsed, kf7)).expect("blob is UTF-8")
}

/// A cross-reference names a headword, and the anchor that headword was
/// written on does not survive: reader.dict puts `id="hw_<headword>"` on the
/// `<idx:entry>` element and the MOBI strip removes that element. The link
/// has to reach the entry anyway.
#[test]
fn a_dictionary_cross_reference_reaches_the_entry_it_names() {
    let blob = dict_blob("xref_entry");
    let links = kf7_links(&blob);

    for (label, expect) in [
        ("zeta", "<b>zeta</b>"),
        ("beta", "<b>beta</b>"),
        ("alpha", "<b>alpha</b>"),
    ] {
        let link = links
            .iter()
            .find(|l| l.label == label)
            .unwrap_or_else(|| panic!("no link labelled {label:?} in:\n{blob}"));
        let at = link
            .target
            .unwrap_or_else(|| panic!("{label} was left unresolved"));
        assert!(
            blob[at..].starts_with(expect),
            "{label} landed at {at} on {:?}, not on {expect}",
            &blob[at..(at + 40).min(blob.len())]
        );
    }
}

/// Both source files define `<a id="dup">`. A resolver with one book-wide
/// fragment table sends both `#dup` links to whichever it saw first, which
/// is a live link to the wrong definition. kindlegen resolves these per
/// file and so must kindling.
#[test]
fn a_bare_fragment_stays_in_the_file_that_wrote_it() {
    let blob = dict_blob("xref_perfile");
    let links = kf7_links(&blob);

    for (label, expect) in [
        ("TO_DUP_ONE", "DUPANCHOR_ONE"),
        ("TO_DUP_TWO", "DUPANCHOR_TWO"),
    ] {
        let link = links
            .iter()
            .find(|l| l.label == label)
            .unwrap_or_else(|| panic!("no link labelled {label:?} in:\n{blob}"));
        let at = link
            .target
            .unwrap_or_else(|| panic!("{label} was left unresolved"));
        assert_eq!(
            element_text(&blob, at),
            expect,
            "{label} landed at {at} on the wrong file's anchor"
        );
    }
}

/// A fragment naming a headword the dictionary does not have stays inert,
/// and keeps its width so nothing after it moves.
#[test]
fn a_cross_reference_to_a_missing_headword_stays_dead() {
    let blob = dict_blob("xref_dead");
    let dead = kf7_links(&blob)
        .into_iter()
        .find(|l| l.label == "DEAD")
        .expect("the fixture's dead link");
    assert!(dead.target.is_none(), "a missing headword must not resolve");
    assert!(
        blob.contains(&format!("filepos={}", "X".repeat(10))),
        "an unresolved link keeps the same-width inert marker"
    );
}

/// An anchor can be both a link and a target. kindlegen decides that its id
/// stays while the source `href` is still there; the dictionary builder then
/// replaces that `href` with `filepos`, so the final id strip has to treat the
/// resolved `filepos` as the same evidence. Without this, the source id is
/// dropped only because resolution happened first.
#[test]
fn a_link_anchor_keeps_its_source_id_after_href_becomes_filepos() {
    let blob = dict_blob("xref_id_href");
    let link = kf7_links(&blob)
        .into_iter()
        .find(|link| link.label == "zeta")
        .expect("the fixture's cross-file link");
    let tag_end = blob[link.tag_start..]
        .find('>')
        .map(|end| link.tag_start + end)
        .expect("link tag has no close");
    let tag = &blob[link.tag_start..tag_end];

    assert!(
        tag.contains("id=\"ref-zeta\""),
        "kindlegen keeps an id on an anchor whose href becomes filepos; got {tag:?}"
    );
    assert!(tag.contains("filepos="), "link was not resolved: {tag:?}");
}

/// The placeholder is still ten `X`s when a link has no destination. It is
/// the same shape the final strip sees for a resolved link, and kindlegen
/// keeps the source id in both cases.
#[test]
fn an_unresolved_link_keeps_its_source_id() {
    let blob = dict_blob("xref_unresolved_id");
    assert!(
        blob.contains("<a id=\"ref-dead\"") && blob.contains("filepos=XXXXXXXXXX"),
        "unresolved link lost its id or placeholder:\n{blob}"
    );
}

/// A literal `filepos` in the source is not evidence of an href. kindlegen
/// drops the id and leaves the attribute; treating the attribute as href
/// evidence would keep an id kindlegen does not.
#[test]
fn a_literal_filepos_does_not_keep_a_source_id() {
    let blob = dict_blob("xref_literal_filepos");
    assert!(
        !blob.contains("id=\"ref-literal\""),
        "a source filepos must not keep an id:\n{blob}"
    );
    assert!(
        blob.contains("filepos=\"0000000001\""),
        "the literal filepos should still ship:\n{blob}"
    );
}

/// Every internal link is rewritten: a MOBI6 reader ignores href entirely,
/// so one left behind is dead however well-formed it looks.
#[test]
fn no_dictionary_cross_reference_keeps_its_href() {
    let blob = dict_blob("xref_href");
    assert!(
        !blob.contains("href="),
        "an href survived into the dictionary blob:\n{blob}"
    );
}

/// Build the cover-page fixture as a KF8 `.azw3` and parse it.
fn build_cover_fixture() -> ParsedMobi {
    let opf = fixture_dir("cover_page_links").join("cover_page_links.opf");
    let tmp = std::env::temp_dir()
        .join("kindling_links")
        .join("coverpage");
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();
    let out = tmp.join("out.azw3");
    let run = Command::new(kindling_bin())
        .arg("build")
        .arg(&opf)
        .arg("-o")
        .arg(&out)
        .arg("--no-validate")
        .output()
        .expect("failed to spawn kindling-cli");
    assert!(
        run.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let raw = fs::read(&out).unwrap();
    parse_mobi_file(&raw).unwrap()
}

#[test]
fn kf8_sends_a_link_to_the_dropped_cover_page_to_the_start_of_the_book() {
    // The KF8 half drops a bare in-spine cover page, because the metadata
    // cover renders full-page. A table of contents that lists the cover then
    // points at a document the file does not contain. The destination is not
    // in doubt, so the link goes to the start of the book rather than being
    // written off as broken, which is what kindlegen does with it too.
    let parsed = build_cover_fixture();
    let kf8 = parsed.kf8_or_kf7();
    let blob = String::from_utf8(extract_text_blob(&parsed, kf8)).unwrap();

    assert!(
        !blob.contains(&"X".repeat(34)),
        "a link was written off as broken"
    );
    assert!(
        blob.contains(r#"<a href="kindle:pos:fid:0000:off:0000000000""#),
        "the cover link should reach the first document the file has"
    );

    // The control has to keep working: a link to a real chapter still lands
    // on the element it names, not at the start of the book.
    let parts: Vec<String> = reconstruct_parts_from_mobi(&parsed)
        .expect("reconstruct")
        .into_iter()
        .map(|p| String::from_utf8(p).unwrap())
        .collect();
    let at = blob.find("kindle:pos:fid:0001:off:").expect("control link");
    let off = decode_base32(&blob[at + 24..at + 34]);
    let target = &parts[1];
    let pos = body_content_start(target) + off;
    assert_eq!(element_text(target, pos).trim(), "CHAPTER_MARK");
}
