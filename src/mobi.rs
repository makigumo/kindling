/// MOBI file writer for dictionaries and books.
///
/// Builds a valid MOBI file from OPF source files, including:
/// - PalmDB header
/// - PalmDOC header + MOBI header + EXTH header (record 0)
/// - Compressed text content records
/// - INDX records with dictionary index (dictionaries only)
/// - FLIS, FCIS, EOF records
use std::collections::HashSet;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;

use crate::exth;
use crate::extracted::ExtractedEpub;
use crate::html_check;
use crate::indx::{self, LookupTerm};
use crate::links;
use crate::opf::{self, DictionaryEntry, OPFData};
use crate::palmdoc;

const RECORD_SIZE: usize = 4096;
const MOBI_HEADER_LENGTH: usize = 264;

/// Build a MOBI file from an OPF source.
///
/// Automatically detects whether the input is a dictionary (contains idx:entry tags)
/// or a regular book, and adjusts the output accordingly.
///
/// This is the legacy path-based entry point that parses the OPF itself.
/// Callers that have already built an [`ExtractedEpub`] (e.g. the CLI's
/// pre-flight validator) should prefer [`build_mobi_from_extracted`] to
/// avoid re-parsing the OPF.
#[allow(clippy::too_many_arguments)]
pub fn build_mobi(
    opf_path: &Path,
    output_path: &Path,
    no_compress: bool,
    headwords_only: bool,
    srcs_data: Option<&[u8]>,
    include_cmet: bool,
    no_hd_images: bool,
    creator_tag: bool,
    kf8_only: bool,
    doc_type: Option<&str>,
    kindle_limits: bool,
    self_check: bool,
    kindlegen_parity: bool,
    strict_accents: bool,
    fold_accents: bool,
    force_user_fonts: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let extracted = ExtractedEpub::from_opf_path(opf_path)?;
    build_mobi_from_extracted(
        &extracted,
        output_path,
        no_compress,
        headwords_only,
        srcs_data,
        include_cmet,
        no_hd_images,
        creator_tag,
        kf8_only,
        doc_type,
        kindle_limits,
        self_check,
        kindlegen_parity,
        strict_accents,
        fold_accents,
        force_user_fonts,
    )
}

/// Build a MOBI file from an already-parsed [`ExtractedEpub`].
///
/// Identical behavior to [`build_mobi`], but takes the parsed OPF via
/// `extracted` so callers that have already built an `ExtractedEpub`
/// (typically for pre-flight validation) do not pay for a second parse
/// of the OPF.
#[allow(clippy::too_many_arguments)]
pub fn build_mobi_from_extracted(
    extracted: &ExtractedEpub,
    output_path: &Path,
    no_compress: bool,
    headwords_only: bool,
    srcs_data: Option<&[u8]>,
    include_cmet: bool,
    no_hd_images: bool,
    creator_tag: bool,
    kf8_only: bool,
    doc_type: Option<&str>,
    kindle_limits: bool,
    self_check: bool,
    kindlegen_parity: bool,
    strict_accents: bool,
    fold_accents: bool,
    force_user_fonts: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    build_mobi_from_extracted_with_fonts(
        extracted,
        output_path,
        no_compress,
        headwords_only,
        srcs_data,
        include_cmet,
        no_hd_images,
        creator_tag,
        kf8_only,
        doc_type,
        kindle_limits,
        self_check,
        kindlegen_parity,
        strict_accents,
        fold_accents,
        force_user_fonts,
        None,
    )
}

/// Build from a parsed EPUB with optional caller-supplied fonts. Injection
/// applies to reflowable books and their KF8 output only. It conflicts with
/// `force_user_fonts`; source OPF, HTML, CSS, and font files are never edited.
#[allow(clippy::too_many_arguments)]
pub fn build_mobi_from_extracted_with_fonts(
    extracted: &ExtractedEpub,
    output_path: &Path,
    no_compress: bool,
    headwords_only: bool,
    srcs_data: Option<&[u8]>,
    include_cmet: bool,
    no_hd_images: bool,
    creator_tag: bool,
    kf8_only: bool,
    doc_type: Option<&str>,
    kindle_limits: bool,
    self_check: bool,
    kindlegen_parity: bool,
    strict_accents: bool,
    fold_accents: bool,
    force_user_fonts: bool,
    injection: Option<&crate::font_injection::FontInjection>,
) -> Result<(), Box<dyn std::error::Error>> {
    if injection.is_some() && force_user_fonts {
        return Err("font injection conflicts with --force-user-fonts".into());
    }
    let opf = &extracted.opf;

    // Detect dictionary vs book by checking HTML content for idx:entry tags
    let is_dictionary = detect_dictionary(opf);

    if injection.is_some()
        && (is_dictionary
            || opf.is_fixed_layout
            || matches!(
                extracted.profile,
                crate::profile::Profile::Comic | crate::profile::Profile::Dict
            ))
    {
        return Err("--embed-font supports reflowable books only; dictionaries and fixed-layout books are unsupported".into());
    }

    if is_dictionary {
        if kf8_only {
            return Err(
                "KF8-only output is not supported for dictionaries (dictionaries use MOBI7 format)"
                    .into(),
            );
        }
        eprintln!("Detected dictionary content");
        // kindlegen_parity is a no-op for dictionaries (MOBI7 / KF7 path).
        let _ = kindlegen_parity;
        build_dictionary_mobi(
            opf,
            output_path,
            no_compress,
            headwords_only,
            srcs_data,
            include_cmet,
            creator_tag,
            kindle_limits,
            self_check,
            strict_accents,
            fold_accents,
        )
    } else {
        if kf8_only {
            eprintln!("Detected book content, building KF8-only (.azw3)");
        } else {
            eprintln!("Detected book content (no idx:entry tags found)");
        }
        // strict_accents only affects the dictionary orth INDX; books have no INDX.
        let _ = strict_accents;
        build_book_mobi(
            opf,
            output_path,
            no_compress,
            srcs_data,
            include_cmet,
            !no_hd_images,
            creator_tag,
            kf8_only,
            doc_type,
            kindle_limits,
            self_check,
            kindlegen_parity,
            force_user_fonts,
            injection,
        )
    }
}

/// Decide whether this build is a dictionary.
///
/// kindlegen keys this off the OPF's `<x-metadata>` dictionary fields, not off
/// `idx:entry` markup in the content: an OPF that carries index markup but no
/// dictionary metadata is built as an ordinary book (kindlegen only warns that
/// the index is unsupported). Reading the same signal here also keeps this
/// decision in step with the CLI's up-front `detect_is_dictionary`, which picks
/// KF8-only output from the OPF before any content is scanned. When the two
/// disagreed, an OPF with unwrapped `DictionaryInLanguage` parsed as a book up
/// front but as a dictionary here, and the build aborted with a KF8-only error
/// instead of producing the plain book kindlegen produces.
fn detect_dictionary(opf: &OPFData) -> bool {
    opf.is_dictionary()
}

/// Kindle publishing limit: maximum size per HTML chunk (30 MB).
const KINDLE_HTML_SIZE_LIMIT: usize = 30 * 1024 * 1024;

/// Kindle publishing limit: maximum number of HTML files.
const KINDLE_HTML_FILE_LIMIT: usize = 300;

/// Build a dictionary MOBI file (existing behavior).
#[allow(clippy::too_many_arguments)]
fn build_dictionary_mobi(
    opf: &OPFData,
    output_path: &Path,
    no_compress: bool,
    headwords_only: bool,
    srcs_data: Option<&[u8]>,
    include_cmet: bool,
    creator_tag: bool,
    kindle_limits: bool,
    self_check: bool,
    strict_accents: bool,
    fold_accents: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // A dictionary is KF7-only, so its logical TOC needs the four-tag KF7
    // NCX form rather than the KF8 book index. Keep the parsed points through
    // assembly: that assembler moves every non-entry spine file ahead of the
    // entries, so source-file offsets are not usable in the finished stream.
    let dictionary_nav_points = crate::nav::parse_nav_points(opf);

    // Parse all dictionary entries from HTML content
    let mut all_entries: Vec<DictionaryEntry> = Vec::new();
    // Which spine file each entry came from. A cross-reference written as a
    // bare `#frag` means the fragment in its OWN file, so the merged blob
    // cannot resolve links without remembering where each entry started out
    // (issue #54). Kept beside the entries rather than inside
    // DictionaryEntry, which several other builders also construct.
    let mut entry_files: Vec<usize> = Vec::new();
    // The text between entries, which used to be discarded (issue #42). One
    // run per entry, holding what came immediately before it, plus one tail
    // run per file for whatever followed its last entry.
    let mut entry_gaps: Vec<String> = Vec::new();
    let mut tail_gaps: Vec<String> = Vec::new();
    let mut tail_gap_files: Vec<usize> = Vec::new();
    // Files that actually contributed entries. One that carries `<idx:entry>`
    // markup but yields nothing usable has no entry to hang its text on, so
    // it is read as front matter instead of skipped (issue #42).
    let mut files_with_entries: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for (file_index, html_path) in opf.get_content_html_paths().iter().enumerate() {
        let (entries, mut gaps) = opf::parse_dictionary_html_with_gaps(html_path)?;
        if entries.is_empty() {
            continue;
        }
        files_with_entries.insert(file_index);
        let tail = gaps.pop().unwrap_or_default();
        tail_gaps.push(tail);
        tail_gap_files.push(file_index);
        entry_gaps.extend(gaps);
        entry_files.extend(std::iter::repeat_n(file_index, entries.len()));
        all_entries.extend(entries);
    }

    if all_entries.is_empty() {
        return Err("No dictionary entries found in HTML content files".into());
    }

    eprintln!("Parsed {} dictionary entries", all_entries.len());

    // Collect images from the OPF manifest. kindlegen also embeds images
    // referenced from entry HTML that are missing from the manifest (a
    // common PyGlossary quirk), so fall back to scanning the spine HTML
    // for undeclared image files that exist on disk. See issue #4.
    let mut image_items = opf.get_image_items(); // Vec<(href, media_type)>
    let extras = opf.find_unreferenced_images();
    if !extras.is_empty() {
        eprintln!(
            "Info: {} image(s) referenced by HTML but missing from manifest — embedding anyway",
            extras.len()
        );
        image_items.extend(extras);
    }
    let cover_href = opf.get_cover_image_href();

    let mut image_records: Vec<Vec<u8>> = Vec::new();
    let mut href_to_recindex: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut cover_offset: Option<u32> = None;
    let mut total_image_bytes: usize = 0;

    for (idx, (href, _media_type)) in image_items.iter().enumerate() {
        let recindex = idx + 1; // 1-based
        let image_path = opf.base_dir.join(href);

        let data = std::fs::read(&image_path).or_else(|_| {
            let decoded = links::percent_decode(href);
            std::fs::read(opf.base_dir.join(&decoded))
        });

        if let Ok(mut data) = data {
            // A PNG cover record makes the device's full-screen back-cover
            // view blank, so transcode the cover before it joins the image
            // pool. Inline PNGs are left untouched.
            if cover_href.as_deref() == Some(href.as_str())
                && let Some(jpeg) = normalize_cover_image(&data)
            {
                eprintln!("{href}: PNG cover converted to JPEG for the device cover page");
                data = jpeg;
            }
            // Give the image the JFIF header the firmware expects. This runs
            // before the cap check below, so the cap is measured on the bytes
            // that actually ship (issue #43).
            if let Some(fixed) = normalize_jpeg_header(&data) {
                data = fixed;
            }
            total_image_bytes += data.len();
            href_to_recindex.insert(href.clone(), recindex);
            // Dictionaries carry no HD container, so an oversized image has
            // nowhere else to live; re-encoding it into the LD cap is the only
            // way the reader can decode it at all (issue #25).
            match fit_ld_image(&data, LD_DEFAULT_QUALITY) {
                Some(fit) => {
                    eprintln!("{}: {}", href, fit.describe(LD_DEFAULT_QUALITY));
                    image_records.push(fit.data);
                }
                None => image_records.push(data),
            }

            if let Some(ref cover) = cover_href {
                if href == cover {
                    cover_offset = Some(idx as u32);
                }
            }
        } else {
            eprintln!(
                "Warning: could not read image file: {}",
                image_path.display()
            );
            href_to_recindex.insert(href.clone(), recindex);
            image_records.push(Vec::new());
        }
    }

    if !image_records.is_empty() {
        eprintln!(
            "Collected {} images ({} bytes total)",
            image_records.len(),
            total_image_bytes
        );
    }

    // kindlegen ships a RESC resource record with every dictionary: a 4 KiB
    // record carrying a one-entry descriptor and an OPF-like manifest of the
    // spine. When the dictionary has images it sits at the end of the image
    // pool, before the generated tile (which is why kindlegen's EXTH 202 counts
    // it); with no images it follows the index block, where the header's
    // first-image word points at it.
    let resc_record = build_resc_record(opf, cover_href.as_deref());
    let standalone_resc: Option<Vec<u8>> = if image_records.is_empty() {
        Some(resc_record)
    } else {
        image_records.push(resc_record);
        None
    };

    // kindlegen also writes a library-grid thumbnail for a dictionary cover and
    // points EXTH 202 at it (image probe: 201=1, 202=3 with a cover and an
    // inline image). Reusing the cover as the thumbnail instead makes the
    // device downscale a full-size image for the tile. Dictionaries have no HD
    // container, so the LD record is the only source.
    let thumb_offset: Option<u32> = match cover_offset {
        Some(cov) => {
            let cover_bytes = image_records.get(cov as usize).cloned().unwrap_or_default();
            if cover_bytes.is_empty() {
                None
            } else {
                match build_thumbnail_record(&cover_bytes) {
                    Some(thumb) => {
                        let thumb_idx = image_records.len();
                        image_records.push(thumb);
                        eprintln!(
                            "Generated library thumbnail (recindex {}, EXTH 202={})",
                            thumb_idx + 1,
                            thumb_idx
                        );
                        Some(thumb_idx as u32)
                    }
                    None => {
                        eprintln!(
                            "Warning: could not decode cover image to generate thumbnail; \
                             library tile will fall back to the cover"
                        );
                        None
                    }
                }
            }
        }
        None => None,
    };

    let num_image_records = image_records.len();
    // Every record in the image pool is a resource record, and a standalone
    // RESC is one too.
    let resource_count = num_image_records + usize::from(standalone_resc.is_some());

    // Build the text content (stripped HTML for all spine items)
    eprintln!("Building text content...");
    // Dictionaries always use the by-letter assembler. It is the only one that
    // records where it put each entry, and those offsets are what
    // find_entry_positions anchors on; it is also the only one that collects
    // stylesheets properly. `--no-kindle-limits` used to swap in
    // build_text_content instead, which silently reintroduced blank popups,
    // quadratic builds (issue #27) and dropped CSS (issue #40) for a flag whose
    // help text only ever promised to skip the 30 MB split and the file-count
    // warning. `kindle_limits` now controls exactly that and nothing else
    // (issue #41).
    let (
        text_content,
        entry_needles,
        pending_links,
        entry_gap_texts,
        front_matter_needles,
        ncx_owners,
    ) = build_text_content_by_letter(
        opf,
        &all_entries,
        &entry_files,
        &entry_gaps,
        &tail_gaps,
        &tail_gap_files,
        &files_with_entries,
        &dictionary_nav_points,
        kindle_limits,
    );

    // Rewrite image src attributes to recindex references
    let text_content = if !href_to_recindex.is_empty() {
        rewrite_image_src(&text_content, &href_to_recindex, &opf.spine_items)
    } else {
        text_content
    };

    // Find where each entry landed. This has to happen before the records
    // are cut, because the cross-reference patch below needs those offsets
    // and the records have to hold the patched bytes. Patching writes ten
    // digits over ten placeholder bytes and changes no length, so every
    // offset computed here stays valid afterwards.
    eprintln!("Finding entry positions...");
    let entry_positions = find_entry_positions(
        &text_content,
        &all_entries,
        &entry_needles,
        &entry_gap_texts,
    )?;

    let text_content = resolve_dictionary_links(
        text_content,
        &all_entries,
        &entry_files,
        &entry_positions,
        &pending_links,
        &front_matter_needles,
    );

    // kindlegen resolves a cross-reference before it drops the source id the
    // reference named. Do the same: assembly and `resolve_dictionary_links`
    // above still see every source anchor, then the shipped text loses the
    // ids. Dropping them here changes byte offsets, so entry positions and
    // every filled-in `filepos` digit are translated to the new text in the
    // same pass.
    let text_content = String::from_utf8(text_content).expect("assembled dictionary text is UTF-8");
    let (text_content, entry_positions) = match strip_source_ids(&text_content) {
        Some(SourceIdStrip { text, edits }) => {
            let map = source_id_offset_map(&edits);
            let positions: Vec<(usize, usize)> = entry_positions
                .iter()
                .map(|&(start, len)| {
                    let new_start = map(start);
                    (new_start, map(start + len) - new_start)
                })
                .collect();
            let mut bytes = text.into_bytes();
            remap_filepos_digits(&mut bytes, &map);
            (bytes, positions)
        }
        None => (text_content.into_bytes(), entry_positions),
    };

    // Pad after the ids are gone, so every record boundary is measured in the
    // bytes that actually ship. The padding spaces move every later offset,
    // and the entry positions and `filepos` values are translated with them.
    //
    // Kindle firmware uses byte_offset / text_record_size to route popup
    // lookups (so chunks must be exactly RECORD_SIZE), and the indexer
    // rejects dictionaries with too many records that decode as invalid
    // UTF-8 (so chunks must end at char boundaries). The only way to satisfy
    // both is to insert space-byte padding wherever a 4096-byte boundary
    // would otherwise straddle a multi-byte character.
    let (mut text_content, pad_insertions) =
        pad_text_for_chunking_with_insertions(&text_content, RECORD_SIZE);
    let pad_map = padding_offset_map(&pad_insertions);
    remap_filepos_digits(&mut text_content, &pad_map);
    let entry_positions: Vec<(usize, usize)> = entry_positions
        .iter()
        .map(|&(start, len)| {
            let new_start = pad_map(start);
            (new_start, pad_map(start + len) - new_start)
        })
        .collect();

    let kf7_ncx_entries =
        build_dictionary_ncx_entries(&dictionary_nav_points, &text_content, &ncx_owners);
    if !dictionary_nav_points.is_empty() && kf7_ncx_entries.is_empty() {
        eprintln!("Dictionary NCX: no navigation targets resolved; writing no NCX index");
    } else if !kf7_ncx_entries.is_empty() {
        eprintln!(
            "Dictionary NCX: {} table-of-contents entries",
            kf7_ncx_entries.len()
        );
    }
    // Self-check: validate the final HTML blob before we split it into
    // records. This is the last chance to notice structural corruption
    // (unclosed tags, `<hr/` garbage, unclosed attribute quotes) before
    // the blob is locked into binary form. The check runs once on the
    // full assembled blob; it does not abort the build, only warns.
    if self_check {
        let issues = html_check::validate_text_blob(&text_content);
        if !issues.is_empty() {
            html_check::print_self_check_warnings(&issues);
        }

        // Tag-nesting check over the assembled text, plus a per-record
        // check that the chunker never ended a record inside a tag.
        // Both catch regressions in text assembly and splitting.
        let chunk_size = compute_chunk_size(text_content.len());
        let ranges = split_on_utf8_boundaries(&text_content, chunk_size);
        let record_issues = html_check::validate_records(&text_content, &ranges, 20);
        if !record_issues.is_empty() {
            html_check::print_self_check_warnings(&record_issues);
        }
    }

    // Build text records
    let (text_records, text_length) = if no_compress {
        eprintln!("Splitting text into uncompressed records...");
        let result = split_text_uncompressed(&text_content);
        eprintln!(
            "Split text into {} uncompressed records ({} bytes)",
            result.0.len(),
            result.1
        );
        result
    } else {
        eprintln!("Compressing text...");
        let result = compress_text(&text_content);
        eprintln!(
            "Compressed text into {} records ({} bytes uncompressed)",
            result.0.len(),
            result.1
        );
        result
    };

    // Offer the text to the huffdic encoder (issue #49).
    //
    // PalmDOC can only reach back 2047 bytes for a match, while a huffdic
    // phrase dictionary is shared by the whole book, which is why every
    // Amazon-published dictionary uses it. Which one wins depends on the
    // book: entries that are near-duplicates of their neighbors suit
    // PalmDOC's window very well, and varied ones do not. So both are built
    // and the smaller kept, and the encoder itself declines whenever it
    // cannot round trip its own output.
    // `KINDLING_HUFFDIC` opts a dictionary into HUFF/CDIC compression, the
    // same shape of toggle as KINDLING_FLATTEN_INFL. It is off by default
    // because no Kindle has yet opened a huffdic file kindling wrote: the
    // format here was derived from a kindlegen file and every record is
    // checked back through kindling's own decoder, but that is not the same
    // as a device reading one (issue #49).
    let huffdic = matches!(
        std::env::var("KINDLING_HUFFDIC").as_deref(),
        Ok("1") | Ok("true")
    );
    let huffdic_encoded = if huffdic && !no_compress {
        // The encoder needs the uncompressed chunks; text_records at this
        // point holds their PalmDOC form.
        let chunk = compute_chunk_size(text_content.len());
        let plain: Vec<Vec<u8>> = split_on_utf8_boundaries(&text_content, chunk)
            .iter()
            .map(|&(start, end)| text_content[start..end].to_vec())
            .collect();
        crate::huffdic_encode::encode(&plain)
    } else {
        None
    };
    let huffdic_encoded = huffdic_encoded.filter(|e| {
        let theirs: usize = e.records.iter().map(|r| r.len()).sum::<usize>()
            + e.huff.len()
            + e.cdics.iter().map(|c| c.len()).sum::<usize>();
        let ours: usize = text_records.iter().map(|r| r.len()).sum();
        if theirs >= ours {
            eprintln!(
                "huffdic would be {} bytes against PalmDOC's {}; keeping PalmDOC",
                theirs, ours
            );
            false
        } else {
            eprintln!(
                "Compressed text with huffdic: {} bytes, {:.0}% of PalmDOC's {}",
                theirs,
                theirs as f64 * 100.0 / ours as f64,
                ours
            );
            true
        }
    });
    let model_records: Vec<Vec<u8>> = match &huffdic_encoded {
        Some(e) => std::iter::once(e.huff.clone())
            .chain(e.cdics.iter().cloned())
            .collect(),
        None => Vec::new(),
    };
    let text_records = match &huffdic_encoded {
        Some(e) => e
            .records
            .iter()
            .map(|r| {
                // record 0 declares extra_record_flags = 3, so every text
                // record carries a multibyte-overlap byte and a TBS region
                // whatever the compression is. The huffdic stream is not
                // exempt: a reader strips these two bytes BEFORE handing the
                // rest to the decompressor, so leaving them off means it
                // strips two bytes of real bitstream instead.
                //
                // This is what a self-round-trip cannot catch, because the
                // check decodes the bare stream the encoder just produced
                // rather than the record as a reader will see it. calibre's
                // decoder read the bare streams perfectly and its conversion
                // pipeline, which strips first, lost more than half the text.
                let mut rec = r.clone();
                rec.push(0x00);
                rec.push(0x81);
                rec
            })
            .collect(),
        None => text_records,
    };
    // kindlegen rounds the text out to a 4-byte boundary with a zero record of
    // its own before the index records: a 157-byte text gets a 3-byte record
    // and a 9019-byte text a single byte in the probe builds. It is a record,
    // not tail padding inside the last text record, so it occupies a record
    // slot in every pointer that follows.
    let text_pad_len = (4 - (text_records.last().map_or(0, Vec::len) % 4)) % 4;
    let text_pad_record: Option<Vec<u8>> = if text_pad_len > 0 {
        Some(vec![0u8; text_pad_len])
    } else {
        None
    };
    let num_text_pad = usize::from(text_pad_record.is_some());

    // The model sits directly after the text, so every record index past the
    // text shifts by its size.
    let num_model = model_records.len();
    let huffdic_model = if num_model > 0 {
        Some((text_records.len() + 1 + num_text_pad, num_model))
    } else {
        None
    };

    // Build the lookup terms.
    //
    // Every inflected form goes into the orth INDX as its own entry, pointing
    // at its headword's (start_pos, text_len). kindling writes NO separate
    // infl INDX at all, which is why the inflection index field in the MOBI
    // header is 0xFFFFFFFF; kindlegen writes one and puts `<idx:infl>` rules
    // in it, and this reaches the same place by a flatter route.
    //
    // Worth knowing because the header field is the first thing anyone
    // comparing two dictionaries notices, and its absence looks like the
    // reason inflected lookup would fail. It is not: `parlavano` and `parlo`
    // resolve to the same offset in a kindling-built Italian dictionary
    // (reader-dict/monolingual#2770). `--headwords-only` is the flag that
    // actually turns this off, and it is off by default.
    eprintln!("Building lookup terms...");
    let (lookup_terms, gen_ordt) = build_lookup_terms(
        &all_entries,
        &entry_positions,
        &text_content,
        headwords_only,
        &opf.dict_in_language,
        strict_accents,
        fold_accents,
    );

    eprintln!("Building INDX records...");
    let mut headword_chars_for_indx: HashSet<char> = HashSet::new();
    for entry in &all_entries {
        for c in entry.headword.chars() {
            if c as u32 > 0x7F {
                headword_chars_for_indx.insert(c);
            }
        }
    }
    // INDX header language: the dictionary input language's LCID. The firmware
    // reads this when deciding how to drive lookups against the index, and
    // kindlegen writes exactly the value it puts in the MOBI header's locale
    // and input-language fields (verified across 52 languages by differential
    // builds against kindlegen 2.9: full LCID for German, French, Italian,
    // Korean, Lithuanian, Malay, Bokmål and Portuguese, the neutral
    // primary-language id for the rest). The old code masked everything but
    // Korean, which left the index declaring English-ish IDs the rest of the
    // file contradicts.
    let index_language = mobi_locale_code(&opf.dict_in_language);
    // The name the OPF gave its lookup index, which is what the orth primary
    // advertises and what the index-names index holds as its one label. The
    // OPF spec's default is `default`, and an OPF may omit the meta entirely,
    // so an empty value falls back to it rather than producing an index with
    // an empty name.
    let index_name = if opf.default_lookup_index.is_empty() {
        "default"
    } else {
        opf.default_lookup_index.as_str()
    };
    let indx = indx::build_orth_indx(
        &lookup_terms,
        &headword_chars_for_indx,
        strict_accents,
        index_language,
        gen_ordt.as_ref(),
        index_name,
    );
    let indx_records = indx.records;
    // Where the names index sits within `indx_records`. kindling left the
    // MOBI header's 0x30 field at 0xFFFFFFFF while still writing the records,
    // which is the field a device reads to learn which index the OPF's
    // `DefaultLookupIndex` names.
    let names_index_offset = indx.names_index;
    eprintln!("  Orth INDX: {} records", indx_records.len());
    let (kf7_ncx_records, kf7_ncx_cncx_records) = crate::kf8::build_kf7_ncx_indx(&kf7_ncx_entries);
    if !kf7_ncx_records.is_empty() {
        eprintln!(
            "  KF7 NCX: {} index + label records",
            kf7_ncx_records.len() + kf7_ncx_cncx_records.len()
        );
    }

    // Build FLIS, FCIS, EOF records
    let flis = build_flis();
    let fcis = build_fcis(text_length, 1); // dictionaries: 1 flow
    let eof = build_eof();

    // Build optional SRCS and CMET records
    let srcs_record: Option<Vec<u8>> = srcs_data.map(|data| {
        // SRCS record format: "SRCS" + header_len(u32) + unknown(u32) + count(u32) + epub_data
        let mut rec = Vec::with_capacity(16 + data.len());
        rec.extend_from_slice(b"SRCS");
        rec.extend_from_slice(&0x10u32.to_be_bytes()); // header length = 16
        rec.extend_from_slice(&(data.len() as u32).to_be_bytes());
        rec.extend_from_slice(&1u32.to_be_bytes());
        rec.extend_from_slice(data);
        rec
    });
    let cmet_record: Option<Vec<u8>> = if include_cmet {
        Some(build_cmet())
    } else {
        None
    };
    let num_optional =
        srcs_record.as_ref().map_or(0, |_| 1) + cmet_record.as_ref().map_or(0, |_| 1);

    // A huffdic text also needs its per-record lengths in a DATP record, from
    // the same chunking the encoder compressed (issue #49).
    let datp_record: Option<Vec<u8>> = huffdic_encoded.as_ref().map(|e| {
        let chunk = compute_chunk_size(text_content.len());
        let lengths: Vec<usize> = split_on_utf8_boundaries(&text_content, chunk)
            .iter()
            .map(|&(start, end)| end - start)
            .collect();
        debug_assert_eq!(lengths.len(), e.records.len());
        huffdic_datp(&lengths)
    });
    let num_datp = usize::from(datp_record.is_some());

    // Calculate record indices
    // Layout: record0 | text | [HUFF + CDICs] | image records | orth_INDX |
    // [KF7 NCX + CNCX] | infl_INDX | [DATP] | FLIS | FCIS |
    // [SRCS] | [CMET] | EOF
    //
    // The huffdic model sits directly after the text, which is where
    // kindlegen puts it and where huff_rec_index points, so everything past
    // the text moves along by the number of model records.
    let first_non_book = text_records.len() + 1 + num_text_pad;
    let after_model = text_records.len() + 1 + num_text_pad + num_model;
    let orth_index_record = after_model + num_image_records;
    let names_index_record = orth_index_record + names_index_offset;
    let infl_index_record = 0xFFFFFFFFusize;
    let kf7_ncx_index_record = if kf7_ncx_records.is_empty() {
        None
    } else {
        Some(orth_index_record + indx_records.len())
    };
    let after_indices =
        orth_index_record + indx_records.len() + kf7_ncx_records.len() + kf7_ncx_cncx_records.len();
    // kindlegen always writes a real record number here: a dictionary with no
    // images points at the RESC resource record, which sits directly after the
    // index block (probe baseline: 0x9, and record 9 is RESC). kindling writes
    // no RESC for dictionaries, so the equivalent position is the record that
    // follows its own indices. 0xFFFFFFFF was a sentinel no kindlegen
    // dictionary build writes, and it left EXTH 125's resource count describing
    // a range that starts nowhere.
    let first_image_record = if num_image_records > 0 {
        after_model
    } else {
        after_indices
    };
    // A standalone RESC record sits directly after the index block, so every
    // record from there on shifts by one.
    let resc_offset = usize::from(standalone_resc.is_some());
    // DATP goes directly before FLIS, where kindlegen puts it, which also
    // makes it the last content record (flis_record - 1) as kindlegen has it.
    let datp_index = datp_record.as_ref().map(|_| after_indices + resc_offset);
    let flis_record = after_indices + num_datp + resc_offset;
    let fcis_record = flis_record + 1;
    let srcs_record_idx = if srcs_record.is_some() {
        Some(fcis_record + 1)
    } else {
        None
    };
    let total_records = 1
        + text_records.len()
        + num_text_pad
        + num_model
        + num_image_records
        + indx_records.len()
        + kf7_ncx_records.len()
        + kf7_ncx_cncx_records.len()
        + num_datp
        + 3
        + resc_offset
        + num_optional;

    // Collect unique headword characters for fontsignature
    let mut headword_chars: HashSet<u32> = HashSet::new();
    for entry in &all_entries {
        for c in entry.headword.chars() {
            headword_chars.insert(c as u32);
        }
    }

    // Build record 0
    let record0 = build_record0(
        opf,
        text_length,
        text_records.len(),
        first_non_book,
        orth_index_record,
        infl_index_record,
        names_index_record,
        total_records,
        flis_record,
        fcis_record,
        no_compress,
        &headword_chars,
        true, // is_dictionary
        first_image_record,
        cover_offset,
        thumb_offset,
        None, // dictionaries have no KF8 cover URI
        None, // no fixed-layout for dictionaries
        None, // no version override (use default 7)
        None, // no KF8 boundary (dictionaries stay KF7-only)
        srcs_record_idx,
        None, // no HD images for dictionaries
        creator_tag,
        None, // no doc_type for dictionaries
        // EXTH 125: the dictionary section's resource records — its images, the
        // generated library thumbnail and the RESC record, which kindlegen
        // counts too. A MOBI7-only dictionary carries no embedded fonts.
        resource_count as u32,
        huffdic_model,
        datp_index,
        kf7_ncx_index_record,
    );

    // Assemble all records
    let mut all_records = vec![record0];
    all_records.extend(text_records);
    if let Some(pad) = text_pad_record {
        all_records.push(pad);
    }
    all_records.extend(model_records);
    all_records.extend(image_records);
    all_records.extend(indx_records);
    all_records.extend(kf7_ncx_records);
    all_records.extend(kf7_ncx_cncx_records);
    if let Some(resc) = standalone_resc {
        all_records.push(resc);
    }
    if let Some(datp) = datp_record {
        all_records.push(datp);
    }
    all_records.push(flis);
    all_records.push(fcis);
    if let Some(srcs) = srcs_record {
        all_records.push(srcs);
    }
    if let Some(cmet) = cmet_record {
        all_records.push(cmet);
    }
    all_records.push(eof);

    // Build PalmDB header and write file
    let title = if opf.title.is_empty() {
        "Dictionary"
    } else {
        &opf.title
    };
    let palmdb = build_palmdb(title, &all_records)?;

    std::fs::write(output_path, &palmdb)?;
    eprintln!("Wrote {} ({} bytes)", output_path.display(), palmdb.len());

    Ok(())
}

/// Give a JPEG the JFIF header a Kindle expects, without touching its pixels.
///
/// A JPEG whose first marker is APP1 (Exif) rather than APP0 shipped with no
/// JFIF header at all: no density, no units, and its Exif still attached
/// (issue #43). The old fixup only patched the units byte of an APP0 that was
/// already there, so an Exif-first file, which is what Photoshop and most
/// camera pipelines write, fell straight through. Nothing downstream caught
/// it either: an image under the 128 KB cap never reaches `fit_ld_image`, so
/// it went into the record exactly as it left the source directory.
///
/// This rebuilds the header rather than re-encoding. The leading APP0 and
/// APP1 segments are dropped, a canonical JFIF APP0 is put in their place,
/// and everything from the first other marker onward is copied verbatim, so
/// the entropy-coded scan is untouched and the decoded pixels are identical.
/// Re-encoding was the alternative and is worse on three counts: it is lossy,
/// it would make "does this image get re-encoded" depend on which marker came
/// first, and it would bypass the HD bookkeeping that only the cap path does.
///
/// Anything that is not a plainly parseable JPEG is returned untouched. A fix
/// that can corrupt an unusual file is worse than the bug it fixes, so every
/// doubt bails out: a missing SOI, a segment whose length is impossible, a
/// length that runs past the end.
///
/// Segments other than APP0 and APP1 are kept. kindlegen strips ICC (APP2)
/// too, but it re-encodes from decoded pixels and can afford to; dropping an
/// APP14 Adobe transform or an ICC profile from a scan that is being passed
/// through changes how its colors decode.
pub(crate) fn normalize_jpeg_header(data: &[u8]) -> Option<Vec<u8>> {
    // JFIF v1.01, units 1 (dots per inch), density 1x1, no thumbnail. The
    // same header build_thumbnail_record writes, and what the old fixup
    // produced once it had patched the units byte.
    const CANONICAL_APP0: [u8; 18] = [
        0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x01, 0x00, 0x01, 0x00,
        0x01, 0x00, 0x00,
    ];
    const UNITS_AT: usize = 11; // within a JFIF APP0 segment, from its 0xFF

    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }

    // Walk the leading run of APP0/APP1 segments. The first marker that is
    // anything else ends the header and everything from there is untouched.
    let mut at = 2usize;
    let mut jfif_app0: Option<std::ops::Range<usize>> = None;
    let mut had_exif = false;
    loop {
        if at + 4 > data.len() || data[at] != 0xFF {
            return None;
        }
        let marker = data[at + 1];
        if marker != 0xE0 && marker != 0xE1 {
            break;
        }
        let len = u16::from_be_bytes([data[at + 2], data[at + 3]]) as usize;
        if len < 2 || at + 2 + len > data.len() {
            return None;
        }
        let seg = at..at + 2 + len;
        if marker == 0xE0 && len >= 14 && data[at + 4..at + 9] == *b"JFIF\0" {
            jfif_app0.get_or_insert(seg);
        } else if marker == 0xE1 {
            had_exif = true;
        }
        at += 2 + len;
    }

    // Nothing to do for a file that already leads with a JFIF APP0 in DPI
    // units and carries no Exif: leaving it byte-identical is what keeps
    // every existing cover's bytes unchanged.
    if let Some(seg) = jfif_app0.clone() {
        if !had_exif && data[seg.start + UNITS_AT] == 0x01 {
            return None;
        }
    }

    let mut out = Vec::with_capacity(data.len() + CANONICAL_APP0.len());
    out.extend_from_slice(&data[..2]);
    match jfif_app0 {
        // Keep the file's own APP0, density and all, and only correct the
        // units byte. A source that says 300 DPI knows more about itself
        // than a canonical 1x1 does.
        Some(seg) => {
            let start = out.len();
            out.extend_from_slice(&data[seg.clone()]);
            out[start + UNITS_AT] = 0x01;
        }
        None => out.extend_from_slice(&CANONICAL_APP0),
    }
    out.extend_from_slice(&data[at..]);
    Some(out)
}

/// Build a regular book MOBI file with dual KF7+KF8 format.
///
/// Record layout:
///   KF7 Section: record0, text records, image records, FLIS, FCIS
///   BOUNDARY record (8 bytes: "BOUNDARY")
///   KF8 Section: kf8_record0, kf8_text records, NULL padding,
///                fragment INDX, skeleton INDX, NCX INDX, FDST, DATP,
///                FLIS, FCIS, EOF
// Every parameter here is an independent build switch that the CLI sets on its
// own, so bundling them into a struct would only move the same list elsewhere.
#[allow(clippy::too_many_arguments)]
fn build_book_mobi(
    opf: &OPFData,
    output_path: &Path,
    no_compress: bool,
    srcs_data: Option<&[u8]>,
    include_cmet: bool,
    hd_images: bool,
    creator_tag: bool,
    kf8_only: bool,
    doc_type: Option<&str>,
    kindle_limits: bool,
    self_check: bool,
    kindlegen_parity: bool,
    force_user_fonts: bool,
    injection: Option<&crate::font_injection::FontInjection>,
) -> Result<(), Box<dyn std::error::Error>> {
    // The device keys font selection (and hyphenation) on the book's
    // language, so a missing or unrecognized dc:language silently lands the
    // book in the en-US locale; on CJK books that leaves only Latin fonts
    // in the Aa menu and font switching appears broken (issue #18).
    if !opf.language_specified {
        eprintln!(
            "Warning: OPF has no <dc:language>; defaulting to en. Kindle picks \
             fonts by book language, so tag the real language (e.g. zh, ja) \
             or font switching may not work on device."
        );
    } else if !locale_is_recognized(&opf.language) {
        eprintln!(
            "Warning: unrecognized dc:language '{}'; falling back to the en-US \
             locale. Kindle picks fonts by book language, so use an ISO 639 \
             tag (e.g. zh, ja) or font switching may not work on device.",
            opf.language
        );
    }

    // Collect images from the OPF manifest, plus any images referenced from
    // spine HTML that are present on disk but missing from the manifest
    // (same PyGlossary / OEB-1.x fallback the dictionary path uses — see
    // issue #4).
    let mut image_items = opf.get_image_items(); // Vec<(href, media_type)>
    let extras = opf.find_unreferenced_images();
    if !extras.is_empty() {
        eprintln!(
            "Info: {} image(s) referenced by HTML but missing from manifest — embedding anyway",
            extras.len()
        );
        image_items.extend(extras);
    }
    let cover_href = opf.get_cover_image_href();

    // Build the href-to-recindex mapping and load image data
    // Image recindex is 1-based (first image = "00001")
    let mut image_records: Vec<Vec<u8>> = Vec::new();
    // Full-resolution originals for the images whose LD record had to be
    // re-encoded to fit `LD_IMAGE_MAX_BYTES`, keyed by LD record index. Only
    // these get a real CRES slot in the HD container; every other slot is a
    // placeholder, because shipping the same bytes twice is pure file bloat.
    let mut hd_originals: std::collections::HashMap<usize, Vec<u8>> =
        std::collections::HashMap::new();
    let mut href_to_recindex: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut cover_offset: Option<u32> = None;
    let mut total_image_bytes: usize = 0;
    let mut shrunk_count: usize = 0;
    let mut scaled_count: usize = 0;
    let mut oversize_kept: Vec<String> = Vec::new();

    for (idx, (href, _media_type)) in image_items.iter().enumerate() {
        let recindex = idx + 1; // 1-based
        let image_path = opf.base_dir.join(href);

        // Try reading the file directly, then with percent-decoded path
        let data = std::fs::read(&image_path).or_else(|_| {
            let decoded = links::percent_decode(href);
            std::fs::read(opf.base_dir.join(&decoded))
        });

        if let Ok(mut data) = data {
            // A PNG cover record makes the device's full-screen back-cover
            // view blank, so transcode the cover before it joins the image
            // pool. Inline PNGs are left untouched.
            if cover_href.as_deref() == Some(href.as_str())
                && let Some(jpeg) = normalize_cover_image(&data)
            {
                eprintln!("{href}: PNG cover converted to JPEG for the device cover page");
                data = jpeg;
            }
            // Give the image the JFIF header the firmware expects: DPI units
            // rather than bare aspect ratio, which is what a cover needs to
            // appear on the lock screen. Runs before the cap check below, so
            // the cap is measured on the bytes that actually ship, and note
            // that hd_originals therefore stores the normalized form too
            // (issue #43).
            if let Some(fixed) = normalize_jpeg_header(&data) {
                data = fixed;
            }
            total_image_bytes += data.len();
            href_to_recindex.insert(href.clone(), recindex);
            // Cap the LD record; the original moves to the HD container.
            match fit_ld_image(&data, LD_DEFAULT_QUALITY) {
                Some(fit) => {
                    eprintln!("{}: {}", href, fit.describe(LD_DEFAULT_QUALITY));
                    if fit.scaled_to.is_some() {
                        scaled_count += 1;
                    }
                    hd_originals.insert(idx, data);
                    image_records.push(fit.data);
                    shrunk_count += 1;
                }
                None => {
                    if data.len() > LD_IMAGE_MAX_BYTES {
                        oversize_kept.push(href.clone());
                    }
                    image_records.push(data);
                }
            }

            // Check if this is the cover image
            if let Some(ref cover) = cover_href {
                if href == cover {
                    cover_offset = Some(idx as u32); // 0-based offset within image records
                }
            }
        } else {
            eprintln!(
                "Warning: could not read image file: {}",
                image_path.display()
            );
            // Still push an empty record to keep recindex alignment
            href_to_recindex.insert(href.clone(), recindex);
            image_records.push(Vec::new());
        }
    }

    if !image_records.is_empty() {
        eprintln!(
            "Collected {} images ({} bytes total)",
            image_records.len(),
            total_image_bytes
        );
    }
    if shrunk_count > 0 {
        let scaled_note = match scaled_count {
            0 => String::new(),
            n => format!(
                ", {} of which had to be scaled down as well because quality alone \
                 could not get under the cap",
                n
            ),
        };
        eprintln!(
            "Re-encoded {} image(s) over {} KB so the reader can decode them{}; {} (issue #25)",
            shrunk_count,
            LD_IMAGE_MAX_BYTES / 1024,
            scaled_note,
            if hd_images {
                "originals kept in the HD container"
            } else {
                "--no-hd-images: originals dropped"
            },
        );
    }
    for href in &oversize_kept {
        eprintln!(
            "Warning: {href} is over {} KB and could not be re-encoded; the reader may fail to open the book",
            LD_IMAGE_MAX_BYTES / 1024,
        );
    }

    // Generate a library-grid thumbnail from the cover image and append it
    // as the last record in the LD image pool. Both EXTH 202 (thumbnail
    // offset) and the MOBI spec require the thumbnail to live in the
    // contiguous image-record range that starts at first_image_record, so
    // we cannot store it elsewhere. It gets no entry in `hd_originals`, so
    // build_hd_container gives it a placeholder slot rather than an HD copy.
    let thumb_offset: Option<u32> = match cover_offset {
        Some(cov) => {
            let cov_idx = cov as usize;
            // Downscale from the full-resolution original when the LD record
            // was re-encoded, so the tile is not a copy of a copy.
            let cover_bytes = hd_originals
                .get(&cov_idx)
                .or_else(|| image_records.get(cov_idx))
                .cloned()
                .unwrap_or_default();
            if cover_bytes.is_empty() {
                None
            } else if let Some(thumb) = build_thumbnail_record(&cover_bytes) {
                let thumb_idx = image_records.len();
                let thumb_len = thumb.len();
                image_records.push(thumb);
                let _ = total_image_bytes; // informational total already logged
                eprintln!(
                    "Generated {} byte library thumbnail (recindex {}, EXTH 202={})",
                    thumb_len,
                    thumb_idx + 1,
                    thumb_idx,
                );
                Some(thumb_idx as u32)
            } else {
                eprintln!(
                    "Warning: could not decode cover image to generate thumbnail; library tile will fall back to the cover"
                );
                None
            }
        }
        None => None,
    };

    // Compute the KF8 thumbnail URI once (same string for both KF7 and KF8
    // sections in dual-format, and for the sole KF8 section in KF8-only).
    // EXTH 129 is "kindle:embed:XXXX" where XXXX is the base32-encoded
    // ZERO-based resource offset of the LIBRARY THUMBNAIL - the same number
    // that goes in EXTH 202, not the cover. Verified against all four
    // kindlegen parity references: 129 tracks 202 in every one, and in
    // simple_comic they differ from the cover (201=0, 202=4, 129=0004).
    // Calibre agrees; it calls the record `kf8_thumbnail_uri` and writes
    // base32(thumbnail_offset). kindling used to write base32(cover + 1),
    // which only coincides with the right answer when the cover is image 0
    // and the thumbnail lands immediately after it. In any real book it
    // pointed at an arbitrary interior page, so the device-side thumbnail
    // pipeline (library tile and lock-screen cover) had nothing usable to
    // read (issue #26).
    let kf8_thumb_uri: Option<String> = thumb_offset
        .or(cover_offset)
        .map(|off| format!("kindle:embed:{}", encode_kindle_embed_base32(off as usize)));

    // Collect manifest fonts as KF8 FONT resource records (issue #18).
    // They are appended directly after the image records (thumbnail
    // included), so font i's kindle:embed recindex is image_count + i + 1;
    // `font_embeds` carries that mapping into the CSS @font-face rewrite.
    // With --force-user-fonts, embedding is skipped entirely so the
    // font-family strip below applies and the reader's Aa font choice
    // always wins (issue #19).
    let embedded_fonts = if force_user_fonts {
        eprintln!("--force-user-fonts: skipping font embedding; the Aa menu font applies");
        Vec::new()
    } else {
        crate::fonts::collect_fonts(opf)
    };
    let font_embeds: std::collections::HashMap<String, (usize, String)> = embedded_fonts
        .iter()
        .enumerate()
        .map(|(i, f)| {
            (
                f.href.clone(),
                (image_records.len() + i + 1, f.media_type.clone()),
            )
        })
        .collect();
    let injected_css =
        injection.map(|fonts| fonts.css(image_records.len() + embedded_fonts.len() + 1));
    let mut font_records: Vec<Vec<u8>> = embedded_fonts.into_iter().map(|f| f.record).collect();
    if let Some(fonts) = injection {
        font_records.extend(fonts.records());
        eprintln!(
            "Injected body font families: {}",
            fonts.families().join(", ")
        );
    }
    let num_font_records = font_records.len();
    if num_font_records > 0 {
        eprintln!(
            "Embedding {} font(s) ({} bytes total)",
            num_font_records,
            font_records.iter().map(|r| r.len()).sum::<usize>()
        );
    }

    // Build KF8 section (used by both dual and KF8-only modes)
    eprintln!("Building KF8 section...");
    let mut html_parts = build_html_parts(opf);
    // Spine hrefs aligned 1:1 with `html_parts`; position i is the fragment
    // id of the i-th spine HTML file. Used to rewrite internal `<a href>`
    // links to `kindle:pos:fid:...` and to label the per-section NCX nodes.
    let mut spine_hrefs = opf.get_content_html_hrefs();
    // The same list as paths, aligned the same way (both are built from
    // `spine_items` with the same filter), which is what lets a stylesheet
    // link be resolved against the document that writes it. The three lists
    // move together wherever one of them does.
    let mut spine_paths = opf.get_content_html_paths();

    // Drop a leading bare cover page from the reading flow (matches
    // kindlegen): the Kindle renders the metadata cover full-page, so an
    // in-spine cover page just yields a small image. Never for comics
    // (every page is an image) and never when it would empty the spine.
    if !opf.is_fixed_layout
        && html_parts.len() > 1
        && spine_hrefs.len() == html_parts.len()
        && is_bare_cover_page(&html_parts[0], opf.get_cover_image_href().as_deref())
    {
        eprintln!("Dropping in-spine cover page (cover renders full-page from metadata)");
        html_parts.remove(0);
        spine_hrefs.remove(0);
        spine_paths.remove(0);
    }

    // Kindle publishing limits checks for books
    if kindle_limits {
        let num_html_files = html_parts.len();
        if num_html_files > KINDLE_HTML_FILE_LIMIT {
            eprintln!(
                "Warning: {} HTML files exceeds the Kindle limit of {} files",
                num_html_files, KINDLE_HTML_FILE_LIMIT
            );
        }
        for (i, part) in html_parts.iter().enumerate() {
            let part_size = part.len();
            if part_size > KINDLE_HTML_SIZE_LIMIT {
                eprintln!(
                    "Warning: HTML part {} is {} bytes, exceeds 30 MB Kindle limit ({} bytes)",
                    i + 1,
                    part_size,
                    KINDLE_HTML_SIZE_LIMIT
                );
            }
        }
    }

    // When no fonts are embedded, the stylesheets' font-family
    // declarations can only fight the reader's Aa font choice, so strip
    // them (and dead @font-face rules) from the CSS flow, from inline
    // <style> blocks, and from per-element style="..." attributes
    // (issue #19). Skipped in kindlegen-parity mode, which passes CSS
    // through byte-for-byte like kindlegen.
    let strip_font_css = font_embeds.is_empty() && injection.is_none() && !kindlegen_parity;
    if strip_font_css {
        for part in &mut html_parts {
            let stripped = crate::fonts::strip_font_locking_style_blocks(part);
            let stripped = crate::fonts::strip_font_locking_inline_styles(&stripped);
            if stripped != *part {
                *part = stripped;
            }
        }
    }

    let mut css = extract_css_content(
        opf,
        &html_parts,
        &spine_paths,
        &spine_hrefs,
        &font_embeds,
        kindlegen_parity,
    );
    if strip_font_css {
        let mut changed = false;
        let stripped = crate::fonts::strip_font_locking_css(&css.flow);
        if stripped != css.flow {
            changed = true;
            css.flow = stripped;
        }
        // Scoped sheets are inlined into their documents, so they have to lose
        // the font-family declarations too; otherwise a cover's font rules
        // keep overriding the reader's Aa choice on the pages that carry them.
        for sheets in &mut css.inline {
            for sheet in sheets.values_mut() {
                let stripped = crate::fonts::strip_font_locking_css(sheet);
                if stripped != *sheet {
                    changed = true;
                    *sheet = stripped;
                }
            }
        }
        if changed {
            eprintln!(
                "No embedded fonts: stripped font-family CSS so the device \
                 Aa font menu controls the text face (issue #19)"
            );
        }
    }
    if let Some(injected) = injected_css {
        for part in &mut html_parts {
            *part = crate::font_injection::link_css_flow(part);
        }
        css.flow.push_str(&injected);
    }
    let kf8_title = if opf.title.is_empty() {
        "Book"
    } else {
        &opf.title
    };
    // TOC labels from the EPUB nav document (toc.ncx / nav.xhtml), grouped
    // onto spine positions so the NCX shows real chapter names (issue #18).
    let nav_points = crate::nav::parse_nav_points(opf);
    let spine_nav_points = crate::nav::group_by_spine(&nav_points, &spine_hrefs);
    let kf8_section = crate::kf8::build_kf8_section(
        &html_parts,
        &css.flow,
        &css.flow_basenames,
        &css.inline,
        &href_to_recindex,
        &opf.spine_items,
        &spine_hrefs,
        &spine_nav_points,
        no_compress,
        kindlegen_parity,
        kf8_title,
    );
    eprintln!(
        "KF8: {} text records ({} bytes), {} flows",
        kf8_section.text_records.len(),
        kf8_section.text_length,
        kf8_section.flow_count,
    );

    // Self-check: validate the assembled KF8 HTML flow before any records
    // are written. Books, comics, and KF8-only builds all pass through
    // here, so this covers every non-dictionary MOBI path. The check runs
    // once on the full blob and does not abort the build.
    if self_check {
        let issues = html_check::validate_text_blob(&kf8_section.html_bytes);
        if !issues.is_empty() {
            html_check::print_self_check_warnings(&issues);
        }
    }

    // Build optional SRCS and CMET records
    let srcs_record: Option<Vec<u8>> = srcs_data.map(|data| {
        let mut rec = Vec::with_capacity(16 + data.len());
        rec.extend_from_slice(b"SRCS");
        rec.extend_from_slice(&0x10u32.to_be_bytes());
        rec.extend_from_slice(&(data.len() as u32).to_be_bytes());
        rec.extend_from_slice(&1u32.to_be_bytes());
        rec.extend_from_slice(data);
        rec
    });
    let cmet_record: Option<Vec<u8>> = if include_cmet {
        Some(build_cmet())
    } else {
        None
    };
    let num_optional =
        srcs_record.as_ref().map_or(0, |_| 1) + cmet_record.as_ref().map_or(0, |_| 1);

    let num_image_records = image_records.len();

    // Layout metadata is not only for fixed-layout books. kindlegen derives
    // EXTH 525 (primary writing mode) and 527 (page progression direction)
    // from the OPF spine for reflowable books too: an rtl spine gives a
    // reflowable Japanese book `vertical-rl`/`rtl`. Dropping it here leaves
    // the KF8 reader on LTR tap zones even when the text itself is vertical.
    let fixed_layout = Some(exth::FixedLayoutMeta {
        is_fixed_layout: opf.is_fixed_layout,
        original_resolution: opf.original_resolution.clone(),
        page_progression_direction: opf.page_progression_direction.clone(),
    });
    if opf.is_fixed_layout {
        eprintln!("Detected fixed-layout content");
    }

    let title = if opf.title.is_empty() {
        "Book"
    } else {
        &opf.title
    };

    if kf8_only {
        // --- KF8-only record layout ---
        // [0]          Record 0 (KF8, version=8)
        // [1..T]       KF8 text records
        // [T+1]        NULL padding
        // [T+2..T+I+1] Image records
        // [...]        FONT records (embedded fonts, issue #18)
        // [...]        Fragment INDX
        // [...]        Skeleton INDX
        // [...]        NCX INDX
        // [...]        FDST
        // [...]        DATP
        // [...]        FLIS
        // [...]        FCIS
        // [...]        [SRCS]
        // [...]        [CMET]
        // [...]        EOF
        // [HD container if enabled]
        let kf8_text_count = kf8_section.text_records.len();
        let kf8_null_pad = kf8_text_count + 1;
        // First-resource pointer: the firmware resolves kindle:embed
        // indices relative to this record, so it must point at the start
        // of the resource block (images first, then fonts) whenever either
        // exists.
        let kf8_first_image = if num_image_records + num_font_records > 0 {
            kf8_null_pad + 1
        } else {
            0xFFFFFFFF
        };
        let kf8_fragment_start = kf8_null_pad + 1 + num_image_records + num_font_records;
        // CNCX records sit between fragment INDX and skeleton INDX so Kindle
        // firmware can resolve the fragment selectors referenced by the
        // fragment index header (num_of_cncx + walk via PDB record table).
        let kf8_skeleton_start =
            kf8_fragment_start + kf8_section.fragment_indx.len() + kf8_section.cncx_records.len();
        let kf8_ncx_start = kf8_skeleton_start + kf8_section.skeleton_indx.len();
        let kf8_fdst_idx =
            kf8_ncx_start + kf8_section.ncx_indx.len() + kf8_section.ncx_cncx_records.len();
        // Record order must match kindlegen: FDST, FLIS, FCIS, DATP, EOF
        let kf8_flis_idx = kf8_fdst_idx + 1;
        let kf8_fcis_idx = kf8_flis_idx + 1;
        let _kf8_datp_idx = kf8_fcis_idx + 1; // record still emitted; pointer NULLed
        let kf8_srcs_idx = if srcs_record.is_some() {
            Some(kf8_fcis_idx + 1)
        } else {
            None
        };
        // +2 skips the NULL pad record (text_count+1=NULL, +2=first INDX)
        let kf8_first_nonbook = kf8_text_count + 2;

        // HD container. Only worth emitting when at least one image has a
        // full-resolution original the LD pool does not already hold; a
        // container of nothing but placeholders is dead weight, and kindlegen
        // omits it entirely in that case (none of the parity fixtures have
        // one).
        let hd_container: Option<HdContainer> = if hd_images && !hd_originals.is_empty() {
            eprintln!("Building HD image container (CONT/CRES)...");
            Some(build_hd_container(opf, &image_records, &hd_originals))
        } else {
            None
        };
        let hd_record_count = hd_container
            .as_ref()
            .map_or(0, |hd| hd.total_record_count());
        let hd_geometry_string: Option<String> =
            hd_container.as_ref().map(|hd| hd.geometry_string());

        let total_records = 1 + kf8_text_count + 1 + num_image_records + num_font_records
            + kf8_section.fragment_indx.len()
            + kf8_section.cncx_records.len()
            + kf8_section.skeleton_indx.len()
            + kf8_section.ncx_indx.len()
            + kf8_section.ncx_cncx_records.len()
            + 1 + 1 + 1 + 1  // FDST + DATP + FLIS + FCIS
            + num_optional + 1  // [SRCS] + [CMET] + EOF
            + hd_record_count;

        // Build KF8 record 0
        let kf8_record0 = build_kf8_record0(
            opf,
            kf8_section.text_length,
            kf8_text_count,
            kf8_first_nonbook,
            kf8_fdst_idx,
            kf8_section.flow_count,
            kf8_skeleton_start,
            kf8_fragment_start,
            kf8_ncx_start,
            // DATP pointer is NULL: a stub DATP (sized for a 1-record
            // comic) makes the firmware crash to a white page when it tries
            // to advance past text record 0 in a multi-record book. Calibre
            // emits no DATP and renders fine; the device builds positions
            // from the per-record TBS instead. The (now-orphan) record is
            // still written but never referenced. (issue #15)
            0xFFFFFFFF_usize,
            kf8_flis_idx,
            kf8_fcis_idx,
            no_compress,
            cover_offset,
            thumb_offset,
            kf8_thumb_uri.as_deref(),
            fixed_layout.as_ref(),
            kf8_first_image,
            creator_tag,
            kf8_srcs_idx,
            hd_geometry_string.as_deref(),
            total_records,
            doc_type,
            // EXTH 125: real count of resource records in this section
            (num_image_records + num_font_records) as u32,
        );

        let kf8_flis_rec = build_flis();
        let kf8_fcis_rec = build_fcis(kf8_section.text_length, kf8_section.flow_count);
        let eof = build_eof();
        let null_pad_rec = vec![0x00u8, 0x00u8]; // 2-byte NULL pad (matches KCC)

        // Assemble KF8-only records
        let mut all_records: Vec<Vec<u8>> = Vec::new();
        all_records.push(kf8_record0);
        all_records.extend(kf8_section.text_records);
        all_records.push(null_pad_rec);
        all_records.extend(image_records);
        all_records.extend(font_records);
        all_records.extend(kf8_section.fragment_indx);
        all_records.extend(kf8_section.cncx_records);
        all_records.extend(kf8_section.skeleton_indx);
        all_records.extend(kf8_section.ncx_indx);
        all_records.extend(kf8_section.ncx_cncx_records);
        all_records.push(kf8_section.fdst);
        // Order must match kindlegen: FLIS, FCIS, DATP (not DATP first)
        all_records.push(kf8_flis_rec);
        all_records.push(kf8_fcis_rec);
        all_records.push(kf8_section.datp);
        if let Some(srcs) = srcs_record {
            all_records.push(srcs);
        }
        if let Some(cmet) = cmet_record {
            all_records.push(cmet);
        }
        all_records.push(eof);

        if let Some(hd) = hd_container {
            all_records.extend(hd.into_records());
        }

        let hd_str = if hd_record_count > 0 {
            format!(", HD: {}", hd_record_count)
        } else {
            String::new()
        };
        eprintln!("KF8-only: {} total records{}", all_records.len(), hd_str,);

        let palmdb = build_palmdb(title, &all_records)?;
        std::fs::write(output_path, &palmdb)?;
        eprintln!("Wrote {} ({} bytes)", output_path.display(), palmdb.len());
    } else {
        // --- Dual KF7+KF8 format ---

        // Build the KF7 text content. This resolves internal links to
        // `filepos` byte offsets, rewrites image src attributes to recindex
        // references, and drops KF8-only stylesheet links — all per spine
        // document, because the last two change byte lengths and doing them
        // afterwards would invalidate the link offsets. (`kindle:flow:` is a
        // KF8 URI scheme and the KF7 stream carries no flows, so a MOBI6
        // renderer has nothing to resolve it against. It reached every
        // --legacy-mobi comic, whose whole reason for existing is the old
        // devices that would have to parse it (issue #33).)
        eprintln!("Building KF7 text content...");
        let recindex_lookup = build_recindex_lookup(&href_to_recindex, &opf.spine_items);
        let kf7_text = build_text_content(opf, false, &recindex_lookup);

        // Build KF7 text records
        let (text_records, text_length) = if no_compress {
            eprintln!("Splitting KF7 text into uncompressed records...");
            let result = split_text_uncompressed(&kf7_text.bytes);
            eprintln!(
                "Split KF7 text into {} uncompressed records ({} bytes)",
                result.0.len(),
                result.1
            );
            result
        } else {
            eprintln!("Compressing KF7 text...");
            let result = compress_text(&kf7_text.bytes);
            eprintln!(
                "Compressed KF7 text into {} records ({} bytes uncompressed)",
                result.0.len(),
                result.1
            );
            result
        };

        // The MOBI6 half's own table of contents. kindlegen writes this index
        // after the text; without it a reader that only understands MOBI6 gets
        // no TOC even though the KF8 half has one. Entries address the KF7
        // blob by absolute offset, which `build_text_content` just recorded.
        let kf7_ncx_entries = build_book_ncx_entries(&nav_points, &kf7_text);
        let (kf7_ncx_records, kf7_ncx_cncx_records) =
            crate::kf8::build_kf7_ncx_indx(&kf7_ncx_entries);
        let kf7_ncx_record_count = kf7_ncx_records.len() + kf7_ncx_cncx_records.len();

        // --- KF7 Section record layout ---
        let kf7_first_non_book = text_records.len() + 1;
        // Points at the resource block (images, then fonts) so kindle:embed
        // indices resolve; see the KF8-only comment above.
        let kf7_first_image = if num_image_records + num_font_records > 0 {
            text_records.len() + 1
        } else {
            0xFFFFFFFF
        };
        let kf7_ncx_index_record = if kf7_ncx_records.is_empty() {
            None
        } else {
            Some(text_records.len() + 1 + num_image_records + num_font_records)
        };
        if let Some(idx) = kf7_ncx_index_record {
            eprintln!(
                "KF7 NCX: {} entries at record {} ({} records)",
                kf7_ncx_entries.len(),
                idx,
                kf7_ncx_record_count
            );
        }
        let kf7_flis =
            text_records.len() + 1 + num_image_records + num_font_records + kf7_ncx_record_count;
        let kf7_fcis = kf7_flis + 1;
        let kf7_srcs_idx = if srcs_record.is_some() {
            Some(kf7_fcis + 1)
        } else {
            None
        };

        let boundary_idx = 1
            + text_records.len()
            + num_image_records
            + num_font_records
            + kf7_ncx_record_count
            + 2
            + num_optional;
        let kf8_record0_global = boundary_idx + 1;
        let kf7_total = 1
            + text_records.len()
            + num_image_records
            + num_font_records
            + kf7_ncx_record_count
            + 2
            + num_optional;

        // --- KF8 Section record layout (KF8-relative indices) ---
        let kf8_text_count = kf8_section.text_records.len();
        let kf8_null_pad = kf8_text_count + 1;
        let kf8_fragment_start = kf8_null_pad + 1;
        // CNCX records follow the fragment INDX and precede the skeleton INDX
        // so the Kindle firmware can walk the PDB record table to resolve the
        // CNCX references made by the fragment index header.
        let kf8_skeleton_start =
            kf8_fragment_start + kf8_section.fragment_indx.len() + kf8_section.cncx_records.len();
        let kf8_ncx_start = kf8_skeleton_start + kf8_section.skeleton_indx.len();
        let kf8_fdst_idx =
            kf8_ncx_start + kf8_section.ncx_indx.len() + kf8_section.ncx_cncx_records.len();
        // Record order must match kindlegen: FDST, FLIS, FCIS, DATP, EOF
        let kf8_flis_idx = kf8_fdst_idx + 1;
        let kf8_fcis_idx = kf8_flis_idx + 1;
        let _kf8_datp_idx = kf8_fcis_idx + 1; // record still emitted; pointer NULLed
        // +2 skips the NULL pad record (text_count+1=NULL, +2=first INDX)
        let kf8_first_nonbook = kf8_text_count + 2;

        // HD container. Only worth emitting when at least one image has a
        // full-resolution original the LD pool does not already hold; a
        // container of nothing but placeholders is dead weight, and kindlegen
        // omits it entirely in that case (none of the parity fixtures have
        // one).
        let hd_container: Option<HdContainer> = if hd_images && !hd_originals.is_empty() {
            eprintln!("Building HD image container (CONT/CRES)...");
            Some(build_hd_container(opf, &image_records, &hd_originals))
        } else {
            None
        };
        let hd_record_count = hd_container
            .as_ref()
            .map_or(0, |hd| hd.total_record_count());
        let hd_geometry_string: Option<String> =
            hd_container.as_ref().map(|hd| hd.geometry_string());

        let total_global_records = kf7_total + 1 + 1 + kf8_text_count + 1
            + kf8_section.fragment_indx.len()
            + kf8_section.cncx_records.len()
            + kf8_section.skeleton_indx.len()
            + kf8_section.ncx_indx.len()
            + kf8_section.ncx_cncx_records.len()
            + 1 + 1 + 3  // FDST + DATP + FLIS + FCIS + EOF
            + hd_record_count;

        // Build KF7 record 0 (version=6, with EXTH 121 pointing to KF8 record 0)
        let empty_chars: HashSet<u32> = HashSet::new();
        let kf7_record0 = build_record0(
            opf,
            text_length,
            text_records.len(),
            kf7_first_non_book,
            0xFFFFFFFF_usize, // orth_index (no dict in KF7 book mode)
            0xFFFFFFFF_usize, // infl_index (no dict)
            0xFFFFFFFF_usize, // index_names (no dict)
            total_global_records,
            kf7_flis,
            kf7_fcis,
            no_compress,
            &empty_chars,
            false,
            kf7_first_image,
            cover_offset,
            thumb_offset,
            kf8_thumb_uri.as_deref(),
            fixed_layout.as_ref(),
            Some(6),
            Some(kf8_record0_global as u32),
            kf7_srcs_idx,
            hd_geometry_string.as_deref(),
            creator_tag,
            doc_type,
            // EXTH 125: resources live in the KF7 section of a dual file
            (num_image_records + num_font_records) as u32,
            None,                 // books keep PalmDOC; huffdic is a dictionary option
            None,                 // books and comics are never huffdic, so no DATP
            kf7_ncx_index_record, // the MOBI6 half's own TOC index
        );

        // Build KF8 record 0 (version=8, KF8-relative indices)
        let kf8_record0 = build_kf8_record0(
            opf,
            kf8_section.text_length,
            kf8_text_count,
            kf8_first_nonbook,
            kf8_fdst_idx,
            kf8_section.flow_count,
            kf8_skeleton_start,
            kf8_fragment_start,
            kf8_ncx_start,
            // DATP pointer is NULL: a stub DATP (sized for a 1-record
            // comic) makes the firmware crash to a white page when it tries
            // to advance past text record 0 in a multi-record book. Calibre
            // emits no DATP and renders fine; the device builds positions
            // from the per-record TBS instead. The (now-orphan) record is
            // still written but never referenced. (issue #15)
            0xFFFFFFFF_usize,
            kf8_flis_idx,
            kf8_fcis_idx,
            no_compress,
            cover_offset,
            thumb_offset,
            kf8_thumb_uri.as_deref(),
            fixed_layout.as_ref(),
            kf8_fdst_idx, // KF8 first_image = fdst_idx (matches KCC/kindlegen)
            creator_tag,
            None, // no SRCS in KF8 section of dual format
            None, // no HD geometry in KF8 section of dual format
            0,    // total_records not used for KF8 section in dual format
            doc_type,
            // EXTH 125 is 0 in the KF8 section of a dual file: the resource
            // records live in the KF7 section (kindlegen does the same).
            0,
        );

        // Build FLIS/FCIS/EOF for both sections
        let kf7_flis_rec = build_flis();
        let kf7_fcis_rec = build_fcis(text_length, 1); // KF7: 1 flow
        let kf8_flis_rec = build_flis();
        let kf8_fcis_rec = build_fcis(kf8_section.text_length, kf8_section.flow_count);
        let eof = build_eof();
        let boundary_rec = b"BOUNDARY".to_vec();
        let null_pad_rec = vec![0x00u8, 0x00u8]; // 2-byte NULL pad (matches KCC)

        // Assemble all records
        let mut all_records: Vec<Vec<u8>> = Vec::new();

        // KF7 section
        all_records.push(kf7_record0);
        all_records.extend(text_records);
        all_records.extend(image_records);
        all_records.extend(font_records);
        all_records.extend(kf7_ncx_records);
        all_records.extend(kf7_ncx_cncx_records);
        all_records.push(kf7_flis_rec);
        all_records.push(kf7_fcis_rec);
        if let Some(srcs) = srcs_record {
            all_records.push(srcs);
        }
        if let Some(cmet) = cmet_record {
            all_records.push(cmet);
        }

        // Boundary
        all_records.push(boundary_rec);

        // KF8 section
        all_records.push(kf8_record0);
        all_records.extend(kf8_section.text_records);
        all_records.push(null_pad_rec);
        all_records.extend(kf8_section.fragment_indx);
        all_records.extend(kf8_section.cncx_records);
        all_records.extend(kf8_section.skeleton_indx);
        all_records.extend(kf8_section.ncx_indx);
        all_records.extend(kf8_section.ncx_cncx_records);
        all_records.push(kf8_section.fdst);
        // Order must match kindlegen: FLIS, FCIS, DATP (not DATP first)
        all_records.push(kf8_flis_rec);
        all_records.push(kf8_fcis_rec);
        all_records.push(kf8_section.datp);
        all_records.push(eof);

        // HD image container
        if let Some(hd) = hd_container {
            all_records.extend(hd.into_records());
        }

        let hd_str = if hd_record_count > 0 {
            format!(", HD: {}", hd_record_count)
        } else {
            String::new()
        };
        eprintln!(
            "Dual format: {} total records (KF7: {}, boundary: 1, KF8: {}{})",
            all_records.len(),
            kf7_total,
            all_records.len() - kf7_total - 1 - hd_record_count,
            hd_str,
        );

        let palmdb = build_palmdb(title, &all_records)?;
        std::fs::write(output_path, &palmdb)?;
        eprintln!("Wrote {} ({} bytes)", output_path.display(), palmdb.len());
    }

    Ok(())
}

// --- HD Image Container (CONT/CRES) support ---

/// Represents the HD image container that goes after the KF8 section.
///
/// Record layout:
///   BOUNDARY (8 bytes)
///   CONT (header with EXTH-like metadata)
///   CRES/placeholder records (one per image)
///   kindle:embed list record
///   CONTBOUNDARY marker (12 bytes)
///   EOF marker (4 bytes)
struct HdContainer {
    /// The CONT header record
    cont_record: Vec<u8>,
    /// CRES records (actual HD images) or placeholder records (0xA0A0A0A0)
    cres_records: Vec<Vec<u8>>,
    /// kindle:embed list record (pipe-delimited kindle:embed URLs for HD images)
    kindle_embed_list: Vec<u8>,
    /// Maximum image width across all HD images
    max_width: u32,
    /// Maximum image height across all HD images
    max_height: u32,
    /// Total number of CRES/placeholder slots
    num_cres_slots: usize,
}

impl HdContainer {
    /// Total number of PalmDB records this container adds.
    /// BOUNDARY + CONT + CRES slots + kindle:embed list + CONTBOUNDARY + EOF
    fn total_record_count(&self) -> usize {
        1 + 1 + self.cres_records.len() + 1 + 1 + 1
    }

    /// Build the EXTH 536 geometry string: "WxH:start-end|"
    /// start and end are 0-based indices covering the CRES/placeholder slots,
    /// the kindle:embed list, and the CONTBOUNDARY record.
    fn geometry_string(&self) -> String {
        // end index = num_cres_slots + 1 (kindle:embed list) + 1 (CONTBOUNDARY)
        let end = self.num_cres_slots + 2;
        format!("{}x{}:0-{}|", self.max_width, self.max_height, end)
    }

    /// Convert into a flat list of PalmDB records in order.
    fn into_records(self) -> Vec<Vec<u8>> {
        let mut records = Vec::with_capacity(self.total_record_count());
        records.push(b"BOUNDARY".to_vec());
        records.push(self.cont_record);
        records.extend(self.cres_records);
        records.push(self.kindle_embed_list);
        records.push(b"CONTBOUNDARY".to_vec());
        records.push(vec![0xE9, 0x8E, 0x0D, 0x0A]); // EOF
        records
    }
}

/// Build the HD image container for a book MOBI.
///
/// Every LD image gets a slot, but a slot only holds a real CRES record when
/// there is genuinely a better copy to ship: `hd_originals` maps an LD record
/// index to the full-resolution original of an image whose LD record had to be
/// re-encoded down to `LD_IMAGE_MAX_BYTES`. Every other slot is a 4-byte
/// placeholder (0xA0A0A0A0). Storing a CRES for images the LD pool already
/// holds at full resolution only duplicates bytes: on the issue #25 EPUB that
/// was 52 redundant copies and 2.3 MB. kindlegen makes the same choice, 18
/// CRES records and 33 placeholders for that book.
///
/// The synthetic library thumbnail appended at the end of the LD pool never
/// appears in `hd_originals`, so it lands on the placeholder path.
fn build_hd_container(
    opf: &OPFData,
    image_records: &[Vec<u8>],
    hd_originals: &std::collections::HashMap<usize, Vec<u8>>,
) -> HdContainer {
    let title = if opf.title.is_empty() {
        "Book"
    } else {
        &opf.title
    };
    let num_images = image_records.len();

    let mut cres_records: Vec<Vec<u8>> = Vec::new();
    let mut hd_image_count: u32 = 0;
    let mut max_width: u32 = 0;
    let mut max_height: u32 = 0;
    let mut kindle_embed_parts: Vec<String> = Vec::new();

    for idx in 0..num_images {
        let Some(img_data) = hd_originals.get(&idx) else {
            // Nothing better than the LD record exists - use placeholder
            cres_records.push(vec![0xA0, 0xA0, 0xA0, 0xA0]);
            continue;
        };
        if img_data.is_empty() {
            cres_records.push(vec![0xA0, 0xA0, 0xA0, 0xA0]);
            continue;
        }

        // Check image dimensions
        let dims = get_image_dimensions(img_data);

        if let Some((w, h)) = dims {
            // Include as HD image: CRES header (12 bytes) + image data
            let mut cres = Vec::with_capacity(12 + img_data.len());
            cres.extend_from_slice(b"CRES");
            cres.extend_from_slice(&0u32.to_be_bytes()); // reserved
            cres.extend_from_slice(&12u32.to_be_bytes()); // offset to image data
            cres.extend_from_slice(img_data);
            cres_records.push(cres);

            hd_image_count += 1;
            if w > max_width {
                max_width = w;
            }
            if h > max_height {
                max_height = h;
            }

            // Build kindle:embed reference for this HD image
            // recindex is 1-based
            let recindex = idx + 1;
            let embed_ref = format!(
                "kindle:embed:{}?mime=image/jpg",
                encode_kindle_embed_base32(recindex)
            );
            kindle_embed_parts.push(embed_ref);
        } else {
            // Can't determine dimensions (not JPEG/PNG) - use placeholder
            cres_records.push(vec![0xA0, 0xA0, 0xA0, 0xA0]);
        }
    }

    // Build the kindle:embed list record (pipe-delimited, trailing pipe)
    let kindle_embed_list = if kindle_embed_parts.is_empty() {
        Vec::new()
    } else {
        let mut list_str = kindle_embed_parts.join("|");
        list_str.push('|');
        list_str.into_bytes()
    };

    // Build the CONT header record
    let cont_record = build_cont_record(
        title,
        &opf.author,
        num_images,
        hd_image_count,
        max_width,
        max_height,
    );

    eprintln!(
        "HD container: {} image slots, {} HD images, max {}x{}",
        num_images, hd_image_count, max_width, max_height,
    );

    HdContainer {
        cont_record,
        cres_records,
        kindle_embed_list,
        max_width,
        max_height,
        num_cres_slots: num_images,
    }
}

/// Build the CONT record (HD container header).
///
/// Structure (48-byte header + EXTH block + padded title):
///   0: "CONT" magic
///   4: total record length (u32 BE)
///   8: (version << 16) | total_records_in_container (u32 BE)
///   12: encoding (65001 = UTF-8)
///   16: 0
///   20: 1
///   24: num_cres_slots (number of CRES/placeholder records)
///   28: num_hd_images (number of actual HD images)
///   32: kindle_embed_list_index (CONT-relative index of kindle:embed list record)
///   36: 1
///   40: EXTH_offset (offset where EXTH starts in this record, always 216 after padding)
///   44: title_length
///   48: EXTH block
///   48+exth_len: padded title
fn build_cont_record(
    title: &str,
    _author: &str,
    num_cres_slots: usize,
    num_hd_images: u32,
    max_width: u32,
    max_height: u32,
) -> Vec<u8> {
    // CONT-relative index of the kindle:embed list record:
    // CONT is record 0, CRES slots are records 1..num_cres_slots, kindle:embed = num_cres_slots + 1
    let kindle_embed_index = num_cres_slots + 1;

    // Total records in the container (CRES slots + kindle:embed list + CONTBOUNDARY)
    // The version/count field at offset 8 encodes (1 << 16) | total_count
    // where total_count includes all records from CONT itself through CONTBOUNDARY + EOF
    // Observed: kindlegen uses count = num_cres_slots + 3 (kindle:embed + CONTBOUNDARY + EOF?)
    let container_total = num_cres_slots + 3;

    // Build CONT EXTH block
    let mut exth_records: Vec<Vec<u8>> = vec![
        exth::exth_record(125, &4u32.to_be_bytes()),
        exth::exth_record(204, &202u32.to_be_bytes()), // creator platform
        exth::exth_record(205, &0u32.to_be_bytes()),   // major
        exth::exth_record(206, &1u32.to_be_bytes()),   // minor
        exth::exth_record(
            535,
            format!("kindling-{}", env!("CARGO_PKG_VERSION")).as_bytes(),
        ),
        exth::exth_record(207, &0u32.to_be_bytes()), // build
        exth::exth_record(539, b"application/image"), // container MIME
    ];
    let dims_str = format!("{}x{}", max_width, max_height);
    exth_records.push(exth::exth_record(538, dims_str.as_bytes())); // HD dimensions
    // EXTH 542 - content hash (4 bytes from MD5 of title)
    let title_bytes = if title.is_empty() {
        b"Book".to_vec()
    } else {
        title.as_bytes().to_vec()
    };
    let title_hash = md5_simple(&title_bytes);
    exth_records.push(exth::exth_record(542, &title_hash[..4]));
    exth_records.push(exth::exth_record(543, b"HD_CONTAINER")); // container type

    let exth_record_data: Vec<u8> = exth_records
        .iter()
        .flat_map(|r| r.iter().copied())
        .collect();
    let exth_length = 12 + exth_record_data.len();
    let exth_padding = (4 - (exth_length % 4)) % 4;
    let exth_padded_length = exth_length + exth_padding;

    let mut exth_block = Vec::with_capacity(exth_padded_length);
    exth_block.extend_from_slice(b"EXTH");
    exth_block.extend_from_slice(&(exth_padded_length as u32).to_be_bytes());
    exth_block.extend_from_slice(&(exth_records.len() as u32).to_be_bytes());
    exth_block.extend_from_slice(&exth_record_data);
    exth_block.extend_from_slice(&vec![0u8; exth_padding]);

    // Compute title padding
    let title_raw = title.as_bytes();
    let title_len = title_raw.len();

    // The EXTH offset field at offset 40 is the total size of header(48) + exth + padded_title area.
    // In kindlegen this was 216, which equals 48 (header) + 168 (EXTH).
    // The title follows the EXTH and is padded with zeros to fill out the record.
    let header_size = 48;
    let exth_offset = header_size + exth_block.len();

    // Total record size: header + EXTH + title + padding to fill nicely
    // We want the title area to be padded to at least a reasonable size
    let title_area_size = std::cmp::max(256, title_len.div_ceil(4) * 4);
    let total_size = header_size + exth_block.len() + title_area_size;

    // Build the 48-byte header
    let mut record = Vec::with_capacity(total_size);
    record.extend_from_slice(b"CONT");
    record.extend_from_slice(&(total_size as u32).to_be_bytes());
    record.extend_from_slice(&((1u32 << 16) | container_total as u32).to_be_bytes());
    record.extend_from_slice(&65001u32.to_be_bytes()); // UTF-8
    record.extend_from_slice(&0u32.to_be_bytes()); // offset 16: 0
    record.extend_from_slice(&1u32.to_be_bytes()); // offset 20: 1
    record.extend_from_slice(&(num_cres_slots as u32).to_be_bytes()); // offset 24
    record.extend_from_slice(&num_hd_images.to_be_bytes()); // offset 28
    record.extend_from_slice(&(kindle_embed_index as u32).to_be_bytes()); // offset 32
    record.extend_from_slice(&1u32.to_be_bytes()); // offset 36: 1
    record.extend_from_slice(&(exth_offset as u32).to_be_bytes()); // offset 40
    record.extend_from_slice(&(title_len as u32).to_be_bytes()); // offset 44

    // EXTH block
    record.extend_from_slice(&exth_block);

    // Padded title
    record.extend_from_slice(title_raw);
    while record.len() < total_size {
        record.push(0x00);
    }

    record
}

/// Encode a 1-based record index as base-32 for kindle:embed URLs.
/// Uses digits 0-9 and uppercase A-V (32 characters), 4 chars zero-padded.
fn encode_kindle_embed_base32(recindex: usize) -> String {
    const CHARS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";
    let mut result = [b'0'; 4];
    let mut v = recindex;
    for i in (0..4).rev() {
        result[i] = CHARS[v % 32];
        v /= 32;
    }
    String::from_utf8(result.to_vec()).unwrap()
}

/// Hard ceiling on a single LD (low-definition) image record, in bytes.
///
/// The Kindle renderer decodes an image record into a fixed-size buffer and a
/// record larger than this kills the reader app mid-book rather than failing
/// gracefully (issue #25: the reader closed on the page before the first
/// 151 KB JPEG). kindlegen enforces exactly this limit: on the issue #25 EPUB
/// it left the 130,484-byte image alone and re-encoded all 18 images above
/// 131,072 bytes, moving each original into the HD container.
pub(crate) const LD_IMAGE_MAX_BYTES: usize = 128 * 1024;

/// JFIF density written into every JPEG kindling encodes itself.
///
/// Source images get their APP0 units byte patched from 0 (aspect ratio) to 1
/// (DPI) on the way in, but anything kindling re-encodes goes back out through
/// the `image` crate, whose default is `PixelAspectRatio`. That silently threw
/// the patch away for re-encoded covers and for every generated thumbnail.
/// kindlegen writes units=1 with a 1x1 density on the images it generates, so
/// match it exactly rather than inventing a DPI figure.
const JFIF_DPI: image::codecs::jpeg::PixelDensity = image::codecs::jpeg::PixelDensity {
    density: (1, 1),
    unit: image::codecs::jpeg::PixelDensityUnit::Inches,
};

/// The default quality the cap re-encodes at when the caller has no setting of
/// its own. The book and dictionary paths take images as they find them, so
/// there is no user-requested quality to honor there.
pub(crate) const LD_DEFAULT_QUALITY: u8 = 85;

/// The lowest quality the cap will grind an image down to before it gives up on
/// quality and starts halving geometry instead.
const LD_QUALITY_FLOOR: u8 = 25;

/// What the 128 KB cap did to one image.
///
/// The point of returning this rather than bare bytes is that the caller can
/// say so. An image silently re-encoded from quality 100 to quality 35, or
/// silently halved to a quarter of its area, used to leave no trace anywhere in
/// the output (issue #38).
pub(crate) struct LdFit {
    pub data: Vec<u8>,
    /// The quality it actually came out at, which is not necessarily the one
    /// that was asked for.
    pub quality: u8,
    /// Set only when quality alone could not get under the cap and the
    /// geometry had to shrink too.
    pub scaled_to: Option<(u32, u32)>,
}

impl LdFit {
    /// A one-line description of what happened, for the caller to print next to
    /// whatever it calls the image.
    pub fn describe(&self, requested: u8) -> String {
        let mut s = format!(
            "over {} KB, re-encoded at quality {}",
            LD_IMAGE_MAX_BYTES / 1024,
            self.quality
        );
        if self.quality != requested {
            s.push_str(&format!(" instead of {}", requested));
        }
        if let Some((w, h)) = self.scaled_to {
            s.push_str(&format!(" and scaled down to {}x{}", w, h));
        }
        s
    }
}

/// The quality rungs to try, highest first, for a caller that asked for
/// `requested`.
///
/// The walk used to start at a hardcoded 85 no matter what, so `--jpeg-quality
/// 100` on a page one byte over the cap dropped straight to 85 when 99 would
/// have fit, and everything above 85 was unreachable. Starting at the requested
/// quality fixes that; the rungs below it are unchanged, so the default of 85
/// walks exactly as it always did.
fn quality_ladder(requested: u8) -> Vec<u8> {
    let requested = requested.clamp(LD_QUALITY_FLOOR, 100);
    let mut rungs = vec![requested];
    rungs.extend(
        [95u8, 90, 85, 75, 65, 55, 45, 35, LD_QUALITY_FLOOR]
            .into_iter()
            .filter(|&q| q < requested),
    );
    rungs
}

/// Re-encode an oversized image so it fits `LD_IMAGE_MAX_BYTES`.
///
/// Returns `None` when `data` already fits or cannot be decoded, in which case
/// the caller keeps the original bytes. Dimensions are preserved wherever
/// quality alone can get under the cap, matching kindlegen (a 596x800 / 180 KB
/// source comes back 596x800 / 107 KB). The full-resolution original belongs in
/// the HD container so a high-DPI device still gets the good copy.
///
/// `requested_quality` is the quality the caller wanted, and the walk starts
/// there rather than at a fixed rung. Pass `LD_DEFAULT_QUALITY` when there is
/// no user setting to honor.
pub(crate) fn fit_ld_image(data: &[u8], requested_quality: u8) -> Option<LdFit> {
    if data.len() <= LD_IMAGE_MAX_BYTES {
        return None;
    }
    let img = image::load_from_memory(data).ok()?;
    encode_jpeg_within_cap(img, requested_quality)
}

/// Re-encode a PNG cover as JPEG before it becomes an image record.
///
/// The device's full-screen back-cover view renders a PNG cover record as a
/// blank page, even when the PNG is opaque. The same pixels encoded as JPEG
/// display, so every PNG cover is transcoded rather than only palette or
/// transparent ones. Returns `None` for JPEGs and anything that is not a
/// decodable PNG, leaving those records byte-identical.
pub(crate) fn normalize_cover_image(data: &[u8]) -> Option<Vec<u8>> {
    if !data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let img = image::load_from_memory(data).ok()?;
    encode_jpeg_within_cap(img, LD_DEFAULT_QUALITY).map(|fit| fit.data)
}

/// Encode a decoded image as a JPEG record that fits the LD cap, scaling only
/// when quality alone cannot get there.
fn encode_jpeg_within_cap(img: image::DynamicImage, requested_quality: u8) -> Option<LdFit> {
    // Alpha cannot survive the JPEG re-encode; flatten onto white so a
    // transparent PNG does not come back with a black background. The shared
    // helper covers every alpha-bearing color type, including the 16-bit ones
    // the old two-variant match missed.
    let flattened = crate::comic::flatten_alpha_onto_white(img);
    // Walk quality down from what the caller asked for until it fits. The floor
    // keeps a pathological source from being ground into mush.
    let ladder = quality_ladder(requested_quality);
    for &quality in &ladder {
        if let Some(data) = encode_under_cap(&flattened, quality) {
            return Some(LdFit {
                data,
                quality,
                scaled_to: None,
            });
        }
    }
    // Quality alone was not enough (very large or very noisy source). Halve
    // the geometry until it fits: a smaller page still renders, an oversized
    // record closes the reader.
    let (mut w, mut h) = (flattened.width(), flattened.height());
    while w > 64 && h > 64 {
        w /= 2;
        h /= 2;
        let scaled = flattened.resize(w, h, image::imageops::FilterType::Lanczos3);
        for &quality in &ladder {
            if let Some(data) = encode_under_cap(&scaled, quality) {
                return Some(LdFit {
                    data,
                    quality,
                    scaled_to: Some((w, h)),
                });
            }
        }
    }
    None
}

/// JPEG-encode `img` at `quality`, returning it only if it fits the LD cap.
fn encode_under_cap(img: &image::DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let mut buf: Vec<u8> = Vec::with_capacity(LD_IMAGE_MAX_BYTES);
    {
        let cursor = std::io::Cursor::new(&mut buf);
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(cursor, quality);
        // The encoder defaults to PixelAspectRatio (JFIF units=0), which would
        // silently undo the units=1 patch applied to the source bytes above.
        encoder.set_pixel_density(JFIF_DPI);
        img.write_with_encoder(encoder).ok()?;
    }
    (buf.len() <= LD_IMAGE_MAX_BYTES).then_some(buf)
}

/// Downscale an image to a library-thumbnail sized JPEG.
///
/// Produces a height-240 JPEG, the height kindlegen and all five store MOBI
/// dictionaries use (their widths are 150-180 for the covers in hand). The
/// aspect ratio is preserved and the image is fit inside the bounding box.
///
/// Returns None if the input cannot be decoded; the caller should fall back
/// to emitting no thumbnail rather than failing the build.
/// Minimal base-32 encoding of a size, digits `0-9A-V`, no leading zeroes.
///
/// This is the form kindlegen uses in a RESC descriptor: the probe builds
/// encode their manifest lengths 280, 284, 308, 316, 332 and 366 as `8O`, `8S`,
/// `9K`, `9S`, `AC` and `BE`.
fn encode_resc_size(mut value: usize) -> String {
    const DIGITS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";
    let mut digits = Vec::new();
    loop {
        digits.push(DIGITS[value % 32]);
        value /= 32;
        if value == 0 {
            break;
        }
    }
    digits.reverse();
    String::from_utf8(digits).expect("base-32 digits are ASCII")
}

/// Build the RESC resource record kindlegen writes for every dictionary.
///
/// The layout is a 16-byte header (`RESC`, header length 0x10, one entry, then
/// the descriptor length), a `size=<base32>&version=1&type=1` descriptor, and
/// an OPF-like manifest of the spine, padded to 4112 bytes. The descriptor's
/// size is the manifest length in base 32, not decimal, and the manifest names
/// the cover item when the OPF does. kindlegen points its header's first-image
/// word and EXTH 202/125 at this record, so its position is load-bearing.
pub(crate) fn build_resc_record(opf: &OPFData, cover_href: Option<&str>) -> Vec<u8> {
    // `meta name="cover"` names a manifest item id, and kindlegen copies that
    // id verbatim (probe: content="cov" for the item with id cov).
    let cover_id = cover_href.and_then(|href| {
        opf.manifest
            .iter()
            .find(|(_, (item_href, _))| item_href.as_str() == href)
            .map(|(id, _)| id.as_str())
    });

    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><metadata version=\"2.0\" \
         unique-identifier=\"uid\" xmlns=\"http://www.idpf.org/2007/opf\">\
         <dc-metadata xmlns:dc=\"http://purl.org/metadata/dublin_core\"></dc-metadata>",
    );
    if let Some(id) = cover_id {
        xml.push_str("<meta name=\"cover\" content=\"");
        xml.push_str(id);
        xml.push_str("\"/>");
    }
    xml.push_str("<x-metadata></x-metadata></metadata><spine>");
    for (index, (id, _href)) in opf.spine_items.iter().enumerate() {
        // Only the first itemref carries a skeleton id; kindlegen leaves the
        // rest to be numbered implicitly.
        if index == 0 {
            xml.push_str(&format!("<itemref idref=\"{id}\" skelid=\"0\"/>"));
        } else {
            xml.push_str(&format!("<itemref idref=\"{id}\"/>"));
        }
    }
    xml.push_str("</spine>");

    let descriptor = format!("size={}&version=1&type=1", encode_resc_size(xml.len()));
    let needed = 16 + descriptor.len() + xml.len();
    // kindlegen writes the record in a fixed 4112-byte block. The manifest
    // never approaches that, but honour a larger one rather than truncating.
    let record_len = needed.max(4112);
    let mut record = Vec::with_capacity(record_len);
    record.extend_from_slice(b"RESC");
    record.extend_from_slice(&0x10u32.to_be_bytes());
    record.extend_from_slice(&1u32.to_be_bytes());
    record.extend_from_slice(&(descriptor.len() as u32).to_be_bytes());
    record.extend_from_slice(descriptor.as_bytes());
    record.extend_from_slice(xml.as_bytes());
    record.resize(record_len, 0);
    record
}

pub(crate) fn build_thumbnail_record(cover_bytes: &[u8]) -> Option<Vec<u8>> {
    // Target bounding box. Height is the normalized dimension: kindlegen and
    // the five store MOBI dictionaries all write 240-high tiles. The wide box
    // leaves a 3:4 cover at 180x240 while a 2:3 cover lands on 150x240, both
    // of which occur in the store set.
    const THUMB_BOX_W: u32 = 330;
    const THUMB_BOX_H: u32 = 240;
    const THUMB_QUALITY: u8 = 80;

    // A transparent cover would otherwise reach the JPEG encoder with its
    // transparency baked to black: a black library tile for a cover whose
    // page margin comes out white (issue #34).
    let img = crate::comic::flatten_alpha_onto_white(image::load_from_memory(cover_bytes).ok()?);
    let thumb = img.thumbnail(THUMB_BOX_W, THUMB_BOX_H);

    let mut buf: Vec<u8> = Vec::with_capacity(16 * 1024);
    {
        let cursor = std::io::Cursor::new(&mut buf);
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(cursor, THUMB_QUALITY);
        encoder.set_pixel_density(JFIF_DPI);
        thumb.write_with_encoder(encoder).ok()?;
    }
    // The tile is an image record like any other, so it is bound by the same
    // 128 KB cap that closes the reader when a record exceeds it (issue #25).
    // A 330x470 JPEG is normally a few kilobytes, but a sufficiently noisy
    // cover can encode past the cap at quality 80, and kindling would then
    // have written the offending record itself.
    if buf.len() > LD_IMAGE_MAX_BYTES {
        if let Some(fit) = fit_ld_image(&buf, THUMB_QUALITY) {
            return Some(fit.data);
        }
        return None;
    }
    Some(buf)
}

/// Get image dimensions (width, height) from JPEG or PNG image data.
///
/// For JPEG: parses SOF markers to find dimensions.
/// For PNG: reads IHDR chunk.
/// Returns None if the format is unrecognized or dimensions can't be determined.
fn get_image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 24 {
        return None;
    }

    // JPEG: starts with FF D8
    if data[0] == 0xFF && data[1] == 0xD8 {
        return get_jpeg_dimensions(data);
    }

    // PNG: starts with 89 50 4E 47 0D 0A 1A 0A
    if data.len() >= 24 && data[0..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        // IHDR chunk starts at offset 8: length(4) + "IHDR"(4) + width(4) + height(4)
        if &data[12..16] == b"IHDR" {
            let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
            let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
            return Some((w, h));
        }
    }

    // GIF: starts with "GIF"
    if data.len() >= 10 && &data[0..3] == b"GIF" {
        let w = u16::from_le_bytes([data[6], data[7]]) as u32;
        let h = u16::from_le_bytes([data[8], data[9]]) as u32;
        return Some((w, h));
    }

    None
}

/// Parse JPEG SOF markers to get image dimensions.
fn get_jpeg_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let mut i = 0;
    while i + 1 < data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = data[i + 1];
        match marker {
            0xD8 => {
                // SOI
                i += 2;
            }
            0xD9 | 0xDA => {
                // EOI or SOS - stop searching
                break;
            }
            // SOF markers: C0, C1, C2, C3
            0xC0..=0xC3 => {
                if i + 9 <= data.len() {
                    let h = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
                    let w = u16::from_be_bytes([data[i + 7], data[i + 8]]) as u32;
                    return Some((w, h));
                }
                break;
            }
            0x00 => {
                // Stuffed byte after FF - not a marker
                i += 2;
            }
            _ => {
                // Other marker with length field
                if i + 4 <= data.len() {
                    let length = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
                    i += 2 + length;
                } else {
                    break;
                }
            }
        }
    }
    None
}

/// Whether a cleaned spine HTML part is a bare cover page: it has no
/// visible text and its only image is the book's cover image. kindlegen
/// drops such a leading page from the reading flow and lets the Kindle
/// render the metadata cover full-page; keeping it in the spine instead
/// shows the cover as a small in-flow image. Conservative on purpose so a
/// real (text-bearing) first chapter is never dropped.
fn is_bare_cover_page(part: &str, cover_href: Option<&str>) -> bool {
    let cover_base = match cover_href.and_then(|h| h.rsplit('/').next()) {
        Some(b) => b,
        None => return false,
    };
    // Only consider the <body>; the <head>/<title> text is not content.
    let body_re = Regex::new(r"(?is)<body[^>]*>(.*?)</body>").unwrap();
    let body = match body_re.captures(part) {
        Some(c) => c.get(1).unwrap().as_str(),
        None => return false,
    };
    // Any non-whitespace text in the body means this isn't a bare cover.
    let tag_re = Regex::new(r"(?s)<[^>]*>").unwrap();
    if !tag_re.replace_all(body, "").trim().is_empty() {
        return false;
    }
    // The body's only image must be the cover image.
    let img_re = Regex::new(r#"(?i)<img\b[^>]*\bsrc\s*=\s*"([^"]+)""#).unwrap();
    img_re.captures_iter(body).any(|c| {
        c.get(1)
            .unwrap()
            .as_str()
            .rsplit('/')
            .next()
            .map(|b| b == cover_base || links::percent_decode(b) == cover_base)
            .unwrap_or(false)
    })
}

/// Get the individual cleaned HTML parts for each spine item (for KF8).
///
/// Returns the cleaned HTML content of each file as a separate string,
/// not merged into one document.
fn build_html_parts(opf: &OPFData) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    for html_path in opf.get_content_html_paths() {
        let content = std::fs::read_to_string(&html_path).unwrap_or_default();
        let cleaned = clean_book_html(&content);
        parts.push(cleaned);
    }
    parts
}

/// The stylesheets a KF8 book build ships, and how each one reaches a page.
struct CollectedCss {
    /// Every sheet a page may see, concatenated into one KF8 flow.
    flow: String,
    /// Basenames of the sheets in `flow`. A `<link>` naming one is rewritten
    /// to `kindle:flow:0001`.
    flow_basenames: HashSet<String>,
    /// Sheets to inline as a `<style>` block, per spine part, keyed by
    /// basename. A sheet linked only by fixed-layout documents lands here
    /// instead of the flow, so its rules reach the pages that linked it and
    /// no others. That matters because the flow is global: a cover-only
    /// `html, body { font-size: 0 }` in the flow also zeroes every
    /// reflowable chapter, which no reader control can undo.
    inline: Vec<std::collections::HashMap<String, String>>,
}

/// Extract CSS content for the KF8 CSS flow.
///
/// Returns the sheets for the shared flow, plus the sheets to inline into
/// fixed-layout documents. The flow's basename set lets the KF8 HTML
/// transform rewrite the matching `<link href="...css">` references to
/// `kindle:flow:0001` (and leave unknown `.css` links dangling, like
/// kindlegen does).
///
/// Two discovery sources are unioned:
///  1. The OPF manifest (items with `text/css` media-type or a `.css` href).
///  2. A scan of every spine HTML part for `<link ... href="X.css">`.
///     Many real EPUBs (e.g. the issue #15 sample) reference a stylesheet
///     from every xhtml `<head>` but never declare it in the manifest, so
///     a manifest-only walk silently drops the styling.
///
/// Manifest CSS is resolved relative to `opf.base_dir`, which is what a
/// manifest href means, and de-duplicated by canonical path so a stylesheet
/// shared by every part is concatenated once. Manifest CSS comes first, then
/// link-discovered CSS in first-seen order, joined with `\n` (matching the
/// previous behavior).
///
/// A sheet linked by nothing but fixed-layout documents is scoped to them
/// instead: its text is inlined where each of those documents linked it, and
/// it is left out of the flow. A link is resolved against the document that
/// writes it, the way the file it names is meant, with the package root tried
/// second — see [`linked_stylesheet_path`]. `spine_docs` is the spine HTML in
/// the same order as `html_parts`, so each part knows where it came from; a
/// part with no path (which a caller can no longer produce, but the signature
/// allows) falls back to the package-relative reading.
///
/// Scoping is skipped in kindlegen-parity mode (which passes CSS through like
/// kindlegen, flow and all) and for wholly pre-paginated books, where every
/// document is fixed-layout and inlining would copy one shared sheet into
/// every page instead of writing it once.
fn extract_css_content(
    opf: &OPFData,
    html_parts: &[String],
    spine_docs: &[std::path::PathBuf],
    spine_hrefs: &[String],
    font_embeds: &std::collections::HashMap<String, (usize, String)>,
    kindlegen_parity: bool,
) -> CollectedCss {
    let mut css_parts: Vec<String> = Vec::new();
    let mut extracted_basenames: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    // De-dupe by resolved path so the same stylesheet isn't concatenated
    // once per referencing file.
    let mut seen_paths: std::collections::HashSet<std::path::PathBuf> =
        std::collections::HashSet::new();
    let mut inline: Vec<std::collections::HashMap<String, String>> =
        vec![std::collections::HashMap::new(); html_parts.len()];

    // Which documents link which sheets, resolved the same way the flow pass
    // below resolves them. A sheet's linkers decide whether it may be scoped
    // to them or has to stay in the shared flow.
    let link_re = Regex::new(r#"(?i)<link\b[^>]*\bhref\s*=\s*"([^"]+\.css)"[^>]*>"#).unwrap();
    // `Some(i)` is a document that ships, at index `i`; `None` is a spine
    // document the caller dropped from the output (a bare cover page, see
    // `is_bare_cover_page`). Its links still say which sheet was cover-only.
    let mut linkers: std::collections::HashMap<std::path::PathBuf, Vec<Option<usize>>> =
        std::collections::HashMap::new();
    for (i, part) in html_parts.iter().enumerate() {
        let document = spine_docs.get(i).map(|p| p.as_path());
        for caps in link_re.captures_iter(part) {
            let href = caps.get(1).unwrap().as_str();
            let decoded = links::percent_decode(href);
            let css_path = document
                .and_then(|doc| linked_stylesheet_path(doc, &opf.base_dir, &decoded))
                .unwrap_or_else(|| opf.base_dir.join(&decoded));
            let key = css_path.canonicalize().unwrap_or_else(|_| css_path.clone());
            linkers.entry(key).or_default().push(Some(i));
        }
    }
    // The same scan for the spine documents that did not make it into the
    // output. Without this, a dropped cover's sheet looks manifest-only and
    // goes back into the global flow, which is exactly the leak being fixed.
    let output_docs: std::collections::HashSet<std::path::PathBuf> = spine_docs
        .iter()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()))
        .collect();
    for path in opf.get_content_html_paths() {
        let key = path.canonicalize().unwrap_or_else(|_| path.clone());
        if output_docs.contains(&key) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        for caps in link_re.captures_iter(&content) {
            let href = caps.get(1).unwrap().as_str();
            let decoded = links::percent_decode(href);
            let css_path = linked_stylesheet_path(&path, &opf.base_dir, &decoded)
                .unwrap_or_else(|| opf.base_dir.join(&decoded));
            let sheet = css_path.canonicalize().unwrap_or_else(|_| css_path.clone());
            linkers.entry(sheet).or_default().push(None);
        }
    }

    // A mixed book is the case scoping exists for: fixed-layout front matter
    // (a cover) beside reflowable chapters. A wholly pre-paginated book needs
    // no scoping and would only get a copy of each sheet per page.
    let scope = !kindlegen_parity && !opf.is_fixed_layout;
    let fixed_layout: Vec<bool> = html_parts
        .iter()
        .enumerate()
        .map(|(i, part)| scope && is_fixed_layout_document(opf, spine_hrefs.get(i), part))
        .collect();
    // Only the documents that ship decide where a sheet can be inlined; a
    // dropped linker is no page, so it is ignored rather than counted as a
    // reflowable one.
    let inline_paths: std::collections::HashSet<std::path::PathBuf> = linkers
        .iter()
        .filter_map(|(path, docs)| {
            let shipped: Vec<usize> = docs.iter().flatten().copied().collect();
            (!shipped.is_empty()
                && shipped
                    .iter()
                    .all(|&i| fixed_layout.get(i).copied().unwrap_or(false)))
            .then_some(path.clone())
        })
        .collect();
    // A sheet whose only linkers were dropped applies to no page at all. It
    // is not inlined (there is nothing to inline it into) and must not enter
    // the flow the surviving pages link.
    let orphaned: std::collections::HashSet<std::path::PathBuf> = linkers
        .iter()
        .filter(|(_, docs)| !docs.is_empty() && docs.iter().all(|slot| slot.is_none()))
        .map(|(path, _)| path.clone())
        .collect();

    // Read each scoped sheet once, with the same font-url rewriting the flow
    // gets, then hand the text to every document that linked it. The sheet's
    // own directory is its true location on disk, which is what a relative
    // `url(...)` inside it resolves against.
    for path in &inline_paths {
        if let Ok(content) = std::fs::read_to_string(path) {
            let css_dir = package_relative_dir(path, &opf.base_dir).unwrap_or_default();
            let css = crate::fonts::rewrite_css_font_urls(&content, &css_dir, font_embeds);
            let basename = path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            if basename.is_empty() {
                continue;
            }
            for &i in linkers[path].iter().flatten() {
                if let Some(sheets) = inline.get_mut(i) {
                    sheets.insert(basename.clone(), css.clone());
                }
            }
        }
    }

    let take_css = |href: &str,
                    document: Option<&Path>,
                    css_parts: &mut Vec<String>,
                    extracted: &mut std::collections::HashSet<String>,
                    seen: &mut std::collections::HashSet<std::path::PathBuf>| {
        let decoded = links::percent_decode(href);
        // A manifest href is package-relative; a link is relative to the file
        // that writes it, which is what `linked_stylesheet_path` handles. Both
        // forms land on the same path when the two agree, and the canonical
        // path below is what keeps a sheet shared by every part to one copy.
        let css_path = document
            .and_then(|doc| linked_stylesheet_path(doc, &opf.base_dir, &decoded))
            .unwrap_or_else(|| opf.base_dir.join(&decoded));
        let key = css_path.canonicalize().unwrap_or_else(|_| css_path.clone());
        // A scoped sheet is inlined into its documents by the HTML transform,
        // not concatenated into the flow every document links. A sheet only a
        // dropped document linked has no page left to style and is left out
        // entirely.
        if inline_paths.contains(&key) || orphaned.contains(&key) {
            return;
        }
        if !seen.insert(key) {
            return;
        }
        if let Ok(content) = std::fs::read_to_string(&css_path) {
            // Rewrite @font-face src urls (relative to this stylesheet's
            // directory) to the kindle:embed index of the embedded font
            // resource (issue #18). The directory comes from where the sheet
            // was found rather than from the href text, because a document in
            // a subdirectory makes those two different: `content/ch1.html`
            // linking `style.css` means `content/style.css`, so a font url
            // inside it resolves against `content/`.
            let css_dir = package_relative_dir(&css_path, &opf.base_dir).unwrap_or_else(|| {
                match decoded.rfind('/') {
                    Some(i) => decoded[..i].to_string(),
                    None => String::new(),
                }
            });
            css_parts.push(crate::fonts::rewrite_css_font_urls(
                &content,
                &css_dir,
                font_embeds,
            ));
            if let Some(fname) = decoded.rsplit('/').next() {
                extracted.insert(fname.to_string());
            }
        }
    };

    // Source 1: manifest. A manifest href is package-relative by definition, so
    // there is no document to resolve it against.
    for (href, media_type) in opf.manifest.values() {
        if media_type == "text/css" || href.ends_with(".css") {
            take_css(
                href,
                None,
                &mut css_parts,
                &mut extracted_basenames,
                &mut seen_paths,
            );
        }
    }

    // Source 2: <link href="*.css"> scanned from the spine HTML, each link
    // resolved against the document it was found in. A link naming no file is
    // reported, because the styling it carries is then simply absent from the
    // build; the report is de-duplicated by href, since a book whose every
    // chapter links the same missing sheet has one missing sheet.
    let mut warned_hrefs: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (i, part) in html_parts.iter().enumerate() {
        let document = spine_docs.get(i).map(|p| p.as_path());
        for caps in link_re.captures_iter(part) {
            let href = caps.get(1).unwrap().as_str();
            if let Some(doc) = document
                && !is_external_href(href)
                && linked_stylesheet_path(doc, &opf.base_dir, &links::percent_decode(href))
                    .is_none()
                && warned_hrefs.insert(href.to_string())
            {
                warn_missing_stylesheet(doc, &opf.base_dir, href);
            }
            take_css(
                href,
                document,
                &mut css_parts,
                &mut extracted_basenames,
                &mut seen_paths,
            );
        }
    }

    CollectedCss {
        flow: css_parts.join("\n"),
        flow_basenames: extracted_basenames,
        inline,
    }
}

/// Whether a spine document is fixed-layout (pre-paginated).
///
/// Two signals, either sufficient: the manifest item carries
/// `rendition:layout-pre-paginated`, or the document's head has an EPUB
/// viewport meta with a pixel width (`content="width=1025, height=800"`).
/// The pixel width is what separates that from the `width=device-width` meta
/// a reflowable, web-derived EPUB may carry: only a fixed-layout page knows
/// the size the publisher designed it at.
fn is_fixed_layout_document(opf: &OPFData, href: Option<&String>, html: &str) -> bool {
    if let Some(href) = href {
        let wanted = links::normalize_path(&links::percent_decode(href));
        if opf.manifest_items.iter().any(|item| {
            links::normalize_path(&links::percent_decode(&item.href)) == wanted
                && item
                    .properties
                    .split_whitespace()
                    .any(|p| p.eq_ignore_ascii_case("rendition:layout-pre-paginated"))
        }) {
            return true;
        }
    }
    has_fixed_layout_viewport(html)
}

/// Whether an XHTML document declares a fixed-layout viewport.
fn has_fixed_layout_viewport(html: &str) -> bool {
    let meta_re = Regex::new(r"(?is)<meta\b[^>]*>").unwrap();
    let name_re = Regex::new(r#"(?is)\bname\s*=\s*["']([^"']*)["']"#).unwrap();
    let content_re = Regex::new(r#"(?is)\bcontent\s*=\s*["']([^"']*)["']"#).unwrap();
    let pixel_width_re = Regex::new(r"(?i)\bwidth\s*=\s*\d").unwrap();
    meta_re.find_iter(html).any(|meta| {
        let tag = meta.as_str();
        let is_viewport = name_re
            .captures(tag)
            .map(|c| c.get(1).unwrap().as_str().eq_ignore_ascii_case("viewport"))
            .unwrap_or(false);
        is_viewport
            && content_re
                .captures(tag)
                .map(|c| pixel_width_re.is_match(c.get(1).unwrap().as_str()))
                .unwrap_or(false)
    })
}

/// A path relative to the package root, with `.` and `..` folded away (`None`
/// when it is not under the root at all). Files are named by this rather than
/// by an absolute path, which says nothing about where they sit in the book.
fn package_relative(path: &Path, base_dir: &Path) -> Option<String> {
    let rel = path.strip_prefix(base_dir).ok()?;
    let rel = rel.to_string_lossy();
    let mut segments: Vec<&str> = Vec::new();
    for segment in rel.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            s => segments.push(s),
        }
    }
    Some(segments.join("/"))
}

/// The directory a file sits in, relative to the package root.
///
/// Used for the `@font-face` urls, which are relative to the stylesheet: the
/// stylesheet's own directory is where it was found, which for a linked sheet
/// is not the directory its `href` text spells. A font url that walks back out
/// of it, into a sibling `fonts/` directory for instance, still resolves,
/// because
/// `crate::fonts::rewrite_css_font_urls` folds the joined path itself.
fn package_relative_dir(path: &Path, base_dir: &Path) -> Option<String> {
    let rel = package_relative(path, base_dir)?;
    Some(match rel.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    })
}

/// Whether a stylesheet `href` names something outside the package.
///
/// An absolute URL, a protocol-relative one and a `data:` payload are not
/// missing files: nothing inside the package could satisfy them, and calling
/// them missing would put a warning on every EPUB that links a web font.
/// A scheme is a letter followed by letters, digits, `+`, `-` or `.`
/// (RFC 3986); anything else is a path that happens to contain a colon.
fn is_external_href(href: &str) -> bool {
    let href = href.trim();
    if href.starts_with("//") {
        return true;
    }
    match href.split_once(':') {
        Some((scheme, _)) => {
            !scheme.is_empty()
                && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        }
        None => false,
    }
}

/// Report a linked stylesheet that names no file at all.
///
/// Nothing of it reaches the build, so the chapter that linked it ships with
/// the reader's default styling and no other sign that a stylesheet was
/// expected. Naming the href and the document that links it is what makes it
/// findable; the document is named by its path inside the package, which is
/// what a message can be acted on from.
fn warn_missing_stylesheet(document: &Path, base_dir: &Path, href: &str) {
    let from =
        package_relative(document, base_dir).unwrap_or_else(|| document.display().to_string());
    eprintln!(
        "Warning: linked stylesheet {href} not found (from {from}); \
         its styling is not in the build"
    );
}

/// The file an HTML document's stylesheet `href` names, when it is on disk.
///
/// A relative `href` is relative to the document that writes it, not to the
/// package: a file under `content/` linking a sheet one directory up means the
/// sheet beside the OPF. Resolving it against the OPF's own directory instead
/// looks one level too high, finds nothing and drops the sheet in silence — and
/// a dictionary takes its *whole* stylesheet from this scan, so every rule in
/// it goes too. The real Wadoku corpus is exactly that shape: 71 files under
/// `content/`, each linking a sheet one directory up, whose build shipped no
/// compiled markup at all. A book has the manifest to fall back on and usually
/// declares its
/// sheets, so the same link there only loses the styling of a source that
/// forgot the manifest entry; [`extract_css_content`] now resolves its links
/// the same way.
///
/// The OPF directory is still tried second, because a source may write its link
/// against the package root rather than its own directory, which is what this
/// scan used to assume for every link. That only ever finds a sheet the first
/// candidate did not, so a source that wrote its links that way keeps working.
///
/// `None` when neither candidate is a file: a link that names nothing is not
/// worth an entry in the stylesheet.
fn linked_stylesheet_path(
    document: &Path,
    base_dir: &Path,
    href: &str,
) -> Option<std::path::PathBuf> {
    if let Some(from_document) = document.parent().map(|dir| dir.join(href))
        && from_document.is_file()
    {
        return Some(from_document);
    }
    let from_package = base_dir.join(href);
    from_package.is_file().then_some(from_package)
}

/// A `filepos` value is exactly ten digits, so the placeholder written on
/// the first pass is the same width as the number patched in on the second
/// and nothing shifts between them.
const FILEPOS_DIGITS: usize = 10;

/// What a `filepos=` placeholder is waiting for, once every document's
/// position in the merged stream is known.
struct PendingFilepos {
    /// Offset of the first of the ten digits, relative to the document body
    /// the link sits in.
    digits: usize,
    /// Target document in spine order and the fragment inside it, or `None`
    /// when the link could not be resolved to a document at all.
    target: Option<(usize, Option<String>)>,
}

/// Read and concatenate all spine HTML files into a single text blob, with
/// internal links rewritten to MOBI6 `filepos` byte offsets.
///
/// When `strip_idx` is true (dictionary mode), idx: namespace markup is stripped.
/// When false (book mode), HTML is cleaned minimally.
///
/// Merging throws the file boundaries away, so `<a href="notes.xhtml#n1">`
/// stops meaning anything: a MOBI6 reader follows `filepos`, a byte offset
/// into this blob, and ignores an href entirely. Every internal link is
/// therefore replaced here, in two passes. The first writes a fixed-width
/// placeholder while merging, which is what fixes each document's start
/// offset; the second fills in the digits once those offsets exist. A link
/// whose target is not in the spine, or names a fragment no element
/// declares, gets `filepos=XXXXXXXXXX` — the same inert, same-width marker
/// kindlegen writes for a link it could not resolve.
///
/// `recindex_lookup` is applied per document rather than to the merged blob
/// because rewriting an image src changes byte lengths; doing it afterwards
/// would move every anchor out from under the offsets computed here.
/// The KF7 text blob, plus where every spine document and anchor landed in
/// it. The KF7 NCX index addresses this blob by absolute offset, so it needs
/// the same numbers the link patcher already computed.
struct Kf7Text {
    bytes: Vec<u8>,
    /// Offset of each spine document's body in `bytes`.
    doc_start: Vec<usize>,
    /// Manifest-style href of each spine document, normalized the way a nav
    /// document's target is, so a nav point's `file_href` compares directly.
    hrefs: Vec<String>,
    /// Absolute offset of every `id`/`name` anchor, per spine document.
    anchors: Vec<std::collections::HashMap<String, usize>>,
    /// Ids on each document's `<html>`/`<body>` wrappers; a nav target naming
    /// one means the document start, because the merge drops those elements.
    wrapper_anchors: Vec<std::collections::HashSet<String>>,
}

fn build_text_content(
    opf: &OPFData,
    strip_idx: bool,
    recindex_lookup: &std::collections::HashMap<String, usize>,
) -> Kf7Text {
    let body_re = Regex::new(r"(?s)<body[^>]*>(.*?)</body>").unwrap();
    let head_re = Regex::new(r"(?s)<head[^>]*>.*?</head>").unwrap();

    let doc_hrefs = opf.get_content_html_hrefs();
    let documents = links::build_document_index(&doc_hrefs);
    // The same hrefs in the form a nav document writes a target in, so the
    // KF7 NCX can match its nav points against them directly.
    let nav_hrefs: Vec<String> = doc_hrefs
        .iter()
        .map(|href| links::normalize_path(&links::percent_decode(href)))
        .collect();

    let mut body_contents: Vec<String> = Vec::new();
    let mut body_anchors: Vec<Vec<links::Anchor>> = Vec::new();
    // Ids on each document's `<html>`/`<body>` wrappers, which the merge
    // throws away. A link to one of those means the document itself, so it
    // resolves to where the document starts rather than to nothing.
    let mut wrapper_anchors: Vec<std::collections::HashSet<String>> = Vec::new();
    let mut body_links: Vec<Vec<PendingFilepos>> = Vec::new();
    let mut first_head: Option<String> = None;

    // Every document is read up front because the KF7 pass is decided once for
    // the whole book: its stylesheets come from the `<style>` blocks and
    // `<link>`s across all of them, and whether it gets the pass at all depends
    // on the package being reflowable. A dictionary takes its CSS through the
    // dictionary pass instead (issue #57).
    let documents_html: Vec<(std::path::PathBuf, String)> = opf
        .get_content_html_paths()
        .into_iter()
        .map(|path| {
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            (path, content)
        })
        .collect();
    // Page-based content — the comic builder's pages, and any OPF that declares
    // `pre-paginated` — carries its layout per page and is left exactly as it
    // was. Everything else is a reflowable book and gets the pass, sheet or no
    // sheet: an inline `display:none` and a `<pre>` are kindlegen's treatment of
    // the text itself, measured with no `<style>` block at all.
    let kf7_pass = !strip_idx && !opf.is_fixed_layout;
    let book_css = kf7_pass.then(|| compile_book_css(opf, &documents_html));

    for (index, (_path, content)) in documents_html.iter().enumerate() {
        let cleaned = if strip_idx {
            // A dictionary's front matter is cleaned by the dictionary pass,
            // which drops every `style=` attribute. The one declaration that
            // has a legacy form there is the cover's centring —
            // `<h1 style="text-align: center">` — and it has to be compiled
            // before the attribute goes, or the title lines render left-
            // aligned where kindlegen centres them over the logo.
            let centred = translate_css_for_legacy_readers(content);
            strip_idx_markup(&centred)
        } else {
            clean_book_html(content)
        };
        // These change byte lengths, and so does the KF7 pass below, so they
        // all have to happen before anything measures an offset.
        let cleaned = apply_recindex_lookup(&cleaned, recindex_lookup);
        let cleaned =
            String::from_utf8_lossy(&strip_kf8_flow_links(cleaned.as_bytes())).to_string();
        // Before the compiler below: a style attribute that is exactly
        // `text-align:center` becomes `align="center"` and is removed here, so
        // the compiled pass cannot write a second `align` beside it.
        let cleaned = translate_css_for_legacy_readers(&cleaned);
        // The KF7 half has no use for the sheet or the link that carried it:
        // both are inert in MOBI6, and the link names a file this stream does
        // not contain. Fixed-layout content keeps whatever it had.
        let stripped = kf7_pass.then(|| strip_legacy_stylesheet_markup(&cleaned));
        let cleaned = stripped.as_deref().unwrap_or(&cleaned);

        if first_head.is_none()
            && let Some(cap) = head_re.captures(cleaned)
        {
            first_head = Some(cap.get(0).unwrap().as_str().to_string());
        }
        wrapper_anchors.push(links::scan_document_anchors(cleaned));
        // The rules are compiled into the body's contents rather than the
        // document. kindlegen writes nothing for `html` or `body` — measured:
        // `body { color: navy; font-size: 150% }` and `html { font-size: 62.5% }`
        // leave the KF7 text untouched — and an effect wrapped around `<html>`
        // would put markup inside the head. A document with no `<body>` is
        // passed through as it is, for the same reason.
        let body = match body_re.captures(cleaned) {
            Some(cap) => {
                let body = cap.get(1).unwrap().as_str().trim();
                match &book_css {
                    Some(effects) => crate::dict_css::apply(body, effects),
                    None => std::borrow::Cow::Borrowed(body),
                }
            }
            None => std::borrow::Cow::Borrowed(cleaned),
        };

        let doc_href = doc_hrefs.get(index).map(|s| s.as_str()).unwrap_or("");
        let (body, pending) = replace_hrefs_with_filepos(&body, doc_href, index, &documents, false);
        body_anchors.push(links::scan_anchors(&body));
        body_links.push(pending);
        body_contents.push(body);
    }

    // The OPF's guide, in the head. A MOBI6 reader follows the `filepos` a
    // guide item carries and ignores its href, so a guide written from hrefs
    // alone jumps nowhere; kindlegen writes one reference per item, in OPF
    // order, each with the item's own title and type, and leaves the ten X's
    // it starts with when the href names nothing a reader can reach (a table
    // of contents that lives in the NCX, for example). A book whose OPF has
    // no guide gets an empty one, which is what kindlegen writes there too.
    let (guide_block, guide_links) = build_guide_block(opf, &documents);
    let (head, head_guide_at) = head_with_guide(
        &first_head.unwrap_or_else(|| "<head></head>".to_string()),
        &guide_block,
    );
    const SEPARATOR: &str = "<mbp:pagebreak/>";
    let merged_body = body_contents.join(SEPARATOR);
    let combined = format!(
        "<html>{}<body>{}  <mbp:pagebreak/></body></html>",
        head, merged_body
    );

    // Where each document's body landed in the finished blob. Everything
    // above this point is fixed-width, so these offsets are final.
    let mut doc_start: Vec<usize> = Vec::with_capacity(body_contents.len());
    let mut cursor = "<html>".len() + head.len() + "<body>".len();
    for body in &body_contents {
        doc_start.push(cursor);
        cursor += body.len() + SEPARATOR.len();
    }

    let anchor_offsets: Vec<std::collections::HashMap<String, usize>> = body_anchors
        .iter()
        .enumerate()
        .map(|(i, anchors)| {
            anchors
                .iter()
                .map(|a| (a.name.clone(), doc_start[i] + a.offset))
                .collect()
        })
        .collect();

    let mut bytes = combined.into_bytes();

    // The guide's placeholders, patched the way the body's are: a reference to
    // a document lands where a link to that document lands, and one naming a
    // fragment lands on the element that carries it. The head is written
    // before the bodies and nothing shifts it, so the block's own offset is
    // arithmetic. A reference nothing resolves keeps its `filepos=XXXXXXXXXX`,
    // which is inert in the reader and what kindlegen leaves behind, so it is
    // not counted in the warning below.
    for link in &guide_links {
        let resolved = match &link.target {
            Some((file, None)) => doc_start.get(*file).copied(),
            Some((file, Some(fragment))) => anchor_offsets
                .get(*file)
                .and_then(|m| m.get(fragment.as_str()))
                .copied()
                .or_else(|| {
                    wrapper_anchors
                        .get(*file)
                        .filter(|w| w.contains(fragment.as_str()))
                        .and_then(|_| doc_start.get(*file).copied())
                }),
            None => None,
        };
        if let Some(offset) = resolved {
            let at = "<html>".len() + head_guide_at + link.digits;
            let digits = format!("{:0width$}", offset, width = FILEPOS_DIGITS);
            bytes[at..at + FILEPOS_DIGITS].copy_from_slice(digits.as_bytes());
        }
    }

    let mut unresolved = 0usize;
    for (i, pending) in body_links.iter().enumerate() {
        for link in pending {
            let resolved = match &link.target {
                Some((file, None)) => Some(doc_start[*file]),
                Some((file, Some(fragment))) => anchor_offsets
                    .get(*file)
                    .and_then(|m| m.get(fragment.as_str()))
                    .copied()
                    .or_else(|| {
                        wrapper_anchors
                            .get(*file)
                            .filter(|w| w.contains(fragment.as_str()))
                            .map(|_| doc_start[*file])
                    }),
                None => None,
            };
            let at = doc_start[i] + link.digits;
            match resolved {
                Some(offset) => {
                    let digits = format!("{:0width$}", offset, width = FILEPOS_DIGITS);
                    bytes[at..at + FILEPOS_DIGITS].copy_from_slice(digits.as_bytes());
                }
                None => unresolved += 1,
            }
        }
    }
    if unresolved > 0 {
        eprintln!(
            "{} internal link(s) could not be resolved and will not navigate; \
             they point at a document outside the spine or at a missing anchor",
            unresolved
        );
    }
    Kf7Text {
        bytes,
        doc_start,
        hrefs: nav_hrefs,
        anchors: anchor_offsets,
        wrapper_anchors,
    }
}

/// Replace every internal `<a href>` in one document's body with a
/// fixed-width `filepos=` placeholder, returning the rewritten body and the
/// offsets still to be filled in.
///
/// The placeholder starts out as `XXXXXXXXXX`, so a link nothing ever
/// resolves is already correct and only the resolvable ones get patched.
/// When `mark_kept_ids` is set, the marker tells the final source-id strip
/// that this `filepos` came from a source `href`; a literal source `filepos`
/// is not evidence that kindlegen keeps the id.
fn replace_hrefs_with_filepos(
    body: &str,
    doc_href: &str,
    self_index: usize,
    documents: &std::collections::HashMap<String, usize>,
    mark_kept_ids: bool,
) -> (String, Vec<PendingFilepos>) {
    let hrefs = links::scan_hrefs(body);
    if hrefs.is_empty() {
        return (body.to_string(), Vec::new());
    }
    let mut out = String::with_capacity(body.len());
    let mut pending: Vec<PendingFilepos> = Vec::new();
    let mut cursor = 0usize;
    for href in &hrefs {
        let resolution = links::resolve(
            doc_href,
            self_index,
            &href.value,
            documents,
            &std::collections::HashMap::new(),
        );
        if resolution == links::Resolution::Leave {
            continue;
        }
        out.push_str(&body[cursor..href.start]);
        out.push_str("filepos=");
        pending.push(PendingFilepos {
            digits: out.len(),
            target: match resolution {
                links::Resolution::Internal { file, fragment } => Some((file, fragment)),
                _ => None,
            },
        });
        out.push_str(&"X".repeat(FILEPOS_DIGITS));
        if mark_kept_ids {
            out.push(' ');
            out.push_str(KEEP_ID_MARKER);
        }
        cursor = href.end;
    }
    out.push_str(&body[cursor..]);
    (out, pending)
}

/// The `<guide>` block for the text blob's `<head>`, and the placeholder
/// targets that still need their `filepos` filled in.
///
/// A MOBI6 reader navigates a guide item by the `filepos` it carries and
/// ignores the `href` entirely, so a guide written from the OPF's hrefs alone
/// jumps nowhere. kindlegen writes one `<reference>` per OPF guide item, in
/// OPF order, with the item's own `title` and `type`, and that is what this
/// does: Wadoku's OPF names its table of contents plus every entry file (one
/// `text` reference per kana group), and the device's guide menu is that list.
///
/// Each reference's `filepos` starts as ten `X`s, the same inert, same-width
/// marker an unresolvable cross-reference gets, and the ones that name a
/// document in the spine are filled in afterwards. The `digits` field of each
/// returned target is where that reference's ten digits sit relative to the
/// block's first byte: the book path patches them arithmetically, because
/// everything before its merged bodies is fixed-width, while the dictionary
/// path scans for its placeholders, because the image rewrite and the record
/// padding move every offset after them.
fn build_guide_block(
    opf: &OPFData,
    documents: &std::collections::HashMap<String, usize>,
) -> (String, Vec<PendingFilepos>) {
    if opf.guide.is_empty() {
        // What every dictionary without a `<guide>` in its OPF has always
        // carried. kindlegen writes the same empty element for a book whose
        // OPF has no guide, so the book path writes it too.
        return ("<guide></guide>".to_string(), Vec::new());
    }
    let mut block = String::from("<guide>");
    let mut pending = Vec::with_capacity(opf.guide.len());
    for item in &opf.guide {
        let entry = format!(
            "<reference title=\"{}\" type=\"{}\"  filepos={} />",
            escape_xml_attribute(&item.title),
            escape_xml_attribute(&item.type_),
            "X".repeat(FILEPOS_DIGITS)
        );
        let digits = block.len() + entry.len() - " />".len() - FILEPOS_DIGITS;
        block.push_str(&entry);
        // A guide href is written against the package document, not against a
        // content file, so it resolves with an empty containing document.
        pending.push(PendingFilepos {
            digits,
            target: match links::resolve(
                "",
                0,
                &item.href,
                documents,
                &std::collections::HashMap::new(),
            ) {
                links::Resolution::Internal { file, fragment } => Some((file, fragment)),
                _ => None,
            },
        });
    }
    block.push_str("</guide>");
    (block, pending)
}

/// Put `guide_block` at the front of a document's `<head>`, making a head to
/// hold it when there is none, and report where the block landed.
///
/// The front is where kindlegen puts it: its MOBI6 head carries the guide as
/// the head's first child, measured on its builds of the parity book, of a
/// book whose source head held a `<meta>`, a `<title>` and a stylesheet link
/// (kindlegen drops all three), and of the Wadoku dictionary. A source head
/// keeps its own content here, so the block goes immediately after the head's
/// opening tag rather than after that content. The reported offset is what
/// lets the caller patch the block's placeholders without scanning for them.
fn head_with_guide(head: &str, guide_block: &str) -> (String, usize) {
    let insert_at = head
        .find("<head")
        .and_then(|open| head[open..].find('>').map(|close| open + close + 1))
        .or_else(|| head.find("</head>"))
        .unwrap_or(0);
    let mut out = String::with_capacity(head.len() + guide_block.len());
    out.push_str(&head[..insert_at]);
    out.push_str(guide_block);
    out.push_str(&head[insert_at..]);
    (out, insert_at)
}

/// Escape the four characters that cannot appear raw in a double-quoted XML
/// attribute value, so a title carrying a `"` or an `&` survives into the
/// guide.
///
/// An apostrophe is left as it is, and deliberately: `&apos;` is an XHTML
/// entity with no HTML counterpart, and a MOBI6 head is HTML, so a title
/// spelled `Don't` would reach the guide menu as `Don&apos;t`.
fn escape_xml_attribute(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// Fill in the `filepos` digits of a dictionary's cross-references.
///
/// A dictionary's entries are merged into one blob, but its links were
/// written against separate source files, so resolution is per file: a bare
/// `#word` means that fragment in the file the link was written in. kindlegen
/// behaves the same way, and two files that each define `#dup` resolve to
/// their own copy rather than to whichever came first. Resolving book-wide
/// would send one of them to the wrong entry, which reads as a working link
/// to the wrong definition, and that is worse than a dead one.
///
/// The fragments a dictionary actually uses mostly do not survive as anchors.
/// PyGlossary and reader.dict put `id="hw_<headword>"` on the `<idx:entry>`
/// element, and stripping that element for the MOBI text takes the id with
/// it, so the blob has nothing carrying the name. kindlegen has the same hole
/// and writes a dead link. Here each entry's own start offset stands in for
/// its `hw_<headword>` and for whatever id its `<idx:entry>` tag carried, so
/// the link lands on the entry the fragment names. An anchor that really did
/// survive inside an entry body wins over that fallback, since it is more
/// precise.
fn resolve_dictionary_links(
    text: Vec<u8>,
    entries: &[DictionaryEntry],
    entry_files: &[usize],
    entry_positions: &[(usize, usize)],
    pending: &[PendingFilepos],
    front_matter_needles: &[(usize, Box<[u8]>)],
) -> Vec<u8> {
    if pending.is_empty() {
        return text;
    }
    let placeholder = format!("filepos={}", "X".repeat(FILEPOS_DIGITS));

    // Per source file: fragment name -> absolute offset in the blob.
    let mut per_file: Vec<std::collections::HashMap<String, usize>> = Vec::new();
    let mut file_start: Vec<Option<usize>> = Vec::new();
    // A document with no dictionary entries became one front-matter section,
    // so its start is the position of that section's own opening bytes. Found
    // by content for the same reason the placeholders are: everything after an
    // image rewrite or a padding byte has moved.
    let mut front_matter_start: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::new();
    {
        let mut search_from = 0usize;
        for (file, needle) in front_matter_needles {
            if let Some(rel) = find_bytes(&text[search_from..], needle) {
                let at = search_from + rel;
                front_matter_start.insert(*file, at);
                search_from = at + needle.len();
            }
        }
    }
    let ensure = |v: &mut Vec<std::collections::HashMap<String, usize>>,
                  s: &mut Vec<Option<usize>>,
                  i: usize| {
        while v.len() <= i {
            v.push(std::collections::HashMap::new());
            s.push(None);
        }
    };

    // Anchors that survived inside an entry body, attributed to the file the
    // entry came from. Scanned per entry rather than over the whole blob so
    // each one lands in the right file's table.
    let blob = String::from_utf8_lossy(&text);
    for (i, &(start, len)) in entry_positions.iter().enumerate() {
        let file = entry_files.get(i).copied().unwrap_or(0);
        ensure(&mut per_file, &mut file_start, file);
        if file_start[file].is_none() {
            file_start[file] = Some(start);
        }
        let end = (start + len).min(blob.len());
        if start < end && blob.is_char_boundary(start) && blob.is_char_boundary(end) {
            for anchor in links::scan_anchors(&blob[start..end]) {
                per_file[file]
                    .entry(anchor.name)
                    .or_insert(start + anchor.offset);
            }
        }
    }
    // Then the entry-start fallbacks, which do not displace a real anchor.
    for (i, &(start, _)) in entry_positions.iter().enumerate() {
        let Some(entry) = entries.get(i) else {
            continue;
        };
        let file = entry_files.get(i).copied().unwrap_or(0);
        ensure(&mut per_file, &mut file_start, file);
        if !entry.headword.is_empty() {
            per_file[file]
                .entry(format!("hw_{}", entry.headword))
                .or_insert(start);
        }
        if let Some(id) = idx_entry_id(&entry.html_content) {
            per_file[file].entry(id).or_insert(start);
        }
    }

    let mut bytes = text;
    let mut unresolved = 0usize;
    let mut cursor = 0usize;
    for link in pending {
        // Placeholders appear in the blob in the same order they were
        // recorded. Finding them by scanning rather than by arithmetic is
        // what makes this immune to the image rewrite and the record padding,
        // both of which shift bytes inside entries after the placeholder was
        // written.
        let Some(rel) = find_bytes(&bytes[cursor..], placeholder.as_bytes()) else {
            unresolved += pending.len();
            break;
        };
        let at = cursor + rel + "filepos=".len();
        cursor = at + FILEPOS_DIGITS;

        let resolved = match &link.target {
            Some((file, None)) => file_start
                .get(*file)
                .copied()
                .flatten()
                .or_else(|| front_matter_start.get(file).copied()),
            Some((file, Some(fragment))) => per_file
                .get(*file)
                .and_then(|m| m.get(fragment).copied())
                .or_else(|| {
                    // A fragment inside a front-matter document: the anchor
                    // survived that cleanup, so look for it from the
                    // document's own start rather than leaving the reference
                    // inert.
                    let start = front_matter_start.get(file).copied()?;
                    let at = anchor_offset_in(&bytes, start, fragment)?;
                    Some(at)
                }),
            None => None,
        };
        match resolved {
            Some(offset) => {
                let digits = format!("{:0width$}", offset, width = FILEPOS_DIGITS);
                bytes[at..at + FILEPOS_DIGITS].copy_from_slice(digits.as_bytes());
            }
            None => unresolved += 1,
        }
    }
    if unresolved > 0 {
        eprintln!(
            "{} dictionary cross-reference(s) could not be resolved and will not navigate; \
             they name a file outside the spine or a headword this dictionary does not have",
            unresolved
        );
    }
    bytes
}

/// The offset of an anchor named `fragment` at or after `start`, as the
/// position of its `id=`/`name=` attribute, or `None` when the document does
/// not carry one.
fn anchor_offset_in(text: &[u8], start: usize, fragment: &str) -> Option<usize> {
    if start >= text.len() {
        return None;
    }
    for attr in ["id", "name"] {
        let needle = format!("{attr}=\"{fragment}\"");
        if let Some(rel) = find_bytes(&text[start..], needle.as_bytes()) {
            return Some(start + rel);
        }
    }
    None
}

/// The `id` on an entry's `<idx:entry>` open tag, which the strip removes.
///
/// reader.dict writes the entry's own anchor there, so it is the only place
/// left to read the name a cross-reference is aiming at.
fn idx_entry_id(html: &str) -> Option<String> {
    let at = html.find("<idx:entry")?;
    let end = html[at..].find('>')? + at;
    let tag = &html[at..end];
    for attr in ["id", "name"] {
        let pattern = format!("{attr}=");
        let mut search = tag;
        let mut base = 0usize;
        while let Some(p) = search.find(&pattern) {
            let abs = base + p;
            let before_ok = abs == 0
                || !tag.as_bytes()[abs - 1].is_ascii_alphanumeric()
                    && tag.as_bytes()[abs - 1] != b'-'
                    && tag.as_bytes()[abs - 1] != b'_';
            let rest = &tag[abs + pattern.len()..];
            let quote = rest.chars().next()?;
            if before_ok && (quote == '"' || quote == '\'') {
                let value = &rest[1..];
                if let Some(close) = value.find(quote) {
                    let v = &value[..close];
                    if !v.is_empty() {
                        return Some(v.to_string());
                    }
                }
            }
            base = abs + pattern.len();
            search = &tag[base..];
        }
    }
    None
}

/// An invisible anchor carried through dictionary assembly for one source TOC
/// target. The dictionary assembler changes source order, strips `idx:` tags,
/// rewrites image attributes and may add UTF-8 record padding, so a marker in
/// the final stream is the only offset that remains authoritative through all
/// of those transforms.
fn dictionary_ncx_marker(index: usize) -> String {
    format!("<a id=\"_kindling_ncx_{index:X}\"></a>")
}

fn insert_dictionary_ncx_marker(text: &mut String, offset: usize, index: usize) {
    if offset <= text.len() && text.is_char_boundary(offset) {
        text.insert_str(offset, &dictionary_ncx_marker(index));
    }
}

/// One TOC target, as the pair `(container kind, container index, fragment)`.
///
/// Two nav entries that point at the same place name the same target: the same
/// alphabet heading, the same entry, or the same file's first entry (the
/// fragment being `None` for a target that means "the start of this
/// container"). Wadoku's own navigation document nests a section under its
/// chapter and points both at `あ1.html`, so this is the ordinary case for a
/// dictionary, not a corner one.
type NcxTarget = (u8, usize, Option<String>);

/// Claim a target for one nav entry: the first entry to name it writes the
/// marker, and a later entry that names the same place is pointed at that same
/// marker. Returns whether the caller should insert a marker of its own; a
/// caller that must not returns having recorded which entry's marker its row
/// will resolve through.
fn claim_ncx_target(
    claimed: &mut std::collections::HashMap<NcxTarget, usize>,
    owners: &mut [usize],
    nav_index: usize,
    target: NcxTarget,
) -> bool {
    match claimed.entry(target) {
        std::collections::hash_map::Entry::Occupied(existing) => {
            owners[nav_index] = *existing.get();
            false
        }
        std::collections::hash_map::Entry::Vacant(slot) => {
            slot.insert(nav_index);
            true
        }
    }
}

/// Place one invisible marker at every resolvable dictionary TOC target, and
/// report which nav entry's marker each entry resolves through.
///
/// This runs after each contribution has received the same cleanup it will
/// have in the MOBI text, but before the contributions are concatenated. It
/// therefore handles all source shapes: front matter, a file target, an
/// anchor between entries (the usual letter heading), an entry id/headword,
/// an anchor inside an entry, and trailing matter after the last entry.
///
/// A repeated target gets no second marker: the entries that name it resolve
/// through the first one's, so they land on the same byte the way kindlegen's
/// rows do. Inserting a marker per nav entry instead would put the repeat one
/// marker-length past the place it names, because the offset is read from the
/// text the earlier marker has already lengthened.
#[allow(clippy::too_many_arguments)]
fn insert_dictionary_ncx_markers(
    opf: &OPFData,
    nav_points: &[crate::nav::NavPoint],
    entries: &[DictionaryEntry],
    entry_files: &[usize],
    tail_gap_files: &[usize],
    front_matter_files: &[usize],
    front_matter_sections: &mut [String],
    stripped_entries: &mut [String],
    stripped_gaps: &mut [String],
    stripped_tails: &mut [String],
) -> Vec<usize> {
    let doc_hrefs: Vec<String> = opf
        .get_content_html_hrefs()
        .iter()
        .map(|href| links::normalize_path(&links::percent_decode(href)))
        .collect();
    let wrapper_anchors: Vec<std::collections::HashSet<String>> = opf
        .get_content_html_paths()
        .iter()
        .map(|path| {
            std::fs::read_to_string(path)
                .map(|html| links::scan_document_anchors(&html))
                .unwrap_or_default()
        })
        .collect();
    // Each nav entry's own index until it turns out to share a target.
    let mut owners: Vec<usize> = (0..nav_points.len()).collect();
    let mut claimed: std::collections::HashMap<NcxTarget, usize> = std::collections::HashMap::new();

    for (nav_index, point) in nav_points.iter().enumerate() {
        let Some(file) = doc_hrefs.iter().position(|href| *href == point.file_href) else {
            continue;
        };

        let at_file_start = point.fragment.is_none()
            || point.fragment.as_ref().is_some_and(|fragment| {
                wrapper_anchors
                    .get(file)
                    .is_some_and(|anchors| anchors.contains(fragment))
            });

        // A file without dictionary entries is emitted as one front-matter
        // section. Anchors survived its cleanup, while a bare file target (or
        // an id on its html/body wrapper) means the section start.
        if let Some(section) = front_matter_files.iter().position(|&f| f == file) {
            let target = if at_file_start {
                Some(0)
            } else {
                let fragment = point.fragment.as_deref().unwrap_or_default();
                links::scan_anchors(&front_matter_sections[section])
                    .into_iter()
                    .find(|anchor| anchor.name == fragment)
                    .map(|anchor| anchor.offset)
            };
            if let Some(offset) = target {
                let key = (0u8, section, point.fragment.clone());
                if claim_ncx_target(&mut claimed, &mut owners, nav_index, key) {
                    insert_dictionary_ncx_marker(
                        &mut front_matter_sections[section],
                        offset,
                        nav_index,
                    );
                }
            }
            continue;
        }

        // A dictionary file begins with the run immediately before its first
        // entry. The run can be empty; adding the marker there still places a
        // bare file target exactly before that entry. A file target and an
        // entry target name the same place, so both claim the entry's key.
        if at_file_start {
            if let Some(i) = entry_files.iter().position(|&f| f == file) {
                if claim_ncx_target(&mut claimed, &mut owners, nav_index, (2u8, i, None)) {
                    insert_dictionary_ncx_marker(&mut stripped_gaps[i], 0, nav_index);
                }
            }
            continue;
        }

        let fragment = point.fragment.as_deref().unwrap_or_default();
        let mut placed = false;
        for (i, &entry_file) in entry_files.iter().enumerate() {
            if entry_file != file {
                continue;
            }

            // The run before the entry is where alphabet headings normally
            // live. Search it before the entry to preserve source order.
            if let Some(anchor) = links::scan_anchors(&stripped_gaps[i])
                .into_iter()
                .find(|anchor| anchor.name == fragment)
            {
                let key = (1u8, i, Some(fragment.to_string()));
                if claim_ncx_target(&mut claimed, &mut owners, nav_index, key) {
                    insert_dictionary_ncx_marker(&mut stripped_gaps[i], anchor.offset, nav_index);
                }
                placed = true;
                break;
            }

            let entry_start = idx_entry_id(&entries[i].html_content).as_deref() == Some(fragment)
                || fragment == format!("hw_{}", entries[i].headword);
            let target = if entry_start {
                Some(0)
            } else {
                links::scan_anchors(&stripped_entries[i])
                    .into_iter()
                    .find(|anchor| anchor.name == fragment)
                    .map(|anchor| anchor.offset)
            };
            if let Some(offset) = target {
                // An entry id and a headword spelling name one entry, and a
                // bare file target names the file's first one, so every one of
                // them shares this key.
                let key = (
                    2u8,
                    i,
                    if entry_start {
                        None
                    } else {
                        Some(fragment.to_string())
                    },
                );
                if claim_ncx_target(&mut claimed, &mut owners, nav_index, key) {
                    insert_dictionary_ncx_marker(&mut stripped_entries[i], offset, nav_index);
                }
                placed = true;
                break;
            }
        }

        if placed {
            continue;
        }
        if let Some(tail) = tail_gap_files.iter().position(|&f| f == file) {
            if let Some(anchor) = links::scan_anchors(&stripped_tails[tail])
                .into_iter()
                .find(|anchor| anchor.name == fragment)
            {
                let key = (3u8, tail, Some(fragment.to_string()));
                if claim_ncx_target(&mut claimed, &mut owners, nav_index, key) {
                    insert_dictionary_ncx_marker(
                        &mut stripped_tails[tail],
                        anchor.offset,
                        nav_index,
                    );
                }
            }
        }
    }

    owners
}

/// Resolve the markers in the final byte stream into the fields a KF7 NCX
/// stores. Entries are sorted by their assembled positions because the
/// dictionary writer moves all front matter ahead of its entries; the KF7
/// writer then reorders the nested rows breadth-first.
///
/// `owners` says which nav entry's marker each entry resolves through; a row
/// that names a place an earlier row already names shares that row's offset
/// instead of getting a marker of its own. Spans then follow the book rule: a
/// row runs to the nearest entry that begins later at the same or a shallower
/// depth, and only the last row of a same-offset, same-depth group owns the
/// span (kindlegen writes the earlier ones zero-length).
fn build_dictionary_ncx_entries(
    nav_points: &[crate::nav::NavPoint],
    text: &[u8],
    owners: &[usize],
) -> Vec<crate::kf8::Kf7NcxEntry> {
    let mut resolved: Vec<(usize, String, usize, String)> = Vec::new();
    let mut unresolved = 0usize;
    for (i, point) in nav_points.iter().enumerate() {
        let marker = dictionary_ncx_marker(owners[i]);
        match find_bytes(text, marker.as_bytes()) {
            Some(at) => resolved.push((
                at + marker.len(),
                point.label.clone(),
                point.depth,
                point.class.clone(),
            )),
            None => unresolved += 1,
        }
    }

    resolved.sort_by_key(|(offset, _, _, _)| *offset);
    let total = text.len();
    let mut spans: Vec<(usize, usize, String, String)> = Vec::with_capacity(resolved.len());
    for (i, (offset, label, depth, class)) in resolved.iter().enumerate() {
        let end = resolved[i + 1..]
            .iter()
            .filter(|(next, _, next_depth, _)| next > offset && next_depth <= depth)
            .map(|(next, _, _, _)| *next)
            .min()
            .unwrap_or(total);
        let repeated_later = resolved[i + 1..]
            .iter()
            .any(|(next, _, next_depth, _)| next == offset && next_depth == depth);
        spans.push((
            *offset,
            if repeated_later {
                0
            } else {
                end.saturating_sub(*offset)
            },
            label.clone(),
            class.clone(),
        ));
    }

    let mut out = Vec::with_capacity(spans.len());
    for (i, (offset, length, label, class)) in spans.iter().enumerate() {
        let depth = resolved[i].2;
        out.push(crate::kf8::Kf7NcxEntry {
            offset: *offset,
            length: *length,
            label: label.clone(),
            depth,
            class: class.clone(),
        });
    }

    if unresolved > 0 {
        eprintln!(
            "Dictionary NCX: {unresolved} navigation target(s) could not be resolved and were \
             omitted"
        );
    }
    out
}

/// Build the KF7 NCX index entries for a book from its nav document and the
/// offsets recorded while assembling the KF7 text.
///
/// Every nav entry that resolves to a place in the text gets a row with its
/// own label and depth — the TOC a pre-2012 engine reads, and one entry per
/// source entry. Spans follow the same rule the KF8 index uses: a row runs to
/// the nearest entry that begins later at the same or a shallower depth, and
/// when several rows share an offset at one depth only the last of them owns
/// the span, which is what kindlegen writes for a repeated target (its
/// earlier rows are zero-length). Rows are fed in text order so spans can be
/// cut; `build_kf7_ncx_indx` writes them in kindlegen's breadth-first order.
fn build_book_ncx_entries(
    nav_points: &[crate::nav::NavPoint],
    text: &Kf7Text,
) -> Vec<crate::kf8::Kf7NcxEntry> {
    let mut rows: Vec<(usize, usize, String, String)> = Vec::new();
    for point in nav_points {
        if point.label.is_empty() {
            continue;
        }
        let Some(file) = text.hrefs.iter().position(|href| *href == point.file_href) else {
            continue;
        };
        let offset = match point.fragment.as_deref() {
            None => text.doc_start[file],
            Some(fragment) => match text.anchors.get(file).and_then(|m| m.get(fragment)) {
                Some(offset) => *offset,
                None if text
                    .wrapper_anchors
                    .get(file)
                    .is_some_and(|wrappers| wrappers.contains(fragment)) =>
                {
                    text.doc_start[file]
                }
                None => continue,
            },
        };
        if offset < text.bytes.len() {
            rows.push((
                offset,
                point.depth,
                point.label.clone(),
                point.class.clone(),
            ));
        }
    }

    // Text order, which is the order the index is written in and the order a
    // reader walks the Go To list in.
    rows.sort_by_key(|(offset, _, _, _)| *offset);
    let total = text.bytes.len();
    let mut out = Vec::with_capacity(rows.len());
    for (i, (offset, depth, label, class)) in rows.iter().enumerate() {
        let end = rows
            .iter()
            .map(|(next, next_depth, _, _)| (*next, *next_depth))
            .filter(|(next, next_depth)| next > offset && next_depth <= depth)
            .map(|(next, _)| next)
            .min()
            .unwrap_or(total);
        let repeated_later = rows[i + 1..]
            .iter()
            .any(|(next, next_depth, _, _)| next == offset && next_depth == depth);
        out.push(crate::kf8::Kf7NcxEntry {
            offset: *offset,
            length: if repeated_later {
                0
            } else {
                end.saturating_sub(*offset)
            },
            label: label.clone(),
            depth: *depth,
            class: class.clone(),
        });
    }
    out
}

/// What `build_text_content_by_letter` returns: the merged body text, the
/// per-entry headword needles, the link placeholders still waiting to be
/// patched with real file positions, the gap text that sits between entries,
/// the opening bytes of each front-matter document with its spine index, and
/// the nav entry whose NCX marker each nav entry resolves through.
type AssembledDictionaryText = (
    Vec<u8>,
    Vec<Box<[u8]>>,
    Vec<PendingFilepos>,
    Vec<String>,
    Vec<(usize, Box<[u8]>)>,
    Vec<usize>,
);

/// Build text content for a dictionary, splitting at entry boundaries to stay
/// under Amazon's per-HTML-file size limit.
///
/// Entries are kept in file order (matching what `find_entry_positions` expects)
/// and split into sections separated by `<mbp:pagebreak/>` tags whenever the
/// accumulated section size would exceed 30 MB. A page break also closes every
/// source content document, which is where kindlegen's breaks sit; the source's
/// own breaks are kept.
///
/// Non-dictionary spine items (cover, usage guide, copyright, etc.) are included
/// before the dictionary entries so that front matter is preserved. The
/// `<mbp:frameset>` wrapper from the source dictionary HTML is also preserved,
/// as it is required for Kindle dictionary rendering.
#[allow(clippy::too_many_arguments)]
fn build_text_content_by_letter(
    opf: &OPFData,
    entries: &[DictionaryEntry],
    entry_files: &[usize],
    entry_gaps: &[String],
    tail_gaps: &[String],
    tail_gap_files: &[usize],
    files_with_entries: &std::collections::HashSet<usize>,
    nav_points: &[crate::nav::NavPoint],
    split: bool,
) -> AssembledDictionaryText {
    let doc_hrefs = opf.get_content_html_hrefs();
    let documents = links::build_document_index(&doc_hrefs);
    // Front-matter links come first in the merged body, so their placeholders
    // are the first ones the patch pass meets.
    let mut front_matter_links: Vec<PendingFilepos> = Vec::new();
    // Collect non-dictionary spine items (front matter) and extract styles
    let mut front_matter_sections: Vec<String> = Vec::new();
    let mut front_matter_files: Vec<usize> = Vec::new();
    let mut dict_styles: Vec<String> = Vec::new();
    let mut seen_style_blocks: HashSet<String> = HashSet::new();
    let mut seen_css_paths: HashSet<std::path::PathBuf> = HashSet::new();
    // Links that named no file, so the same missing sheet is reported once
    // however many files link it.
    let mut warned_hrefs: HashSet<String> = HashSet::new();
    let mut has_frameset = false;
    let body_re = Regex::new(r"(?s)<body[^>]*>(.*?)</body>").unwrap();
    let style_re = Regex::new(r"(?s)<style[^>]*>.*?</style>").unwrap();
    // `<head profile="...">` is legal and used in the wild; the old bare-tag
    // pattern matched neither it nor anything inside it, so such a dictionary
    // shipped with no CSS at all (issue #40).
    let head_re = Regex::new(r"(?s)<head\b[^>]*>.*?</head>").unwrap();
    let link_re = Regex::new(r"(?i)<link\b[^>]*>").unwrap();
    let head_in_body_re = Regex::new(r"(?is)<head\b[^>]*>.*?</head>\s*").unwrap();
    let href_re = Regex::new(r#"(?i)\bhref\s*=\s*["']([^"']+)["']"#).unwrap();
    for (file_index, html_path) in opf.get_content_html_paths().iter().enumerate() {
        if let Ok(content) = std::fs::read_to_string(html_path) {
            if content.contains("<idx:entry") {
                // Collect styles from EVERY dictionary file, not just the first.
                // A dictionary split across files used to lose every sheet after
                // the first one (issue #40).
                if let Some(head_match) = head_re.find(&content) {
                    let head = head_match.as_str();
                    for m in style_re.find_iter(head) {
                        let block = m.as_str().to_string();
                        if seen_style_blocks.insert(block.clone()) {
                            dict_styles.push(block);
                        }
                    }
                    // External stylesheets never reached this path at all, so a
                    // dictionary keeping its CSS in a file got nothing. Each
                    // link is relative to the file that writes it — see
                    // `linked_stylesheet_path`.
                    for link in link_re.find_iter(head) {
                        let tag = link.as_str();
                        if !tag.to_ascii_lowercase().contains("stylesheet") {
                            continue;
                        }
                        let Some(href) = href_re.captures(tag).map(|c| c[1].to_string()) else {
                            continue;
                        };
                        // kindle: URIs are resource references, not files.
                        if href.starts_with("kindle:") {
                            continue;
                        }
                        let decoded = links::percent_decode(&href);
                        // The link is relative to the file that writes it, which
                        // is not necessarily the OPF's own directory.
                        let Some(css_path) =
                            linked_stylesheet_path(html_path, &opf.base_dir, &decoded)
                        else {
                            // A dictionary takes its whole stylesheet from this
                            // scan, so a link naming nothing costs it every rule
                            // in that sheet and says so now.
                            if !is_external_href(&href) && warned_hrefs.insert(href.clone()) {
                                warn_missing_stylesheet(html_path, &opf.base_dir, &href);
                            }
                            continue;
                        };
                        let key = css_path.canonicalize().unwrap_or_else(|_| css_path.clone());
                        if !seen_css_paths.insert(key) {
                            continue;
                        }
                        if let Ok(css) = std::fs::read_to_string(&css_path) {
                            dict_styles.push(format!("<style type=\"text/css\">{css}</style>"));
                        }
                    }
                }
                if content.contains("<mbp:frameset") {
                    has_frameset = true;
                }
                if files_with_entries.contains(&file_index) {
                    // Its text arrives through the entry chunking below.
                    continue;
                }
                // Carries idx markup but produced no entry, so nothing else
                // will emit it. Read as front matter rather than dropped.
            }
            // Non-dictionary file: extract its body and keep the classes for
            // now. The stylesheet is compiled after every file has been read,
            // and the TOC's `.toctext { text-indent: 1em }` has to reach this
            // body as `width="1em"` before the strip removes the class.
            //
            // The `<head><guide></guide></head>` a strip would leave behind is
            // dropped here instead: the assembler writes the document's one
            // real head, and a second one in mid-body is junk the reader has
            // to skip past.
            let centred = translate_css_for_legacy_readers(&content);
            let body = match body_re.captures(&centred) {
                Some(cap) => cap.get(1).unwrap().as_str().trim().to_string(),
                None => centred,
            };
            let body = head_in_body_re.replace_all(&body, "").into_owned();
            let doc_href = doc_hrefs.get(file_index).map(|s| s.as_str()).unwrap_or("");
            let (body, pending) =
                replace_hrefs_with_filepos(&body, doc_href, file_index, &documents, true);
            front_matter_links.extend(pending);
            front_matter_sections.push(body);
            front_matter_files.push(file_index);
        }
    }

    // Build dictionary sections, splitting at entry boundaries to stay under 30MB.
    // Entries stay in file order so find_entry_positions can locate them sequentially.
    //
    // The strip_idx_markup pass is the dominant cost on large dictionaries
    // (~500k entries * ~20 regex passes each). Parallelise the pure function
    // with rayon, then stitch chunks serially to preserve entry ordering and
    // the 30MB section boundary math.
    //
    // The stylesheet is compiled into inline legacy markup first (issue #57).
    // The Kindle lookup popup applies no CSS at all, so a dictionary whose
    // styling lives in a `<style>` block renders in the reader's default face
    // no matter how the sheet is written. kindlegen resolves the rules at
    // build time instead, and this does the same. It runs before the strip so
    // that rules written against `idx:orth` and friends still find their
    // elements; the tags they produce survive the strip, which only removes
    // the `idx:` markup itself.
    use rayon::prelude::*;
    let compiled_css = crate::dict_css::compile_style_blocks(&dict_styles.concat());
    // Front matter gets the same stylesheet treatment as the entries. The TOC
    // is the reason: kindlegen compiles its `.toctext` indentation to
    // `<p width="1em">`, while a front-matter body stripped before this pass
    // lost the class and shipped as a flat `<p>`.
    for section in &mut front_matter_sections {
        let inlined = crate::dict_css::apply(section, &compiled_css.effects);
        *section = strip_idx_markup_preserving_ids(&inlined);
    }
    // Cross-references are rewritten here, per entry, and deliberately before
    // the needles below are cut: replacing an href changes the entry's byte
    // length, and a needle taken from the pre-rewrite text would match
    // nothing in the finished blob, which is issue #27 all over again. What
    // goes in is the fixed-width `filepos=XXXXXXXXXX` placeholder, so from
    // this point on nothing changes length again and the digits can be filled
    // in once the entry offsets are known (issue #54).
    let rewritten: Vec<(String, Vec<PendingFilepos>)> = entries
        .par_iter()
        .enumerate()
        .map(|(i, entry)| {
            let inlined = crate::dict_css::apply(&entry.html_content, &compiled_css.effects);
            let stripped = strip_idx_markup_preserving_ids(&inlined);
            let file = entry_files.get(i).copied().unwrap_or(0);
            let doc_href = doc_hrefs.get(file).map(|s| s.as_str()).unwrap_or("");
            replace_hrefs_with_filepos(&stripped, doc_href, file, &documents, true)
        })
        .collect();
    let mut entry_links: Vec<PendingFilepos> = Vec::new();
    let mut stripped_entries: Vec<String> = Vec::with_capacity(rewritten.len());
    for (text, pending) in rewritten {
        entry_links.extend(pending);
        stripped_entries.push(text);
    }

    // The runs between entries, cleaned the same way (issue #42). An entry
    // contribution ends with `<hr/>`, so a run that starts with a rule of its
    // own would draw a second one; the front of each run is trimmed of that
    // and whitespace. A page break is left alone: kindlegen keeps the source's
    // breaks, and those are what separate the entries in a PyGlossary build.
    let mut stripped_gaps: Vec<String> = entry_gaps
        .par_iter()
        .map(|gap| trim_leading_separators(&strip_idx_markup_preserving_ids(gap)))
        .collect();
    let mut stripped_tails: Vec<String> = tail_gaps
        .par_iter()
        .map(|gap| trim_leading_separators(&strip_idx_markup_preserving_ids(gap)))
        .collect();

    let ncx_owners = insert_dictionary_ncx_markers(
        opf,
        nav_points,
        entries,
        entry_files,
        tail_gap_files,
        &front_matter_files,
        &mut front_matter_sections,
        &mut stripped_entries,
        &mut stripped_gaps,
        &mut stripped_tails,
    );

    // Keep the opening bytes of each entry's own contribution to the blob.
    // These are what `find_entry_positions` anchors on: the exact byte string
    // this entry put into the text, rather than a guess at which markup shape
    // its headword ended up wearing (issue #27).
    let entry_needles: Vec<Box<[u8]>> = stripped_entries
        .par_iter()
        .map(|s| entry_needle(s))
        .collect();

    let mut dict_sections: Vec<String> = Vec::new();
    let mut current_chunk = String::new();

    for (i, stripped) in stripped_entries.iter().enumerate() {
        let gap = stripped_gaps.get(i).map(String::as_str).unwrap_or("");
        if split
            && !current_chunk.is_empty()
            && current_chunk.len() + gap.len() + stripped.len() > KINDLE_HTML_SIZE_LIMIT
        {
            // A split section is its own HTML document, so kindlegen puts a
            // page break at that boundary too. Keep it off a section that
            // already ends in one, which is what a source break leaves behind.
            if !current_chunk.trim_end().ends_with("<mbp:pagebreak/>") {
                current_chunk.push_str("<mbp:pagebreak/>");
            }
            dict_sections.push(current_chunk);
            current_chunk = String::new();
        }
        current_chunk.push_str(gap);
        current_chunk.push_str(stripped);

        // The source files are the page boundaries kindlegen writes, not the
        // entries: the Wadoku OPF has 71 content files and kindlegen puts a
        // break after each one. Emit the file's tail here, where it belongs,
        // rather than after the last entry of the whole dictionary.
        let last_in_file = entry_files.get(i + 1).copied() != entry_files.get(i).copied();
        if last_in_file {
            let file = entry_files.get(i).copied().unwrap_or(0);
            if let Some(tail_index) = tail_gap_files.iter().position(|&f| f == file) {
                current_chunk.push_str(&stripped_tails[tail_index]);
            }
            // The final document gets the body tail's break, which the
            // assembler writes after the frameset; every earlier document
            // needs its own here.
            if i + 1 < stripped_entries.len()
                && !current_chunk.trim_end().ends_with("<mbp:pagebreak/>")
            {
                current_chunk.push_str("<mbp:pagebreak/>");
            }
        }
    }
    if !current_chunk.is_empty() {
        dict_sections.push(current_chunk);
    }

    if split {
        eprintln!(
            "Kindle limits: split {} entries into {} sections",
            entries.len(),
            dict_sections.len()
        );
    }

    // Check total section count
    let total_sections = front_matter_sections.len() + dict_sections.len();
    if split && total_sections > KINDLE_HTML_FILE_LIMIT {
        eprintln!(
            "Warning: {} total HTML sections exceeds the Kindle limit of {} files",
            total_sections, KINDLE_HTML_FILE_LIMIT
        );
    }

    // Join front matter with pagebreaks
    let fm_body = front_matter_sections.join("<mbp:pagebreak/>");

    // The sections are concatenated: every one but the last already ends with
    // the page break its source-document boundary wrote. The result is wrapped
    // in <mbp:frameset> if the source dictionary HTML used one (required for
    // Kindle dictionary rendering).
    let dict_body = dict_sections.concat();
    let dict_body = if has_frameset {
        format!("<mbp:frameset>{}</mbp:frameset>", dict_body)
    } else {
        dict_body
    };

    // Combine front matter and dictionary
    let merged_body = if fm_body.is_empty() {
        dict_body
    } else {
        format!("{}<mbp:pagebreak/>{}", fm_body, dict_body)
    };

    // A dictionary ships no stylesheet in its `<head>`. Firmware 5.16 answers
    // `InvalidBookException: BadFormat` at book init for a MOBI6 dictionary
    // whose first text fragment carries a `<style>` element — "The selected item
    // could not be opened" — and opens the same build without it; kindlegen's
    // MOBI7 output carries none either. Everything that can be written as
    // legacy markup is already compiled into the entries above, which is where
    // the lookup popup and the book view read it; the residual sheet only ever
    // served the book view's own margins and indentation.
    let style_block = String::new();
    let (guide_block, guide_links) = build_guide_block(opf, &documents);
    // The guide is the head's only child, the way kindlegen writes it.
    let combined = format!(
        "<html><head>{}{}</head><body>{}  <mbp:pagebreak/></body></html>",
        guide_block, style_block, merged_body
    );
    // Document order in the finished blob: the guide (in the head), then front
    // matter, then entries. The patch pass walks the placeholders in the same
    // order, scanning for them rather than trusting an offset.
    let mut pending_links = guide_links;
    pending_links.extend(front_matter_links);
    pending_links.extend(entry_links);
    // Where each front-matter document begins, taken from its own opening
    // bytes: a document with no entries is one section, and its start is what
    // a link or a guide reference to the document itself has to land on.
    let front_matter_needles: Vec<(usize, Box<[u8]>)> = front_matter_files
        .iter()
        .zip(front_matter_sections.iter())
        .map(|(file, section)| (*file, entry_needle(section)))
        .collect();
    (
        combined.into_bytes(),
        entry_needles,
        pending_links,
        stripped_gaps,
        front_matter_needles,
        ncx_owners,
    )
}

/// Trim any run of whitespace and `<hr/>` from the front of a between-entries
/// run.
///
/// The entry before it already wrote the rule, so replaying the source's own
/// separator here would draw it twice. A page break is deliberately not in
/// this list: kindlegen passes the source's breaks through, and removing them
/// would make a PyGlossary dictionary lose the only breaks it has.
fn trim_leading_separators(text: &str) -> String {
    let mut rest = text.trim_start();
    loop {
        let before = rest;
        for sep in ["<hr/>", "<hr />", "<hr>"] {
            if let Some(stripped) = rest.strip_prefix(sep) {
                rest = stripped.trim_start();
            }
        }
        if rest.len() == before.len() {
            break;
        }
    }
    rest.to_string()
}

/// The two ways a document carries stylesheet markup: a `<style>` block and a
/// `<link>` tag. Shared by the collector and the stripper so the two cannot
/// disagree about what counts as a sheet.
fn stylesheet_markup_re() -> &'static Regex {
    use std::sync::OnceLock;
    static MARKUP: OnceLock<Regex> = OnceLock::new();
    MARKUP.get_or_init(|| Regex::new(r"(?is)<style\b[^>]*>.*?</style>|<link\b[^>]*>").unwrap())
}

/// What a reflowable book compiles into legacy markup for its KF7 half.
///
/// A MOBI6 reader applies no stylesheet at all — the same gap the dictionary
/// popup has (issue #57) — so the KF7 half of a `--legacy-mobi` book has to say
/// its CSS in markup or say nothing. kindlegen resolves the rules at build
/// time, and [`crate::dict_css`] is that resolution measured rule for rule, so
/// a book runs its sheet through the same compiler.
///
/// Only what the spine documents actually link is collected: a `<style>` block
/// inside one of them, or a `<link rel="stylesheet">` naming a file. A sheet
/// the manifest declares but no page links cannot reach a reader's page, and
/// compiling it would style text no stylesheet ever touched — a cover-only
/// sheet is the usual case.
///
/// Measured on kindlegen 2.9: `h1 { font-weight: bold; color: green;
/// text-align: center }` ships as `<h1 align="center"><font color="green"><b>`,
/// a class rule resolves the same way, and the `<style>` block and the `<link>`
/// are gone from the KF7 head.
///
/// A book with no stylesheet at all comes back with no effects, and that is
/// still the pass that transliterates a `<pre>` and removes an inline
/// `display:none`: measured on kindlegen 2.9 with no `<style>` block anywhere,
/// both still happen. The caller decides whether the package is reflowable and
/// runs this only for one that is; page-based content keeps its own markup.
fn compile_book_css(
    opf: &OPFData,
    documents: &[(std::path::PathBuf, String)],
) -> crate::dict_css::Effects {
    // One pass per document, in document order, so two sheets keep the order a
    // reader would cascade them in. `<style>` is matched whole; `<link>` is a
    // candidate until its attributes say what it names.
    let inner_re = Regex::new(r"(?is)<style\b[^>]*>(.*?)</style>").unwrap();
    let href_re = Regex::new(r#"(?i)\bhref\s*=\s*["']([^"']+)["']"#).unwrap();
    let mut css = String::new();
    let mut seen_blocks: HashSet<&str> = HashSet::new();
    let mut seen_paths: HashSet<std::path::PathBuf> = HashSet::new();

    for (document, content) in documents {
        for markup in stylesheet_markup_re().find_iter(content) {
            let markup = markup.as_str();
            let lower = markup.to_ascii_lowercase();
            if lower.starts_with("<style") {
                if let Some(block) = inner_re.captures(markup) {
                    let text = block.get(1).unwrap().as_str();
                    // A sheet every chapter repeats verbatim is one sheet.
                    if seen_blocks.insert(text) {
                        css.push_str(text);
                        css.push('\n');
                    }
                }
                continue;
            }
            // A `<link>` is a stylesheet only when it says so; a `rel="next"`
            // or `rel="author"` points elsewhere.
            if !lower.contains("stylesheet") && !lower.contains(".css") {
                continue;
            }
            let Some(href) = href_re.captures(markup).map(|c| c[1].to_string()) else {
                continue;
            };
            // A `kindle:` URI names a resource inside the book, not a file on
            // disk. The KF8 flow link is one of these and has nothing to read.
            if href.starts_with("kindle:") {
                continue;
            }
            let decoded = links::percent_decode(&href);
            let Some(css_path) = linked_stylesheet_path(document, &opf.base_dir, &decoded) else {
                // A link naming nothing already warned during the KF8 pass.
                continue;
            };
            let key = css_path.canonicalize().unwrap_or_else(|_| css_path.clone());
            if !seen_paths.insert(key) {
                continue;
            }
            if let Ok(sheet) = std::fs::read_to_string(&css_path) {
                css.push_str(&sheet);
                css.push('\n');
            }
        }
    }

    crate::dict_css::compile(&css).effects
}

/// Remove the stylesheet markup a MOBI6 reader cannot use from KF7 text.
///
/// Measured on kindlegen 2.9: the KF7 head is the guide and nothing else — the
/// `<style>` blocks and `<link rel="stylesheet">` elements that carried the
/// rules are gone, and what is left of them is the markup they compiled to.
/// kindling used to ship both, so a book kept a link naming a file the MOBI6
/// stream does not contain. A `kindle:flow:` link never reaches here; it is
/// dropped earlier, in [`strip_kf8_flow_links`].
///
/// Only stylesheet references are taken out: a `<link rel="next">` is none of
/// this function's business. A document with nothing to take out comes back
/// borrowed, so the common book without a sheet costs no copy.
fn strip_legacy_stylesheet_markup(html: &str) -> std::borrow::Cow<'_, str> {
    let mut out: Option<String> = None;
    let mut last = 0usize;
    for m in stylesheet_markup_re().find_iter(html) {
        let markup = m.as_str();
        let lower = markup.to_ascii_lowercase();
        // `<style>` is the sheet itself. A `<link>` is a sheet reference when
        // its rel says stylesheet or its href names a `.css` file, which covers
        // both spellings a source writes.
        let is_sheet =
            lower.starts_with("<style") || lower.contains("stylesheet") || lower.contains(".css");
        if !is_sheet {
            continue;
        }
        let out = out.get_or_insert_with(|| String::with_capacity(html.len()));
        out.push_str(&html[last..m.start()]);
        last = m.end();
    }
    let Some(mut out) = out else {
        return std::borrow::Cow::Borrowed(html);
    };
    out.push_str(&html[last..]);
    std::borrow::Cow::Owned(out)
}

/// Say in markup what this stream says in CSS, because a MOBI6 reader has no
/// CSS.
///
/// The KF7 half of a dual-format file is read by devices that apply no
/// stylesheet at all, the same way the dictionary lookup popup does not
/// (issue #57). Anything carrying layout in a `style` attribute is therefore
/// inert on exactly the devices that half exists for.
///
/// Two things are translated, and only two (issue #58):
///
/// * `text-align:center` on a wrapper becomes the legacy `align="center"`
///   attribute, which those readers do honor. This is what kindlegen writes
///   for the same intent. Every `--legacy-mobi` comic page is wrapped in one
///   of these, so without it no page is centered on the old hardware.
/// * `position:absolute` is dropped. It is KF8 markup with nothing to
///   position against here; the comic builder's Panel View block is a
///   `position:absolute` div per panel, and kindlegen reduces the same block
///   to bare `<div></div>` children.
///
/// Every other `style` attribute is left alone. A KF7 reader ignores them, so
/// removing them would only churn bytes, and a blanket strip is the kind of
/// change that quietly takes something load-bearing with it.
fn translate_css_for_legacy_readers(html: &str) -> String {
    use std::sync::OnceLock;
    static CENTER: OnceLock<Regex> = OnceLock::new();
    static ABSOLUTE: OnceLock<Regex> = OnceLock::new();
    // `text-align:center` as the whole declaration list, with optional
    // whitespace and trailing semicolon. Anything more elaborate is left for
    // the reader to ignore rather than guessed at.
    let center = CENTER.get_or_init(|| {
        Regex::new(r#"(?i)\s+style\s*=\s*"\s*text-align\s*:\s*center\s*;?\s*""#).unwrap()
    });
    let absolute = ABSOLUTE.get_or_init(|| {
        Regex::new(r#"(?i)\s+style\s*=\s*"[^"]*position\s*:\s*absolute[^"]*""#).unwrap()
    });
    // A viewport is a fixed-layout instruction, and KF7 has no fixed layout.
    static VIEWPORT: OnceLock<Regex> = OnceLock::new();
    let viewport = VIEWPORT
        .get_or_init(|| Regex::new(r#"(?is)<meta\b[^>]*name\s*=\s*"viewport"[^>]*>\s*"#).unwrap());

    let mut out = std::borrow::Cow::Borrowed(html);
    if out.contains("text-align") {
        out = std::borrow::Cow::Owned(center.replace_all(&out, " align=\"center\"").to_string());
    }
    if out.contains("position") {
        out = std::borrow::Cow::Owned(absolute.replace_all(&out, "").to_string());
    }
    if out.contains("viewport") {
        out = std::borrow::Cow::Owned(viewport.replace_all(&out, "").to_string());
    }
    out.into_owned()
}

/// Remove `<link ... href="kindle:flow:...">` elements from KF7 text.
///
/// The KF7 stream has no flow records, so the link can only ever be dead. It is
/// dropped rather than rewritten because the CSS it points at lives in the KF8
/// half, which a MOBI6 device does not read.
fn strip_kf8_flow_links(text: &[u8]) -> Vec<u8> {
    use std::sync::OnceLock;
    static FLOW_LINK: OnceLock<Regex> = OnceLock::new();
    let re = FLOW_LINK.get_or_init(|| Regex::new(r#"(?i)<link\b[^>]*kindle:flow:[^>]*>"#).unwrap());
    let Ok(as_str) = std::str::from_utf8(text) else {
        return text.to_vec();
    };
    if !as_str.contains("kindle:flow:") {
        return text.to_vec();
    }
    re.replace_all(as_str, "").into_owned().into_bytes()
}

/// Replace Unicode space separators with a plain ASCII space.
///
/// Covers the no-break space and its narrow sibling, the fixed-width en/em
/// spaces, the thin and hair spaces, and the zero-width no-break space, which
/// is what a scraped headword picks up in place of a normal word gap.
fn normalize_exotic_spaces(label: &str) -> String {
    label
        .chars()
        .map(|c| match c {
            '\u{00A0}'
            | '\u{2007}'
            | '\u{202F}'
            | '\u{2000}'..='\u{200A}'
            | '\u{205F}'
            | '\u{3000}' => ' ',
            '\u{FEFF}' | '\u{200B}' => ' ',
            other => other,
        })
        .collect()
}

/// The other spellings of a label written with Romanian s or t: every
/// comma-below letter (ș ț, U+0218 to U+021B) as its cedilla form, and, in a
/// Romanian dictionary only, every cedilla letter (ş ţ) as its comma-below
/// form. Empty when the label has none of these letters.
fn romanian_letter_aliases(label: &str, romanian: bool) -> Vec<String> {
    let respell = |from: [char; 4], to: [char; 4]| -> Option<String> {
        label.contains(from).then(|| {
            label
                .chars()
                .map(|c| from.iter().position(|&f| f == c).map_or(c, |i| to[i]))
                .collect()
        })
    };
    let comma_below = ['Ș', 'ș', 'Ț', 'ț'];
    let cedilla = ['Ş', 'ş', 'Ţ', 'ţ'];
    let mut aliases: Vec<String> = respell(comma_below, cedilla).into_iter().collect();
    if romanian {
        aliases.extend(respell(cedilla, comma_below));
    }
    aliases
}

/// Longest prefix of an entry's stripped HTML that is safe to search for.
///
/// Truncated to a UTF-8 boundary so the needle is always a valid slice of what
/// landed in the blob. 48 bytes is enough to separate two entries that merely
/// start alike while staying cheap to hold for a 500k-entry dictionary, and
/// short enough that `pad_text_for_chunking` rarely lands a space inside it.
fn entry_needle(stripped: &str) -> Box<[u8]> {
    const NEEDLE_MAX: usize = 48;
    let mut end = stripped.len().min(NEEDLE_MAX);
    while end > 0 && !stripped.is_char_boundary(end) {
        end -= 1;
    }
    stripped.as_bytes()[..end].into()
}

/// The marker a declared ordered-list level draws.
///
/// Only the styles a source actually declares are represented. Everything
/// else, including an undeclared list, is [`ListStyle::Decimal`], which is
/// the one marker the MOBI7 popup is confirmed to draw (issue #16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListStyle {
    Decimal,
    LowerAlpha,
    UpperAlpha,
    LowerRoman,
    UpperRoman,
}

impl ListStyle {
    /// Read either spelling: the CSS `list-style-type` value, or the single
    /// letter of the legacy `type` attribute.
    fn parse(raw: &str) -> ListStyle {
        match raw.to_ascii_lowercase().as_str() {
            "lower-alpha" | "lower-latin" | "a" => ListStyle::LowerAlpha,
            "upper-alpha" | "upper-latin" | "A" => ListStyle::UpperAlpha,
            "lower-roman" | "i" => ListStyle::LowerRoman,
            "upper-roman" => ListStyle::UpperRoman,
            _ if raw == "A" => ListStyle::UpperAlpha,
            _ if raw == "I" => ListStyle::UpperRoman,
            _ => ListStyle::Decimal,
        }
    }

    /// The text of the `n`-th marker, 1-based, with its trailing dot.
    fn marker(&self, n: u32) -> String {
        match self {
            ListStyle::Decimal => format!("{n}."),
            ListStyle::LowerAlpha => format!("{}.", alpha_marker(n, false)),
            ListStyle::UpperAlpha => format!("{}.", alpha_marker(n, true)),
            ListStyle::LowerRoman => format!("{}.", roman_marker(n, false)),
            ListStyle::UpperRoman => format!("{}.", roman_marker(n, true)),
        }
    }
}

/// `a`, `b`, ... `z`, `aa`, `ab`, ... Bijective base 26, which is how an
/// ordered list counts rather than how a number does: there is no zero digit.
fn alpha_marker(n: u32, upper: bool) -> String {
    let mut out = Vec::new();
    let mut n = n;
    while n > 0 {
        let rem = ((n - 1) % 26) as u8;
        out.push(if upper { b'A' + rem } else { b'a' + rem });
        n = (n - 1) / 26;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// `i`, `ii`, `iii`, `iv`, ... Values past the table fall back to the number,
/// which is better than a wrong numeral and only happens past 3999.
fn roman_marker(n: u32, upper: bool) -> String {
    const TABLE: [(u32, &str); 13] = [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    if n == 0 || n > 3999 {
        return n.to_string();
    }
    let mut out = String::new();
    let mut n = n;
    for (value, numeral) in TABLE {
        while n >= value {
            out.push_str(numeral);
            n -= value;
        }
    }
    if upper { out.to_ascii_uppercase() } else { out }
}

/// Number the `<li>` items of every `<ol>` with an explicit `value="N"`
/// attribute, matching how kindlegen renders ordered lists for the MOBI7
/// dictionary popup.
///
/// reader-dict authors numbered senses as `<ol>` and lettered / roman
/// sub-senses as `<ol style="list-style-type:lower-alpha|lower-roman">`
/// (issue #16). The Kindle popup renderer ignores `list-style-type` CSS *and*
/// the `<ol type>` attribute; `strip_idx_markup`'s blanket `style=`/`class=`
/// removal (issue #6) dropped the only marker hint, so lists rendered with no
/// numbers at all (the symptom looked like `list-style-type: none`). kindlegen
/// drops the list CSS too, but writes the item number onto each `<li>` as
/// `value="N"`, which the popup *does* honor. We reproduce that: each `<ol>`
/// keeps its own 1-based counter, every nested `<ol>` restarts at 1, and
/// `<ul>` items are left alone (bullets need no number). `style=` / `class=`
/// are still removed from the list tags, keeping the issue #6 fix intact.
///
/// A level that declares a lettered or roman style is not written as a list
/// at all: it becomes `<div>` blocks with the marker as text (issue #56).
/// Each nested literal-marker level starts with three non-breaking spaces,
/// because plain blocks do not inherit the indentation their source lists had.
/// Every `<li>` left in an `<ol>` carries a `value`, because firmware 5.19.2
/// draws 65535 for an ordered item without one, where 5.18.1 draws nothing.
fn convert_list_markers(html: &str) -> String {
    use std::sync::OnceLock;
    static LIST_TAG: OnceLock<Regex> = OnceLock::new();
    static STYLE_DQ: OnceLock<Regex> = OnceLock::new();
    static STYLE_SQ: OnceLock<Regex> = OnceLock::new();
    static CLASS_DQ: OnceLock<Regex> = OnceLock::new();
    static CLASS_SQ: OnceLock<Regex> = OnceLock::new();
    static VALUE_NUM: OnceLock<Regex> = OnceLock::new();
    let list_tag = LIST_TAG.get_or_init(|| Regex::new(r"(?i)<(/?)(ol|ul|li)\b([^>]*)>").unwrap());
    let style_dq = STYLE_DQ.get_or_init(|| Regex::new(r#"(?i)\s+style\s*=\s*"[^"]*""#).unwrap());
    let style_sq = STYLE_SQ.get_or_init(|| Regex::new(r#"(?i)\s+style\s*=\s*'[^']*'"#).unwrap());
    let class_dq = CLASS_DQ.get_or_init(|| Regex::new(r#"(?i)\s+class\s*=\s*"[^"]*""#).unwrap());
    let class_sq = CLASS_SQ.get_or_init(|| Regex::new(r#"(?i)\s+class\s*=\s*'[^']*'"#).unwrap());
    let value_num =
        VALUE_NUM.get_or_init(|| Regex::new(r#"(?i)\bvalue\s*=\s*["']?(\d+)"#).unwrap());
    static LIST_STYLE: OnceLock<Regex> = OnceLock::new();
    static TYPE_ATTR: OnceLock<Regex> = OnceLock::new();
    let list_style = LIST_STYLE.get_or_init(|| {
        Regex::new(r"(?i)list-style-type\s*:\s*(lower-alpha|lower-latin|upper-alpha|upper-latin|lower-roman|upper-roman|decimal)").unwrap()
    });
    let type_attr =
        TYPE_ATTR.get_or_init(|| Regex::new(r#"(?i)\s+type\s*=\s*["']?([aAiI1])["']?"#).unwrap());

    // Stack of per-list (style, next_value) counters. A nested <ol> pushes a
    // fresh counter, so each level numbers from 1 like kindlegen. `None` is a
    // <ul>, which gets no marker of any kind.
    let mut stack: Vec<(Option<ListStyle>, u32)> = Vec::new();
    let strip = |attrs: &str| -> String {
        let mut s = style_dq.replace_all(attrs, "").into_owned();
        s = style_sq.replace_all(&s, "").into_owned();
        s = class_dq.replace_all(&s, "").into_owned();
        class_sq.replace_all(&s, "").into_owned()
    };

    list_tag
        .replace_all(html, |caps: &regex::Captures| {
            let closing = &caps[1] == "/";
            let name = caps[2].to_ascii_lowercase();
            let attrs = &caps[3];
            match (closing, name.as_str()) {
                (true, "ol") | (true, "ul") => match stack.pop() {
                    // A lettered or roman level was written as blocks.
                    Some((Some(style), _)) if style != ListStyle::Decimal => "</div>".to_string(),
                    _ => format!("</{name}>"),
                },
                (true, "li") => match stack.last() {
                    Some((Some(style), _)) if *style != ListStyle::Decimal => "</div>".to_string(),
                    _ => "</li>".to_string(),
                },
                (false, "ol") | (false, "ul") => {
                    if name == "ul" {
                        stack.push((None, 1));
                        return format!("<ul{}>", strip(attrs));
                    }
                    // Read the declared marker style before the strip below
                    // throws the style attribute away. `list-style-type` is
                    // what reader-dict writes; the legacy `type` attribute is
                    // the other spelling.
                    let style = list_style
                        .captures(attrs)
                        .map(|c| ListStyle::parse(&c[1]))
                        .or_else(|| type_attr.captures(attrs).map(|c| ListStyle::parse(&c[1])))
                        .unwrap_or(ListStyle::Decimal);
                    stack.push((Some(style), 1));
                    if style != ListStyle::Decimal {
                        // A lettered or roman level is written as plain
                        // blocks, its items below carrying their marker as
                        // text, so it has no `type` to keep either.
                        let cleaned = type_attr.replace_all(&strip(attrs), "").into_owned();
                        return format!("<div{cleaned}>");
                    }
                    format!("<ol{}>", strip(attrs))
                }
                (false, "li") => {
                    let cleaned = strip(attrs);
                    // A nested plain-block list gets no indentation from the
                    // list it replaced. Keep its depth visible with literal
                    // non-breaking spaces, which survive the dictionary
                    // whitespace pass. The first literal-marker level needs
                    // no prefix; every literal-marker ancestor adds one step.
                    let literal_ancestors = stack
                        .iter()
                        .take(stack.len().saturating_sub(1))
                        .filter(|(style, _)| {
                            matches!(*style, Some(value) if value != ListStyle::Decimal)
                        })
                        .count();
                    match stack.last_mut() {
                        // Item of an ordered list with an explicit value: keep
                        // it and continue numbering from there (HTML semantics).
                        Some((Some(style), next)) => {
                            let n = match value_num.captures(&cleaned) {
                                Some(c) => c[1].parse().unwrap_or(*next),
                                None => *next,
                            };
                            *next = n + 1;
                            if *style == ListStyle::Decimal {
                                if value_num.is_match(&cleaned) {
                                    format!("<li{cleaned}>")
                                } else {
                                    format!("<li value=\"{n}\"{cleaned}>")
                                }
                            } else {
                                // A lettered or roman level: a plain block with
                                // the marker as text, not a list item (issue
                                // #56). Amazon's own Oxford dictionary marks
                                // its sub-senses with literal characters and no
                                // list markup. An ordered item without a
                                // `value` draws nothing on firmware 5.18.1 but
                                // 65535 on 5.19.2, so none may be left.
                                let cleaned = value_num.replace_all(&cleaned, "").into_owned();
                                let indent = "\u{a0}".repeat(literal_ancestors * 3);
                                format!("<div{cleaned}>{indent}{} ", style.marker(n))
                            }
                        }
                        // <ul> item (or a stray <li> outside any list): no number.
                        _ => format!("<li{cleaned}>"),
                    }
                }
                _ => caps[0].to_string(),
            }
        })
        .into_owned()
}

/// Strip idx: namespace tags from HTML, keeping only display content.
///
/// `pub(crate)` so the stylesheet compiler's tests can assert on the markup an
/// entry actually ships: this pass runs immediately after `dict_css::apply` on
/// every entry, and it is the one that takes the `class` and `style`
/// attributes off, so a compiler test that stopped at `apply` would be reading
/// a shape no reader ever sees.
pub(crate) fn strip_idx_markup(html: &str) -> String {
    strip_idx_markup_impl(html, true)
}

/// The dictionary assembler keeps source ids until after cross-references have
/// been resolved, then strips them from the finished text. kindlegen resolves
/// links before it drops an id, so a source anchor can still be a link target
/// even though it is absent from the shipped markup.
fn strip_idx_markup_preserving_ids(html: &str) -> String {
    strip_idx_markup_impl(html, false)
}

fn strip_idx_markup_impl(html: &str, drop_source_ids: bool) -> String {
    use std::sync::OnceLock;
    // kindlegen drops a <script> element, content and all, from a
    // dictionary's text (checked on a PyGlossary dictionary). Kept, its code
    // would be text in the entry. The validator lets a dictionary with one
    // build (issue #63), so it has to go here.
    static SCRIPT_RE: OnceLock<Regex> = OnceLock::new();
    let script_re = SCRIPT_RE
        .get_or_init(|| Regex::new(r"(?is)<script\b[^>]*?(?:/>|>.*?</script\s*>)").unwrap());
    let without_scripts = script_re.replace_all(html, "");
    let html: &str = &without_scripts;
    // HTML comments are markup too, and the device never renders them, so
    // kindlingen drops them. The Wadoku source writes 21,890 of them, one per
    // sub-headword, each an `<!--id:N-->` marker duplicating the `id` of the
    // element that follows it; all 21,890 used to reach the shipped text,
    // where the kindlegen build of the same data has none.
    static COMMENT_RE: OnceLock<Regex> = OnceLock::new();
    let comment_re = COMMENT_RE.get_or_init(|| Regex::new(r"(?s)<!--.*?-->").unwrap());
    let without_comments = comment_re.replace_all(html, "");
    let html: &str = &without_comments;
    // Hoist every regex into a process-wide OnceLock so
    // build_text_content_by_letter (called once per entry, 502k+ times on the
    // FR reader-dict) doesn't pay the regex compile cost per call. This used
    // to be 10M+ regex compilations per build.
    static XML_DECL: OnceLock<Regex> = OnceLock::new();
    static XMLNS: OnceLock<Regex> = OnceLock::new();
    static STYLE_RE: OnceLock<Regex> = OnceLock::new();
    static HEAD_RE: OnceLock<Regex> = OnceLock::new();
    static IFORM: OnceLock<Regex> = OnceLock::new();
    static INFL_EMPTY: OnceLock<Regex> = OnceLock::new();
    static INFL_FULL: OnceLock<Regex> = OnceLock::new();
    static INFL_SELF: OnceLock<Regex> = OnceLock::new();
    static ORTH_SELF: OnceLock<Regex> = OnceLock::new();
    static ORTH_OPEN: OnceLock<Regex> = OnceLock::new();
    static ORTH_CLOSE: OnceLock<Regex> = OnceLock::new();
    static SHORT_OPEN: OnceLock<Regex> = OnceLock::new();
    static SHORT_CLOSE: OnceLock<Regex> = OnceLock::new();
    static ENTRY_OPEN: OnceLock<Regex> = OnceLock::new();
    static ENTRY_CLOSE: OnceLock<Regex> = OnceLock::new();
    static CLASS_ATTR: OnceLock<Regex> = OnceLock::new();
    static CLASS_ATTR_SQ: OnceLock<Regex> = OnceLock::new();
    static STYLE_ATTR: OnceLock<Regex> = OnceLock::new();
    static STYLE_ATTR_SQ: OnceLock<Regex> = OnceLock::new();
    static WS: OnceLock<Regex> = OnceLock::new();
    static DOCTYPE_RE: OnceLock<Regex> = OnceLock::new();
    static HTML_OPEN: OnceLock<Regex> = OnceLock::new();
    static HTML_CLOSE: OnceLock<Regex> = OnceLock::new();
    static BODY_OPEN: OnceLock<Regex> = OnceLock::new();
    static BODY_CLOSE: OnceLock<Regex> = OnceLock::new();

    let xml_decl = XML_DECL.get_or_init(|| Regex::new(r"<\?xml[^?]*\?>\s*").unwrap());
    let xmlns = XMLNS.get_or_init(|| Regex::new(r#"\s+xmlns:\w+="[^"]*""#).unwrap());
    let style_re = STYLE_RE.get_or_init(|| Regex::new(r"(?s)<style[^>]*>.*?</style>").unwrap());
    let head_re = HEAD_RE.get_or_init(|| Regex::new(r"(?s)<head\b[^>]*>.*?</head>").unwrap());
    let iform = IFORM.get_or_init(|| Regex::new(r"<idx:iform[^/]*/>\s*").unwrap());
    // `<idx:infl>` carries no display content, so the whole element goes. The
    // patterns have to allow attributes: an inflection group is written
    // `<idx:infl inflgrp="verb">`, and matching only the bare tag left all 439
    // of the Wadoku dictionary's groups in the shipped text where kindlegen
    // has none. The open-tag pattern deliberately refuses a self-closing tag,
    // which has no `</idx:infl>` of its own, so its `.*?` cannot run on to the
    // next group's closing tag and swallow the content in between.
    let infl_empty =
        INFL_EMPTY.get_or_init(|| Regex::new(r"<idx:infl\b[^>]*[^/]>\s*</idx:infl>\s*").unwrap());
    let infl_full = INFL_FULL
        .get_or_init(|| Regex::new(r"(?s)\s*<idx:infl\b[^>]*[^/]>.*?</idx:infl>\s*").unwrap());
    let infl_self = INFL_SELF.get_or_init(|| Regex::new(r"\s*<idx:infl\b[^>]*/>\s*").unwrap());
    let orth_self = ORTH_SELF.get_or_init(|| Regex::new(r"<idx:orth[^>]*/>").unwrap());
    let orth_open = ORTH_OPEN.get_or_init(|| Regex::new(r"<idx:orth[^>]*>").unwrap());
    let orth_close = ORTH_CLOSE.get_or_init(|| Regex::new(r"</idx:orth>").unwrap());
    let short_open = SHORT_OPEN.get_or_init(|| Regex::new(r"<idx:short>\s*").unwrap());
    let short_close = SHORT_CLOSE.get_or_init(|| Regex::new(r"\s*</idx:short>").unwrap());
    let entry_open = ENTRY_OPEN.get_or_init(|| Regex::new(r"<idx:entry[^>]*>\s*").unwrap());
    let entry_close = ENTRY_CLOSE.get_or_init(|| Regex::new(r"\s*</idx:entry>").unwrap());
    let class_attr = CLASS_ATTR.get_or_init(|| Regex::new(r#"\s+class\s*=\s*"[^"]*""#).unwrap());
    let class_attr_sq =
        CLASS_ATTR_SQ.get_or_init(|| Regex::new(r#"\s+class\s*=\s*'[^']*'"#).unwrap());
    let style_attr = STYLE_ATTR.get_or_init(|| Regex::new(r#"\s+style\s*=\s*"[^"]*""#).unwrap());
    let style_attr_sq =
        STYLE_ATTR_SQ.get_or_init(|| Regex::new(r#"\s+style\s*=\s*'[^']*'"#).unwrap());
    // ASCII whitespace only, deliberately. `\s` in this crate is Unicode-aware
    // and matches U+00A0, so collapsing with it replaced every non-breaking
    // space with an ordinary one and folded runs of them into a single space.
    // That is a silent content change: a non-breaking space is the character
    // you reach for precisely when you do not want it collapsed, whether that
    // is indenting a sub-sense or holding a phrase together. kindlegen keeps
    // them (three in, three out, verified on the same source), and so does
    // this now.
    let ws = WS.get_or_init(|| Regex::new(r"[ \t\n\r\x0B\x0C]+").unwrap());
    let doctype_re = DOCTYPE_RE.get_or_init(|| Regex::new(r"(?i)<!DOCTYPE[^>]*>\s*").unwrap());
    let html_open = HTML_OPEN.get_or_init(|| Regex::new(r"(?i)<html\b[^>]*>\s*").unwrap());
    let html_close = HTML_CLOSE.get_or_init(|| Regex::new(r"(?i)\s*</html\s*>").unwrap());
    let body_open = BODY_OPEN.get_or_init(|| Regex::new(r"(?i)<body\b[^>]*>\s*").unwrap());
    let body_close = BODY_CLOSE.get_or_init(|| Regex::new(r"(?i)\s*</body\s*>").unwrap());

    // Fast-path bailouts: most entry-level HTML chunks do NOT contain XML
    // declarations, <head>, or xmlns: attributes, so avoid the regex scan
    // entirely when the fixed substring isn't present. The regex engine still
    // has to walk the full string even when no match exists.
    let mut result: std::borrow::Cow<str> = std::borrow::Cow::Borrowed(html);

    if result.contains("<?xml") {
        result = std::borrow::Cow::Owned(xml_decl.replace_all(&result, "").to_string());
    }

    if result.contains("xmlns:") {
        result = std::borrow::Cow::Owned(xmlns.replace_all(&result, "").to_string());
    }

    if result.contains("<head") {
        let style_block: String = head_re
            .find(&result)
            .map(|head_match| {
                style_re
                    .find_iter(head_match.as_str())
                    .map(|m| m.as_str().to_string())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .unwrap_or_default();
        let new_head = if style_block.is_empty() {
            "<head><guide></guide></head>".to_string()
        } else {
            format!("<head>{}<guide></guide></head>", style_block)
        };
        result =
            std::borrow::Cow::Owned(head_re.replace_all(&result, new_head.as_str()).to_string());
    }

    if result.contains("<idx:iform") {
        result = std::borrow::Cow::Owned(iform.replace_all(&result, "").to_string());
    }

    if result.contains("<idx:infl") {
        // Remove idx:infl tags and content
        result = std::borrow::Cow::Owned(infl_empty.replace_all(&result, "").to_string());
        result = std::borrow::Cow::Owned(infl_full.replace_all(&result, "").to_string());
        result = std::borrow::Cow::Owned(infl_self.replace_all(&result, "").to_string());
    }

    if result.contains("<idx:orth") {
        // Remove idx:orth tags but keep inner content (v0.5.0/lemma v1.0.0
        // behavior; h5 wrapping was breaking on-device popup routing).
        result = std::borrow::Cow::Owned(orth_self.replace_all(&result, "").to_string());
        result = std::borrow::Cow::Owned(orth_open.replace_all(&result, "").to_string());
    }
    if result.contains("</idx:orth>") {
        result = std::borrow::Cow::Owned(orth_close.replace_all(&result, "").to_string());
    }

    if result.contains("<idx:short>") {
        result = std::borrow::Cow::Owned(short_open.replace_all(&result, "").to_string());
    }
    if result.contains("</idx:short>") {
        result = std::borrow::Cow::Owned(short_close.replace_all(&result, "").to_string());
    }

    if result.contains("<idx:entry") {
        // Remove idx:entry open tags but keep inner content; the close tag
        // is handled below.
        result = std::borrow::Cow::Owned(entry_open.replace_all(&result, "").to_string());
    }
    if result.contains("</idx:entry>") {
        // Close the entry with a horizontal rule. The rule is what the Kindle
        // Publishing Guidelines ask for between entries, and entry_span /
        // is_entry_boundary key on it. The page break is not part of an entry:
        // kindlegen writes one at each source-document boundary, and kindling
        // does the same in `build_text_content_by_letter`. A source that
        // already carries one keeps it through the gap/tail pass.
        result = std::borrow::Cow::Owned(entry_close.replace_all(&result, "<hr/>").to_string());
    }

    // Number ordered-list items with `value="N"` so list markers render in the
    // Kindle dictionary popup, which ignores list-style-type CSS and <ol type>
    // (reader-dict, issue #16; this is what kindlegen emits). Runs before the
    // blanket style/class strip below and also clears style/class off the list
    // tags, so the strip below only has to handle the rest.
    if result.contains("<ol") || result.contains("<ul") || result.contains("<li") {
        result = std::borrow::Cow::Owned(convert_list_markers(&result));
    }

    // Strip class="..." and style="..." attributes from tag bodies.
    //
    // Kindle's library search preview and popup dictionary renderers do not
    // honor CSS; when an entry's <table>/<td>/<img> carries style or class
    // attributes, the preview engine bails mid-entry and shows raw tag text
    // like `li value="1">` (reader-dict, issue #6). kindlegen normalizes these
    // away; we do the same so the preview sees plain structural markup only.
    if result.contains("class") {
        result = std::borrow::Cow::Owned(class_attr.replace_all(&result, "").to_string());
        result = std::borrow::Cow::Owned(class_attr_sq.replace_all(&result, "").to_string());
    }
    if result.contains("style") {
        result = std::borrow::Cow::Owned(style_attr.replace_all(&result, "").to_string());
        result = std::borrow::Cow::Owned(style_attr_sq.replace_all(&result, "").to_string());
    }

    // Strip stray <html>/</html>/<body>/</body>/<!DOCTYPE ...> that leaked in
    // from the entry payload. The reader-dict DictFile template wraps each
    // definition in `<html>...</html>`; PyGlossary drops the opener but keeps
    // the closer, so every entry in a PyGlossary-produced MOBI carries an
    // orphan `</html>` that prematurely closes the outer document in the
    // merged rawml (reader-dict, issue #8). kindlegen normalizes these away.
    if result.contains("<!DOCTYPE") || result.contains("<!doctype") {
        result = std::borrow::Cow::Owned(doctype_re.replace_all(&result, "").to_string());
    }
    if result.contains("<html") || result.contains("<HTML") {
        result = std::borrow::Cow::Owned(html_open.replace_all(&result, "").to_string());
    }
    if result.contains("</html") || result.contains("</HTML") {
        result = std::borrow::Cow::Owned(html_close.replace_all(&result, "").to_string());
    }
    if result.contains("<body") || result.contains("<BODY") {
        result = std::borrow::Cow::Owned(body_open.replace_all(&result, "").to_string());
    }
    if result.contains("</body") || result.contains("</BODY") {
        result = std::borrow::Cow::Owned(body_close.replace_all(&result, "").to_string());
    }

    // Collapse whitespace
    result = std::borrow::Cow::Owned(ws.replace_all(&result, " ").to_string());

    // Strip source ids, as kindlegen does, after the class/style pass and
    // the whitespace collapse. An id is kept only on the elements kindlegen
    // keeps it on: form controls and elements carrying href, onclick or
    // title. A resolved source href has already become filepos, so the
    // rewrite marks that tag and the marker below preserves the id; a literal
    // source filepos gets no marker and is not by itself evidence. Every
    // other id is dropped, with the whitespace that preceded it
    // left as one space (kindlegen's own spacing: `<span id="a">` becomes
    // `<span >`). Running after the class strip is deliberate: the Wadoku
    // source writes `<div class="subheadword" id="N">`, and the class pass
    // removes the class and its leading space, leaving the id's space to
    // become the one before `>` that a kindlegen build has.
    if drop_source_ids
        && (result.contains("id")
            || result.contains("ID")
            || result.contains("Id")
            || result.contains("iD"))
    {
        if let Some(stripped) = strip_source_ids(&result) {
            result = std::borrow::Cow::Owned(stripped.text);
        }
    }

    // Clean up spaces around HTML tags, keeping the ones the reader shows
    result = std::borrow::Cow::Owned(keep_inline_spaces_between_tags(&result));

    // Restore important spaces (cheap literal replaces)
    let mut result = result.into_owned();
    //
    // Only before an opening tag. A headword is followed by the definition
    // body, never by a closing tag, so `</b></p>` and `</b></font>` need no
    // separator and reading one in just puts a stray space at the end of a
    // styled run. That shape is common now that dictionary CSS compiles into
    // inline `<b>` and `<font>` markup (issue #57).
    if result.contains("</b><") {
        result = restore_space_before_open_tag(&result, "</b>");
    }
    // Same restore for the <big> headword wrapper PyGlossary uses on non-Latin
    // scripts, for kindlegen parity and so is_entry_boundary sees the same
    // `/> ` separator it sees on <b> dictionaries (issue #22).
    if result.contains("</big><") {
        result = restore_space_before_open_tag(&result, "</big>");
    }
    if result.contains("</p><hr") {
        result = result.replace("</p><hr", "</p> <hr");
    }
    if result.contains("/><b>") {
        result = result.replace("/><b>", "/> <b>");
    }
    if result.contains("/><big>") {
        result = result.replace("/><big>", "/> <big>");
    }

    result.trim().to_string()
}

/// Remove the source `id` attributes kindlegen removes, leaving one space
/// where each attribute stood.
///
/// kindlegen keeps `id` only on `form`, `input` and `select`, or when the
/// element carrying it also has `href`, `onclick` or `title` (verified
/// against the validator at `0x1001CAEB0` and with kindlegen probes).
/// The assembler resolves a source href before this final pass and writes
/// [`KEEP_ID_MARKER`] at that point, so the id kindlegen kept survives the
/// rewrite. A literal source `filepos` does not carry the marker and is not
/// treated as href evidence.
/// Everything else loses the attribute but keeps its leading whitespace, so
/// the surrounding tag shape does not change beyond the dropped token.
///
/// Only opening tags are read. A `>` inside a quoted value does not end the
/// tag, and an `id` inside another attribute's value is not an attribute.
fn strip_source_ids(html: &str) -> Option<SourceIdStrip> {
    let bytes = html.as_bytes();
    let mut out: Option<String> = None;
    let mut edits: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut copied = 0usize;
    let mut at = 0usize;

    while at < bytes.len() {
        if bytes[at] != b'<' {
            at += 1;
            continue;
        }
        let mut cursor = at + 1;
        if cursor >= bytes.len()
            || matches!(
                bytes[cursor],
                b'/' | b'!' | b'?' | b' ' | b'\t' | b'\n' | b'\r'
            )
        {
            at += 1;
            continue;
        }
        let name_start = cursor;
        while cursor < bytes.len()
            && (bytes[cursor].is_ascii_alphanumeric()
                || matches!(bytes[cursor], b':' | b'-' | b'_'))
        {
            cursor += 1;
        }
        if cursor == name_start {
            at += 1;
            continue;
        }
        let name = &html[name_start..cursor];

        // Find the closing `>`, ignoring one inside a quoted attribute value.
        let mut end = cursor;
        let mut quote = 0u8;
        while end < bytes.len() {
            let byte = bytes[end];
            if quote != 0 {
                if byte == quote {
                    quote = 0;
                }
            } else if byte == b'"' || byte == b'\'' {
                quote = byte;
            } else if byte == b'>' {
                break;
            }
            end += 1;
        }
        if end >= bytes.len() {
            break;
        }

        let tag = &html[at..end];
        if let Some(edit) = strip_ids_from_open_tag(tag, name) {
            let out = out.get_or_insert_with(|| String::with_capacity(html.len()));
            match edit {
                IdTagEdit::Rewrite(stripped, tag_edits) => {
                    out.push_str(&html[copied..at]);
                    let tag_at = out.len();
                    out.push_str(&stripped);
                    edits.extend(
                        tag_edits
                            .into_iter()
                            .map(|(start, end)| (at + start, at + end, 1, tag_at)),
                    );
                    copied = end;
                }
                IdTagEdit::RemoveMarker(stripped, (marker_start, marker_end)) => {
                    out.push_str(&html[copied..at]);
                    let tag_at = out.len();
                    out.push_str(&stripped);
                    edits.push((at + marker_start, at + marker_end, 0, tag_at + marker_start));
                    copied = end;
                }
                IdTagEdit::RemoveEmptyAnchor => {
                    // kindlegen drops the whole element for a self-closing
                    // `<a id="…"/>`; the id was its only attribute. A gap on
                    // both sides should not become two, but a gap on only one
                    // side is that side's word separator and has to stay.
                    let next = end + 1;
                    let space_before = at > copied && bytes[at - 1] == b' ';
                    let space_after = bytes.get(next) == Some(&b' ');
                    // A page break is a block boundary, and kindlegen leaves
                    // no whitespace on either side of it. Everywhere else a
                    // gap on both sides becomes one space, while a gap on only
                    // one side is that side's word separator and must stay.
                    // The anchor itself is empty, so a link that named it lands
                    // on the first content after any surviving space.
                    let pagebreak_boundary = before_pagebreak(&html[..at]);
                    let start = if pagebreak_boundary {
                        at - usize::from(space_before)
                    } else if space_before && space_after {
                        at - 1
                    } else {
                        at
                    };
                    let finish = if pagebreak_boundary {
                        next + usize::from(space_after)
                    } else {
                        next
                    };
                    out.push_str(&html[copied..start]);
                    let inside_output = out.len() + usize::from(space_after && !pagebreak_boundary);
                    edits.push((start, finish, 0, inside_output));
                    copied = finish;
                }
            }
        }
        at = end + 1;
    }

    let mut out = out?;
    out.push_str(&html[copied..]);
    Some(SourceIdStrip { text: out, edits })
}

/// Whether the text immediately before an opening tag ends at a page break,
/// seeing through a generated NCX anchor sitting on that boundary.
fn before_pagebreak(prefix: &str) -> bool {
    let mut before = prefix.trim_end();
    if let Some(head) = before.strip_suffix("</a>")
        && let Some(marker) = head.rfind(r#"<a id="_kindling_ncx_"#)
    {
        before = head[..marker].trim_end();
    }
    before.ends_with("<mbp:pagebreak/>")
}

/// A stripped text and the source ranges whose removal produced it.
struct SourceIdStrip {
    text: String,
    /// Half-open byte ranges in the input that were replaced in `text`, in
    /// input order: `(start, end, replacement length, inside output offset)`.
    /// The inside offset is where a link naming the removed bytes lands: the
    /// element start for an `id`, or the position after an empty anchor.
    edits: Vec<(usize, usize, usize, usize)>,
}

/// Translate a byte offset in text that still carried source ids to the same
/// place in [`SourceIdStrip::text`].
///
/// Most offsets are element starts or entry boundaries. A cross-reference to
/// a front-matter fragment can name the `id=` attribute itself, so an offset
/// inside a dropped attribute maps to the start of its element instead of the
/// space that replaced the attribute.
fn source_id_offset_map(edits: &[(usize, usize, usize, usize)]) -> impl Fn(usize) -> usize + '_ {
    move |old: usize| {
        let mut removed = 0usize;
        for &(start, end, replacement_len, inside_output) in edits {
            if old < start {
                break;
            }
            if old < end {
                return inside_output;
            }
            removed += (end - start).saturating_sub(replacement_len);
        }
        old - removed
    }
}

/// Translate an offset in the unpadded text to the padded text. `insertions`
/// holds `(old offset, spaces inserted there)` pairs in text order. An offset
/// exactly at an insertion point names the content after the padding, which
/// is where an entry or anchor at that boundary belongs.
fn padding_offset_map(insertions: &[(usize, usize)]) -> impl Fn(usize) -> usize + '_ {
    move |old: usize| {
        let mut added = 0usize;
        for &(at, count) in insertions {
            if old < at {
                break;
            }
            added += count;
        }
        old + added
    }
}

/// Rewrite every filled-in `filepos` digit after source ids have been
/// removed. Placeholders still holding `X` are left alone; they were never
/// resolved and have no offset to translate.
fn remap_filepos_digits(text: &mut [u8], map: &impl Fn(usize) -> usize) {
    const NEEDLE: &[u8] = b"filepos=";
    let mut at = 0usize;
    while let Some(rel) = find_bytes(&text[at..], NEEDLE) {
        let digits = at + rel + NEEDLE.len();
        if digits + FILEPOS_DIGITS > text.len() {
            break;
        }
        let field = &text[digits..digits + FILEPOS_DIGITS];
        if let Some(value) = std::str::from_utf8(field)
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
        {
            let replacement = format!("{:0width$}", map(value), width = FILEPOS_DIGITS);
            text[digits..digits + FILEPOS_DIGITS].copy_from_slice(replacement.as_bytes());
        }
        at = digits + FILEPOS_DIGITS;
    }
}

/// Rewrite one opening tag, dropping its `id` unless kindlegen keeps it.
///
/// `tag` includes the opening `<` and excludes `>`; `name` is the tag name
/// already read from it. Attribute scanning skips whitespace and quoted
/// values, so `data-id` and a `title="id=x"` are not mistaken for an id.
enum IdTagEdit {
    Rewrite(String, Vec<(usize, usize)>),
    RemoveEmptyAnchor,
    RemoveMarker(String, (usize, usize)),
}

/// Private marker written when a source `href` becomes `filepos`. The final
/// strip removes it and keeps the ids on the tag; a literal source `filepos`
/// has no marker, so it does not become href evidence.
const KEEP_ID_MARKER: &str = "data-kindling-keep-id";

fn strip_ids_from_open_tag(tag: &str, name: &str) -> Option<IdTagEdit> {
    let bytes = tag.as_bytes();
    let mut at = 1 + name.len();
    // (attribute name start, attribute name end, leading whitespace start,
    // token end)
    let mut attrs: Vec<(usize, usize, usize, usize)> = Vec::new();

    while at < bytes.len() {
        let ws_start = at;
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        if at >= bytes.len() || bytes[at] == b'/' {
            break;
        }
        let attr_start = at;
        while at < bytes.len()
            && !bytes[at].is_ascii_whitespace()
            && !matches!(bytes[at], b'=' | b'/' | b'>')
        {
            at += 1;
        }
        if at == attr_start {
            at += 1;
            continue;
        }
        let attr_end = at;
        let mut after = at;
        while after < bytes.len() && bytes[after].is_ascii_whitespace() {
            after += 1;
        }
        let token_end = if bytes.get(after) == Some(&b'=') {
            after += 1;
            while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                after += 1;
            }
            if let Some(&quote) = bytes.get(after) {
                if quote == b'"' || quote == b'\'' {
                    after += 1;
                    while after < bytes.len() && bytes[after] != quote {
                        after += 1;
                    }
                    if after < bytes.len() {
                        after += 1;
                    }
                } else {
                    while after < bytes.len()
                        && !bytes[after].is_ascii_whitespace()
                        && bytes[after] != b'/'
                    {
                        after += 1;
                    }
                }
            }
            after
        } else {
            // No value: the whitespace after the name belongs to the next
            // attribute, not to this token.
            attr_end
        };
        at = token_end;
        attrs.push((attr_start, attr_end, ws_start, token_end));
    }

    let keep_marker = attrs
        .iter()
        .find(|&&(start, end, _, _)| tag[start..end].eq_ignore_ascii_case(KEEP_ID_MARKER));
    let keep = matches!(
        name.to_ascii_lowercase().as_str(),
        "form" | "input" | "select"
    ) || attrs.iter().any(|&(start, end, _, _)| {
        let attr = &tag[start..end];
        attr.eq_ignore_ascii_case("href")
            || attr.eq_ignore_ascii_case("onclick")
            || attr.eq_ignore_ascii_case("title")
    });
    if let Some(&(_, _, marker_start, marker_end)) = keep_marker {
        let mut stripped = String::with_capacity(tag.len() - (marker_end - marker_start));
        stripped.push_str(&tag[..marker_start]);
        stripped.push_str(&tag[marker_end..]);
        return Some(IdTagEdit::RemoveMarker(
            stripped,
            (marker_start, marker_end),
        ));
    }
    if keep {
        return None;
    }

    let ids: Vec<(usize, usize)> = attrs
        .iter()
        .filter_map(|&(start, end, ws_start, token_end)| {
            tag[start..end]
                .eq_ignore_ascii_case("id")
                .then_some((ws_start, token_end))
        })
        .collect();
    if ids.is_empty() {
        return None;
    }

    // The dictionary NCX markers are kindling's own anchors, written after
    // source-id handling and needed by the NCX pass. They are not source ids.
    if ids
        .iter()
        .any(|&(start, end)| tag[start..end].contains("_kindling_ncx_"))
    {
        return None;
    }

    // A self-closing anchor carrying nothing but an id is the Wadoku source's
    // entry marker. kindlegen removes the element with the id, not just the
    // attribute; leaving `<a />` behind would add one empty anchor per entry.
    if name.eq_ignore_ascii_case("a")
        && tag[1 + name.len()..].trim_end().ends_with('/')
        && attrs
            .iter()
            .all(|&(start, end, _, _)| tag[start..end].eq_ignore_ascii_case("id"))
    {
        return Some(IdTagEdit::RemoveEmptyAnchor);
    }

    let mut out = String::with_capacity(tag.len());
    let mut edits = Vec::with_capacity(ids.len());
    let mut last = 0usize;
    for (ws_start, token_end) in ids {
        out.push_str(&tag[last..ws_start]);
        out.push(' ');
        edits.push((ws_start, token_end));
        last = token_end;
    }
    out.push_str(&tag[last..]);
    Some(IdTagEdit::Rewrite(out, edits))
}

/// Elements that sit in the text flow. A space between two of them is the
/// space between two words, and the reader renders it.
fn is_inline_element(name: &str) -> bool {
    const INLINE: [&str; 28] = [
        "a", "b", "big", "br", "cite", "code", "em", "font", "i", "img", "kbd", "q", "rb", "rp",
        "rt", "ruby", "s", "samp", "small", "span", "strike", "strong", "sub", "sup", "tt", "u",
        "var", "wbr",
    ];
    INLINE.iter().any(|known| name.eq_ignore_ascii_case(known))
}

/// The element name of the tag that opens at `open`, or `None` if the bytes
/// there do not spell one.
fn element_name_at(text: &str, open: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    if bytes.get(open) != Some(&b'<') {
        return None;
    }
    let mut at = open + 1;
    if bytes.get(at) == Some(&b'/') {
        at += 1;
    }
    let start = at;
    while let Some(&byte) = bytes.get(at) {
        if byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'-' | b'_') {
            at += 1;
        } else {
            break;
        }
    }
    if at == start {
        None
    } else {
        Some(&text[start..at])
    }
}

/// Remove the whitespace between two tags, except where it separates two
/// inline elements — the one case a reader renders as a space between words —
/// and except around an image.
///
/// kindlegen keeps a single space between elements and the popup shows it:
/// `【×戌】<span><font size="-3">2</font></span> <span><i>n.</i></span>` reads
/// `2 n.`, a card measured on device, while welding the two tags reads `2n.`
/// — as kindling's did until this pass kept the gap. Between block elements
/// the space never reaches the screen, and dropping it is what keeps the
/// entry text (and so the file) small.
///
/// Only ASCII whitespace counts as the gap: a non-breaking space is a
/// character the author wrote on purpose and is left alone.
fn keep_inline_spaces_between_tags(text: &str) -> String {
    use std::sync::OnceLock;
    static PAIR: OnceLock<Regex> = OnceLock::new();
    let pair = PAIR.get_or_init(|| Regex::new(r">[ \t\n\r\x0B\x0C]+<").unwrap());
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    for m in pair.find_iter(text) {
        out.push_str(&text[last..m.start()]);
        out.push('>');
        let opens_before = text[..m.start()].rfind('<');
        let left = opens_before.and_then(|at| element_name_at(text, at));
        let right = element_name_at(text, m.end() - 1);
        if let (Some(left), Some(right)) = (left, right) {
            // An image is laid out as a block of its own, so a space beside it
            // is not a word space — but the MOBI7 engine still gives that space
            // a line of its own, and kindlegen keeps it. Measured on the cover
            // of the Wadoku build: kindlegen writes `<p> <img/> </p>` for the
            // logo and its first line of body text sits 12 px lower than
            // kindling's, which wrote `<p><img/></p>`; the space is the whole
            // difference, so it is kept wherever an image is one of the two
            // neighbours.
            if (is_inline_element(left) && is_inline_element(right))
                || left.eq_ignore_ascii_case("img")
                || right.eq_ignore_ascii_case("img")
            {
                out.push(' ');
            }
        }
        out.push('<');
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

/// Put a space back between `tag` and the opening tag that follows it.
///
/// `strip_idx_markup` collapses whitespace around tags, which welds a
/// headword to the first word of its definition. This restores the gap, but
/// only where the next tag opens an element: before `</p>` or `</font>` the
/// space is not a separator, just a stray byte at the end of a run.
fn restore_space_before_open_tag(text: &str, tag: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(tag) {
        let after = at + tag.len();
        out.push_str(&rest[..after]);
        if rest[after..].starts_with('<') && !rest[after..].starts_with("</") {
            out.push(' ');
        }
        rest = &rest[after..];
    }
    out.push_str(rest);
    out
}

/// Clean book HTML for non-dictionary content.
///
/// Minimal cleanup: drops any prefixed `xmlns:foo="..."` attributes
/// (epub:/opf:/dc: etc) that EPUB spine files pick up from their
/// authoring toolchain. The default `xmlns="http://www.w3.org/1999/xhtml"`
/// and the `<?xml version="1.0" ?>` declaration are BOTH preserved —
/// kindlegen's KF8 rawml keeps them and real Kindle hardware rejects
/// content without the XHTML namespace on `<html>` ("Unable to Open
/// Item", the v0.2.0..v0.10.0 Vader Down failure mode).
fn clean_book_html(html: &str) -> String {
    let mut result = html.to_string();

    // Remove prefixed xmlns:* attributes (epub: / opf: / dc: / etc).
    let xmlns = Regex::new(r#"\s+xmlns:\w+="[^"]*""#).unwrap();
    result = xmlns.replace_all(&result, "").to_string();

    result.trim().to_string()
}

/// Rewrite image `src="..."` attributes to `recindex="NNNNN"` in the text content.
///
/// The src paths in HTML files may be relative to the HTML file's own location
/// (e.g. one that steps out of `Text/` to reach `Images/foo.jpg`), so we need
/// to try multiple path resolution strategies to match against the manifest
/// hrefs.
fn rewrite_image_src(
    text_bytes: &[u8],
    href_to_recindex: &std::collections::HashMap<String, usize>,
    spine_items: &[(String, String)],
) -> Vec<u8> {
    let text = String::from_utf8_lossy(text_bytes);
    let lookup = build_recindex_lookup(href_to_recindex, spine_items);
    apply_recindex_lookup(&text, &lookup).into_bytes()
}

/// Build the src-path-to-recindex lookup used by `rewrite_image_src`.
///
/// Split out from the rewrite so the book path can build it once and apply
/// it to each spine document separately. Doing the substitution per document
/// is what lets `build_text_content` know each document's final byte offset
/// in the merged stream, which is what `filepos` links are made of.
fn build_recindex_lookup(
    href_to_recindex: &std::collections::HashMap<String, usize>,
    spine_items: &[(String, String)],
) -> std::collections::HashMap<String, usize> {
    // Build a lookup that maps various path forms to recindex.
    // For each manifest href like "Images/cover.jpg", we want to match:
    // - "Images/cover.jpg" (exact)
    // - one written relative to a subdirectory
    // - "cover.jpg" (filename only)
    let mut path_to_recindex: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();

    for (href, &recindex) in href_to_recindex {
        // Exact manifest href
        path_to_recindex.insert(href.clone(), recindex);

        // Also try with URL-decoded form (spaces encoded as %20, etc.)
        let decoded = links::percent_decode(href);
        if decoded != *href {
            path_to_recindex.insert(decoded, recindex);
        }

        // Filename only (last path component)
        if let Some(fname) = href.rsplit('/').next() {
            path_to_recindex
                .entry(fname.to_string())
                .or_insert(recindex);
        }
    }

    // For relative paths from spine HTML locations, resolve a leading
    // parent-directory segment by computing what each spine item's relative
    // reference would be.
    for (_, spine_href) in spine_items {
        if let Some(spine_dir) = spine_href.rsplit_once('/') {
            let spine_dir = spine_dir.0; // e.g., "Text" from "Text/chapter1.xhtml"
            for (href, &recindex) in href_to_recindex {
                // Compute relative path from spine_dir to href
                // Common case: spine is "Text/ch1.xhtml", image is "Images/foo.jpg"
                // Relative path would step out of the document's directory
                let relative = format!("../{}", href);
                path_to_recindex.entry(relative).or_insert(recindex);

                // Also try if spine and image share a common root
                if let Some(img_dir) = href.rsplit_once('/') {
                    if spine_dir != img_dir.0 {
                        let relative2 = format!("../{}", href);
                        path_to_recindex.entry(relative2).or_insert(recindex);
                    } else {
                        // Same directory - just the filename
                        let fname = img_dir.1;
                        path_to_recindex
                            .entry(fname.to_string())
                            .or_insert(recindex);
                    }
                }
            }
        }
    }

    path_to_recindex
}

/// Replace `src="..."` with `recindex="NNNNN"` for every image the lookup
/// knows about, leaving anything else untouched.
fn apply_recindex_lookup(
    text: &str,
    path_to_recindex: &std::collections::HashMap<String, usize>,
) -> String {
    if path_to_recindex.is_empty() {
        return text.to_string();
    }
    let src_re = Regex::new(r#"(?i)\bsrc\s*=\s*"([^"]*)""#).unwrap();
    let result = src_re.replace_all(text, |caps: &regex::Captures| {
        let src_path = caps.get(1).unwrap().as_str();
        // Try to match the src path
        if let Some(&recindex) = path_to_recindex.get(src_path) {
            format!("recindex=\"{:05}\"", recindex)
        } else {
            // Try URL-decoded version
            let decoded = links::percent_decode(src_path);
            if let Some(&recindex) = path_to_recindex.get(&decoded) {
                format!("recindex=\"{:05}\"", recindex)
            } else {
                // Try filename-only match
                if let Some(fname) = src_path.rsplit('/').next() {
                    if let Some(&recindex) = path_to_recindex.get(fname) {
                        format!("recindex=\"{:05}\"", recindex)
                    } else {
                        // Keep original - not an image we know about
                        caps.get(0).unwrap().as_str().to_string()
                    }
                } else {
                    caps.get(0).unwrap().as_str().to_string()
                }
            }
        }
    });

    result.into_owned()
}

/// Threshold for parallel compression (1 MB).
const PARALLEL_THRESHOLD: usize = 1024 * 1024;

/// The DATP record a huffdic text needs: how many bytes each text record
/// decodes to.
///
/// A PalmDOC record is cheap to size by decompressing it; a huffdic record
/// cannot be sized without walking its whole bitstream, so a reader keeps
/// this table instead. Mobipocket Reader for Windows reports a huffdic file
/// as "File corrupted" when record 0 does not point at one (issue #49).
///
/// The layout is read off kindlegen 2.9 output: the magic, a word of 12, the
/// bytes 1 and 4, the record count, the total text length, a zero word, a
/// word whose meaning is not known, then one u16 per text record.
fn huffdic_datp(lengths: &[usize]) -> Vec<u8> {
    let total: usize = lengths.iter().sum();
    let mut rec = Vec::with_capacity(24 + 2 * lengths.len());
    rec.extend_from_slice(b"DATP");
    rec.extend_from_slice(&12u32.to_be_bytes());
    rec.extend_from_slice(&[1, 4]);
    rec.extend_from_slice(&(lengths.len() as u16).to_be_bytes());
    rec.extend_from_slice(&(total as u32).to_be_bytes());
    rec.extend_from_slice(&0u32.to_be_bytes());
    // Not understood, but a dictionary cannot leave it at zero: Mobipocket
    // Reader for Windows calls one with a zero here "File corrupted", and
    // opens the same file with 1, 0xFFFF, 0x10000, 64925 or 65376 (issue
    // #49). 64925 is the value in kindlegen's own Mobi 7 DATP.
    rec.extend_from_slice(&64925u32.to_be_bytes());
    for &len in lengths {
        debug_assert!(
            len <= u16::MAX as usize,
            "a text record longer than a DATP entry"
        );
        rec.extend_from_slice(&(len as u16).to_be_bytes());
    }
    rec
}

/// Compute the chunk size used when splitting text into records.
///
/// The PalmDOC `record_size` field in the header is an upper bound on
/// individual record sizes. For dictionaries with more than 65000 records
/// worth of 4096-byte chunks the limit is scaled up so the record count
/// fits in 16 bits.
fn compute_chunk_size(total_length: usize) -> usize {
    let mut chunk_size = RECORD_SIZE;
    if total_length / chunk_size > 65000 {
        chunk_size = (total_length / 65000) + 1;
        chunk_size = chunk_size.next_power_of_two();
    }
    chunk_size
}

/// Count how many trailing bytes of `chunk` belong to an incomplete UTF-8
/// character, i.e. a multi-byte sequence whose leading byte is present but
/// one or more continuation bytes are missing.
///
/// Returns a value in 0..=3. A return of 0 means the chunk ends on a
/// complete UTF-8 character boundary.
fn incomplete_utf8_tail_bytes(chunk: &[u8]) -> usize {
    // Walk backward over continuation bytes (0x80..=0xBF) to find the
    // most recent non-continuation byte.
    let mut trailing = 0usize;
    while trailing < 3 && trailing < chunk.len() {
        let b = chunk[chunk.len() - 1 - trailing];
        if (0x80..=0xBF).contains(&b) {
            trailing += 1;
            continue;
        }
        // b is the lead byte (or ASCII) for the final character.
        let expected = if b < 0x80 {
            1
        } else if (0xC0..=0xDF).contains(&b) {
            2
        } else if (0xE0..=0xEF).contains(&b) {
            3
        } else if (0xF0..=0xF7).contains(&b) {
            4
        } else {
            // Stray continuation byte deeper than 3 or invalid byte.
            // Not a valid UTF-8 character but we cannot fix it here.
            return 0;
        };
        let have = trailing + 1;
        return if have < expected { have } else { 0 };
    }
    0
}

/// Pad `text` so every `chunk_size`-byte slice (except the last) ends
/// exactly at a UTF-8 character boundary AND between two HTML elements
/// (after `>`, before `<`), inserting ASCII space padding to fill any
/// gap. The spaces sit in HTML inter-element whitespace, which parsers
/// collapse, so the padding has no visible rendering impact and never
/// lands inside a `<b>headword</b>` text run that `find_entry_positions`
/// later searches for.
///
/// Why this exists: Kindle firmware uses
///   record_idx = byte_offset / text_record_size
/// to route popup lookups, so PalmDOC records must be exactly
/// `text_record_size` bytes each (any drift accumulates and misroutes
/// later-in-alphabet entries by progressively larger amounts). At the
/// same time, the Kindle indexer rejects dictionaries where too many
/// records decode as invalid UTF-8 (mid-character splits). Backing off
/// to UTF-8 boundaries shrinks records below `text_record_size` and
/// breaks routing; padding to `text_record_size` between elements keeps
/// records both uniform-sized AND individually UTF-8/HTML-clean.
#[cfg(test)]
fn pad_text_for_chunking(text: &[u8], chunk_size: usize) -> Vec<u8> {
    pad_text_for_chunking_with_insertions(text, chunk_size).0
}

/// [`pad_text_for_chunking`], also reporting where padding spaces were
/// inserted so offsets from the unpadded text can be translated.
fn pad_text_for_chunking_with_insertions(
    text: &[u8],
    chunk_size: usize,
) -> (Vec<u8>, Vec<(usize, usize)>) {
    let mut padded: Vec<u8> = Vec::with_capacity(text.len() + 8 * (text.len() / chunk_size + 1));
    let mut insertions: Vec<(usize, usize)> = Vec::new();
    let mut src = 0usize;
    while src < text.len() {
        let remaining_in_chunk = chunk_size - (padded.len() % chunk_size);
        let avail = text.len() - src;
        if avail <= remaining_in_chunk {
            // Last chunk: no need to pad, just copy the rest verbatim.
            padded.extend_from_slice(&text[src..]);
            break;
        }
        // Find a safe split point in text[src..src+remaining_in_chunk].
        // Prefer the last `>` immediately followed by `<` (the gap between
        // elements). Also remember where the tag containing the natural
        // boundary began: a long paragraph may have no `><` in this whole
        // chunk, and moving the boundary before that `<` is still harmless.
        let chunk = &text[src..src + remaining_in_chunk];
        let mut split_at: Option<usize> = None;
        let mut in_tag = false;
        let mut current_tag_start: Option<usize> = None;
        let mut last_text_space: Option<usize> = None;
        for (i, &byte) in chunk.iter().enumerate() {
            if byte == b'<' && !in_tag {
                in_tag = true;
                current_tag_start = Some(i);
                if i > 0 && chunk[i - 1] == b'>' {
                    split_at = Some(i);
                }
            } else if byte == b'>' && in_tag {
                in_tag = false;
                current_tag_start = None;
            } else if !in_tag && byte.is_ascii_whitespace() {
                last_text_space = Some(i + 1);
            }
        }
        // If the natural boundary is inside a tag, move the whole tag to the
        // next record. Spaces before an opening or closing tag do not change
        // the rendered content, and find_entry_anchor tolerates this padding.
        if in_tag {
            if let Some(tag_start) = current_tag_start.filter(|&start| start > 0) {
                split_at = Some(tag_start);
            }
        }
        // Otherwise, if there is no usable tag boundary, back off only as far
        // as needed for UTF-8. Most such records end at the natural boundary.
        let safe_n = match split_at {
            Some(n) => n,
            None => {
                let trailing = incomplete_utf8_tail_bytes(chunk);
                if trailing == 0 {
                    remaining_in_chunk
                } else if let Some(space) = last_text_space {
                    space
                } else if trailing >= remaining_in_chunk {
                    1
                } else {
                    remaining_in_chunk - trailing
                }
            }
        };
        padded.extend_from_slice(&text[src..src + safe_n]);
        src += safe_n;
        // Pad with spaces to the chunk boundary.
        let pad_count = remaining_in_chunk - safe_n;
        if pad_count > 0 {
            insertions.push((src, pad_count));
        }
        padded.extend(std::iter::repeat_n(b' ', pad_count));
    }
    (padded, insertions)
}

/// Split `text_bytes` into consecutive ranges of exactly `chunk_size` bytes
/// (only the last one is shorter). Returns the start..end byte offsets for
/// each chunk.
///
/// Kindle readers concatenate decoded records back into a single byte
/// stream, but each record is also decoded independently for HTML parsing
/// and pagination, so a record that ends inside a multi-byte UTF-8 character
/// or inside a tag corrupts that record. Keeping records well formed is the
/// job of `pad_text_for_chunking`, which runs first and moves the last gap
/// between two tags of every record onto the boundary with space padding.
/// This function never backs off: the firmware routes popup lookups by
/// `byte_offset / text_record_size`, so every record must be exactly
/// `chunk_size` bytes (see the body comment). An earlier version preferred
/// to end records just after `<hr/>`; that alignment is gone.
fn split_on_utf8_boundaries(text_bytes: &[u8], chunk_size: usize) -> Vec<(usize, usize)> {
    // Kindle firmware uses `byte_offset / text_record_size` (4096) to
    // compute which PalmDOC record contains a given decompressed byte.
    // Any per-record backoff (UTF-8 safety, `<hr/>` alignment) makes
    // actual record sizes drift below the declared size, and the drift
    // accumulates across records, progressively misrouting popup
    // lookups the further into the alphabet the query lands. Split at
    // exactly `chunk_size`, full stop. Mid-character splits produce
    // boundary tofu in rendering but the correct entry in routing,
    // which is strictly better than the reverse.
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let total = text_bytes.len();
    let mut start = 0usize;
    while start < total {
        let end = (start + chunk_size).min(total);
        ranges.push((start, end));
        start = end;
    }
    ranges
}

/// Compress text into PalmDOC records with trailing bytes.
///
/// Uses std::thread for parallel compression on large inputs (>1 MB)
/// since each chunk is independent.
fn compress_text(text_bytes: &[u8]) -> (Vec<Vec<u8>>, usize) {
    let total_length = text_bytes.len();
    let chunk_size = compute_chunk_size(total_length);

    // Split into owned chunks for thread safety. Chunks end on UTF-8
    // character boundaries, so individual record sizes may be up to 3
    // bytes smaller than chunk_size near a multi-byte character.
    let chunks: Vec<Vec<u8>> = split_on_utf8_boundaries(text_bytes, chunk_size)
        .into_iter()
        .map(|(s, e)| text_bytes[s..e].to_vec())
        .collect();

    let records = if total_length > PARALLEL_THRESHOLD && chunks.len() > 1 {
        // Parallel compression using std::thread
        let num_workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(chunks.len());
        eprintln!(
            "  Using {} workers for parallel compression ({} chunks)...",
            num_workers,
            chunks.len()
        );

        // Split work into batches for each thread
        let chunk_count = chunks.len();
        let chunks = std::sync::Arc::new(chunks);
        let mut handles = Vec::with_capacity(num_workers);

        // Each thread processes a strided slice of chunks
        for worker_id in 0..num_workers {
            let chunks = std::sync::Arc::clone(&chunks);
            handles.push(std::thread::spawn(move || {
                let mut results: Vec<(usize, Vec<u8>)> = Vec::new();
                let mut idx = worker_id;
                while idx < chunk_count {
                    let mut compressed = palmdoc::compress(&chunks[idx]);
                    // Trailing bytes for extra_flags=3 (bit 0=multibyte,
                    // bit 1=TBS). Kindle / libmobi parse these FROM the
                    // end of the record backward, bit 1 FIRST then
                    // bit 0. So TBS must be the LAST byte, multibyte
                    // the byte before.
                    //   0x00 = multibyte byte (low 2 bits=0 → no
                    //          overhang; chunks end on UTF-8 boundaries)
                    //   0x81 = TBS varlen-dec encoding of size 1
                    //          (stop bit set, value 1 → just this byte)
                    compressed.push(0x00);
                    compressed.push(0x81);
                    results.push((idx, compressed));
                    idx += num_workers;
                }
                results
            }));
        }

        // Collect results and sort by original index
        let mut indexed_results: Vec<(usize, Vec<u8>)> = Vec::with_capacity(chunk_count);
        for handle in handles {
            indexed_results.extend(handle.join().unwrap());
        }
        indexed_results.sort_by_key(|(idx, _)| *idx);
        indexed_results.into_iter().map(|(_, data)| data).collect()
    } else {
        // Sequential compression for small data
        chunks
            .iter()
            .map(|chunk| {
                let mut compressed = palmdoc::compress(chunk);
                // Trailing bytes: multibyte(0x00) then TBS(0x81).
                // TBS is the LAST byte of the record (parsed backward
                // by libmobi / Kindle); multibyte is the byte before.
                compressed.push(0x00);
                compressed.push(0x81);
                compressed
            })
            .collect()
    };

    (records, total_length)
}

/// Split text into uncompressed records with trailing bytes.
fn split_text_uncompressed(text_bytes: &[u8]) -> (Vec<Vec<u8>>, usize) {
    let total_length = text_bytes.len();
    let chunk_size = compute_chunk_size(total_length);

    let records: Vec<Vec<u8>> = split_on_utf8_boundaries(text_bytes, chunk_size)
        .into_iter()
        .map(|(s, e)| {
            let mut rec = text_bytes[s..e].to_vec();
            // Trailing bytes: multibyte(0x00) then TBS(0x81). TBS is
            // parsed from the last byte of the record backwards, so
            // TBS must be last and multibyte before it. Chunks end on
            // UTF-8 boundaries so the multibyte byte is always 0.
            rec.push(0x00);
            rec.push(0x81);
            rec
        })
        .collect();

    (records, total_length)
}

#[cfg(test)]
mod record_split_tests {
    use super::*;

    /// Build a JPEG with a chosen leading segment layout, around a real
    /// encoded scan so the parse has something valid to walk.
    fn jpeg_with(leading: &[u8]) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(24, 16, image::Rgb([70, 110, 200]));
        let mut base: Vec<u8> = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut base),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        // Drop the encoder's own APP0 so the caller controls what leads.
        assert_eq!(&base[2..4], &[0xFF, 0xE0]);
        let len = u16::from_be_bytes([base[4], base[5]]) as usize;
        let rest = base[2 + 2 + len..].to_vec();
        let mut out = base[..2].to_vec();
        out.extend_from_slice(leading);
        out.extend_from_slice(&rest);
        out
    }

    fn exif_app1() -> Vec<u8> {
        let payload = b"Exif\0\0MM\0\x2a\0\0\0\x08";
        let mut seg = vec![0xFF, 0xE1];
        seg.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        seg.extend_from_slice(payload);
        seg
    }

    fn jfif_app0(units: u8, density: u16) -> Vec<u8> {
        let mut seg = vec![0xFF, 0xE0, 0x00, 0x10];
        seg.extend_from_slice(b"JFIF\0");
        seg.extend_from_slice(&[0x01, 0x01, units]);
        seg.extend_from_slice(&density.to_be_bytes());
        seg.extend_from_slice(&density.to_be_bytes());
        seg.extend_from_slice(&[0x00, 0x00]);
        seg
    }

    /// A MOBI6 reader applies no stylesheet, so the KF7 half of a
    /// dual-format file has to say its layout in markup (issue #58).
    #[test]
    fn kf7_gets_legacy_markup_for_the_css_it_cannot_read() {
        // Exactly what the comic builder writes for a page.
        let page = concat!(
            "<html><head>\n<title>Page 1</title>\n",
            "<meta name=\"viewport\" content=\"width=1072, height=1448\"/>\n",
            "</head><body style=\"background-color:#000000;\">\n",
            "<div style=\"text-align:center;\">\n",
            "<img width=\"1072\" height=\"1448\" src=\"images/page_0000.jpg\"/>\n</div>\n",
            "  <div id=\"panels\" style=\"position:absolute;top:0;left:0;width:100%;height:100%\">\n",
            "    <div class=\"panel\" style=\"position:absolute;left:5.5%;top:3.7%;width:89.1%;height:43.9%\"></div>\n",
            "  </div></body></html>"
        );
        let out = translate_css_for_legacy_readers(page);

        // The wrapper centers through an attribute those readers honor,
        // which is what kindlegen writes for the same intent.
        assert!(
            out.contains(r#"<div align="center">"#),
            "the image wrapper should center through markup:\n{out}"
        );
        assert!(
            !out.contains("text-align"),
            "the inert style should be gone:\n{out}"
        );
        // Panel View is KF8 markup; the block survives with its positioning
        // dropped, the way kindlegen reduces it.
        assert!(
            !out.contains("position:absolute"),
            "position:absolute has nothing to position against here:\n{out}"
        );
        assert!(
            out.contains(r#"<div class="panel"></div>"#),
            "the panel elements themselves should survive:\n{out}"
        );
        // A viewport is a fixed-layout instruction and KF7 has no fixed layout.
        assert!(
            !out.contains("viewport"),
            "viewport meta should be gone:\n{out}"
        );
    }

    #[test]
    fn a_style_it_cannot_translate_is_left_alone() {
        // A blanket strip is the change that quietly takes something
        // load-bearing with it, so only the two translatable rules move.
        let html =
            r#"<p style="margin-left:2em;color:#333">x</p><div style="text-align:right">y</div>"#;
        assert_eq!(translate_css_for_legacy_readers(html), html);
    }

    /// An Exif-first JPEG shipped with no JFIF header at all: no density, no
    /// units, and its Exif still attached (issue #43).
    #[test]
    fn an_exif_first_jpeg_gains_a_jfif_header() {
        let src = jpeg_with(&exif_app1());
        assert_eq!(&src[2..4], &[0xFF, 0xE1], "fixture should lead with APP1");

        let out = normalize_jpeg_header(&src).expect("should be rewritten");
        assert_eq!(
            &out[0..4],
            &[0xFF, 0xD8, 0xFF, 0xE0],
            "APP0 must come first"
        );
        assert_eq!(&out[6..11], b"JFIF\0");
        assert_eq!(out[13], 0x01, "units must be DPI");
        assert!(
            !out.windows(6).any(|w| w == b"Exif\0\0"),
            "the Exif segment should be gone"
        );

        // The proof that this is a header rewrite and not a re-encode.
        let before = image::load_from_memory(&src).unwrap().to_rgb8();
        let after = image::load_from_memory(&out).unwrap().to_rgb8();
        assert_eq!(before.dimensions(), after.dimensions());
        assert_eq!(
            before.into_raw(),
            after.into_raw(),
            "pixels must be untouched"
        );
    }

    #[test]
    fn an_app0_first_jpeg_keeps_its_own_density() {
        // A source that says 300 DPI knows more about itself than a
        // canonical 1x1 does, so only the units byte is corrected.
        let src = jpeg_with(&jfif_app0(0x00, 300));
        let out = normalize_jpeg_header(&src).expect("units 0 should be corrected");
        assert_eq!(out[13], 0x01, "units patched to DPI");
        assert_eq!(
            u16::from_be_bytes([out[14], out[15]]),
            300,
            "density must survive"
        );
    }

    #[test]
    fn a_jpeg_that_is_already_right_is_left_alone() {
        // Byte identity matters: this is every cover that builds correctly
        // today, and rewriting them would churn output for no reason.
        let src = jpeg_with(&jfif_app0(0x01, 1));
        assert!(normalize_jpeg_header(&src).is_none());
    }

    #[test]
    fn anything_not_plainly_a_jpeg_is_returned_untouched() {
        // A fix that can corrupt an unusual file is worse than the bug.
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        assert!(normalize_jpeg_header(&png).is_none());
        assert!(normalize_jpeg_header(&[]).is_none());
        assert!(normalize_jpeg_header(&[0xFF, 0xD8]).is_none());
        // A segment whose length runs past the end of the file.
        let mut bogus = vec![0xFF, 0xD8, 0xFF, 0xE1, 0xFF, 0xFF];
        bogus.extend_from_slice(&[0u8; 8]);
        assert!(normalize_jpeg_header(&bogus).is_none());
        // A length of zero, which cannot be a real segment.
        assert!(normalize_jpeg_header(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x00, 0x00]).is_none());
    }

    #[test]
    fn a_segment_after_the_header_run_is_preserved() {
        // ICC (APP2) and the Adobe transform (APP14) decide how a scan's
        // colors decode. kindlegen strips them, but it re-encodes from
        // decoded pixels and can afford to; passing a scan through and
        // dropping them cannot be done safely.
        let mut leading = exif_app1();
        let icc = {
            let mut seg = vec![0xFF, 0xE2, 0x00, 0x08];
            seg.extend_from_slice(b"ICC_");
            seg
        };
        leading.extend_from_slice(&icc);
        let src = jpeg_with(&leading);
        let out = normalize_jpeg_header(&src).expect("Exif-first, so rewritten");
        assert!(
            out.windows(4).any(|w| w == b"ICC_"),
            "the ICC segment should survive"
        );
    }

    /// A PalmDB header counts its records in 16 bits, so one record past
    /// 65535 used to wrap the count and ship a file a Kindle could not open
    /// (issue #47). 65536 four-byte records is under a megabyte, so this
    /// needs no large build.
    #[test]
    fn palmdb_refuses_more_records_than_its_count_can_hold() {
        let at_limit: Vec<Vec<u8>> = vec![vec![0u8; 4]; PALMDB_MAX_RECORDS];
        let db = build_palmdb("T", &at_limit).expect("65535 records is a legal file");
        assert_eq!(
            u16::from_be_bytes([db[76], db[77]]) as usize,
            PALMDB_MAX_RECORDS,
            "the last legal count must survive intact"
        );

        let over: Vec<Vec<u8>> = vec![vec![0u8; 4]; PALMDB_MAX_RECORDS + 1];
        let err = build_palmdb("T", &over)
            .expect_err("one record past the limit must be refused, not wrapped");
        // The message has to name the real limit; the count that wrapped to 0
        // here is what used to reach disk looking like a finished book.
        let msg = err.to_string();
        assert!(msg.contains("65535"), "unhelpful message: {msg}");
        assert!(
            msg.contains("65536"),
            "message should name the record count: {msg}"
        );
    }

    /// Only a `href` that could name a file inside the package is reported when
    /// it resolves to nothing: a stylesheet on the web is not a missing file,
    /// and reporting it would put a warning on every EPUB that links a webfont.
    #[test]
    fn only_a_local_href_can_name_a_missing_stylesheet() {
        for href in [
            "https://example.com/style.css",
            "HTTPS://EXAMPLE.COM/style.css",
            "http://example.com/style.css",
            "//example.com/style.css",
            "data:text/css,p%7B%7D",
            "kindle:flow:0001",
            // A colon in the first segment is a scheme, whatever it spells
            // (RFC 3986), so this is not a path either.
            "weird:name/style.css",
        ] {
            assert!(is_external_href(href), "{href:?} is outside the package");
        }
        for href in [
            "style.css",
            "styles/style.css",
            "../style.css",
            "./style.css",
            "a.b/style.css",
            "style.css?v=1#x",
            "content/ch1%20copy/style.css",
        ] {
            assert!(
                !is_external_href(href),
                "{href:?} names a file in the package"
            );
        }
    }

    /// A non-breaking space is the character you reach for precisely when you
    /// do not want it collapsed. The whitespace pass used a Unicode-aware
    /// `\s`, which matches U+00A0, so every one became an ordinary space and
    /// runs of them became a single space. kindlegen keeps them.
    #[test]
    fn non_breaking_spaces_survive_the_whitespace_collapse() {
        let out = strip_idx_markup(
            "<idx:entry><idx:orth value=\"x\"><b>x</b></idx:orth>\
             <p>NBSP\u{a0}\u{a0}\u{a0}indented</p></idx:entry>",
        );
        assert!(
            out.contains("NBSP\u{a0}\u{a0}\u{a0}indented"),
            "all three non-breaking spaces should survive: {out:?}"
        );

        // Ordinary whitespace still collapses, which is the job this pass is
        // actually here to do: source HTML arrives full of newlines and
        // indentation that must not reach the blob.
        let out = strip_idx_markup(
            "<idx:entry><idx:orth value=\"y\"><b>y</b></idx:orth>\
             <p>one   \n\t  two</p></idx:entry>",
        );
        assert!(
            out.contains("one two"),
            "ASCII runs should still collapse: {out:?}"
        );
    }

    /// An inflection group carries no display content, so the whole element
    /// goes, whatever attributes it declares and whether or not it holds any
    /// forms. The Wadoku dictionary writes 439 of them as
    /// `<idx:infl inflgrp="verb">`, and the patterns used to match only a bare
    /// `<idx:infl>`, which left all 439 in the shipped text.
    #[test]
    fn an_infl_group_with_attributes_is_stripped_with_its_forms() {
        let out = strip_idx_markup(
            r#"<idx:entry><idx:orth value="あいた">あいた</idx:orth><idx:orth value="あいだ">あいだ</idx:orth><idx:infl inflgrp="verb">
                  <idx:iform value="会た"/>
                  <idx:iform value="愛いた"/>
               </idx:infl><p>a definition</p></idx:entry>"#,
        );
        assert!(!out.contains("idx:infl"), "{out}");
        assert!(!out.contains("idx:iform"), "{out}");
        // Neither the inflected forms nor the element's own text survives, but
        // the display content around it does.
        assert!(!out.contains("会た") && !out.contains("愛いた"), "{out}");
        assert!(out.contains("あいた") && out.contains("あいだ"), "{out}");
        assert!(out.contains("a definition"), "{out}");
    }

    /// A group that holds no forms is written self-closing. It has no closing
    /// tag, so an open-tag pattern must not match it: the `.*?` in the paired
    /// pattern would then run on to the *next* group's `</idx:infl>` and take
    /// the entry's real content with it.
    #[test]
    fn a_self_closing_infl_group_does_not_take_the_next_entry_with_it() {
        let out = strip_idx_markup(
            r#"<idx:entry><idx:orth value="x">x</idx:orth><idx:infl inflgrp="verb"/><p>first</p></idx:entry><idx:entry><idx:orth value="y">y</idx:orth><idx:infl inflgrp="verb"><idx:iform value="why"/></idx:infl><p>second</p></idx:entry>"#,
        );
        assert!(!out.contains("idx:infl"), "{out}");
        assert!(out.contains("first"), "the first entry survives: {out}");
        assert!(out.contains("second"), "the second entry survives: {out}");
    }

    /// An HTML comment is markup, not display content, so it goes. The
    /// Wadoku dictionary writes one per sub-headword as an `<!--id:N-->`
    /// marker next to the `id` it duplicates, and every one of them used to
    /// ship.
    #[test]
    fn an_html_comment_does_not_ship() {
        let out = strip_idx_markup(
            r#"<idx:entry><idx:orth value="x">x</idx:orth><div class="subheadword" id="42"><!--id:42-->kanji | gloss</div></idx:entry>"#,
        );
        assert!(!out.contains("<!--"), "{out}");
        assert!(!out.contains("-->"), "{out}");
        // The id is source markup too: kindlegen drops it and leaves the
        // space that preceded it. The text it marked survives.
        assert!(!out.contains("id=\"42\""), "{out}");
        assert!(out.contains("<div >kanji | gloss</div>"), "{out}");
        assert!(out.contains("kanji | gloss"), "{out}");
    }

    /// kindlegen keeps `id` only on a form control, or on an element that
    /// also carries `href`, `onclick` or `title`. Every other source id is
    /// dropped, and the one space that preceded it stays where it was.
    #[test]
    fn source_ids_are_stripped_as_kindlegen_does() {
        let out = strip_idx_markup(concat!(
            "<idx:entry><idx:orth value=\"x\">x</idx:orth>",
            "<span id=\"a\">plain</span>",
            "<span class=\"c\" id=\"b\">classed</span>",
            "<span data-id=\"i\" id=\"j\">data</span>",
            "<span id=\"k\" title=\"tip\">titled</span>",
            "<a id=\"l\" href=\"#x\">linked</a>",
            "<a id=\"m\" onclick=\"go()\">clicked</a>",
            "<a id=\"q\"/>",
            "<form id=\"n\"></form><input id=\"o\"/><select id=\"p\"></select>",
            "</idx:entry>",
        ));

        assert!(out.contains("<span >plain</span>"), "{out}");
        assert!(out.contains("<span >classed</span>"), "{out}");
        assert!(out.contains("<span data-id=\"i\" >data</span>"), "{out}");
        assert!(!out.contains("id=\"a\""), "{out}");
        assert!(!out.contains("id=\"b\""), "{out}");
        assert!(!out.contains("id=\"j\""), "{out}");
        assert!(!out.contains("id=\"q\"") && !out.contains("<a />"), "{out}");
        assert!(out.contains("id=\"k\""), "{out}");
        assert!(out.contains("id=\"l\""), "{out}");
        assert!(out.contains("id=\"m\""), "{out}");
        assert!(out.contains("id=\"n\""), "{out}");
        assert!(out.contains("id=\"o\""), "{out}");
        assert!(out.contains("id=\"p\""), "{out}");
    }

    /// Attribute names are case-insensitive, values may be single-quoted or
    /// unquoted, and whitespace may sit around the `=`. All of them are the
    /// same id to kindlegen, and all of them go.
    #[test]
    fn source_id_spelling_does_not_hide_it_from_the_strip() {
        let out = strip_idx_markup(
            "<idx:entry><idx:orth value=\"x\">x</idx:orth>\
             <span ID='a'>single</span>\
             <span id = b>spaced</span>\
             <span id=\"c\" lang=\"ja\">followed</span>\
             <span lang=\"ja\" id=\"d\">preceded</span>\
             </idx:entry>",
        );
        assert!(out.contains("<span >single</span>"), "{out}");
        assert!(out.contains("<span >spaced</span>"), "{out}");
        assert!(out.contains("<span  lang=\"ja\">followed</span>"), "{out}");
        assert!(out.contains("<span lang=\"ja\" >preceded</span>"), "{out}");
    }

    /// A cross-reference can name an id attribute rather than the element
    /// itself. Once the attribute is gone, that offset has to become the
    /// element start, not the space the attribute left behind: a reader sent
    /// into the middle of a tag renders the rest of it as text.
    #[test]
    fn an_id_target_maps_to_its_element_after_the_id_goes() {
        let html = r#"<h3 id="toc_entry_あ">あ</h3><p>tail</p>"#;
        let strip = strip_source_ids(html).expect("the id is removed");
        let map = source_id_offset_map(&strip.edits);
        let element = html.find("<h3").unwrap();
        let attribute = html.find("id=").unwrap();
        let mapped_element = strip.text.find("<h3").unwrap();

        assert_eq!(map(element), mapped_element);
        assert_eq!(map(attribute), mapped_element);
        assert_eq!(map(html.len()), strip.text.len());
    }

    /// A self-closing `<a id="…"/>` is the source's entry marker, and
    /// kindlegen drops the element with the id. One gap remains between the
    /// words on either side; a marker at an ordinary block start keeps its
    /// following space, while a page break takes both gaps. Both shapes are
    /// what kindlegen's own probe output has.
    #[test]
    fn an_empty_self_closing_anchor_goes_with_its_id() {
        let out = strip_idx_markup(
            "<idx:entry><idx:orth value=\"x\">x</idx:orth>left <a id=\"a\"/> right</idx:entry>",
        );
        assert!(out.contains("left right"), "{out}");
        assert!(!out.contains("<a"), "{out}");

        let out = strip_idx_markup("<idx:entry><a id=\"b\"/> first</idx:entry>");
        assert!(out.starts_with("first"), "{out}");
        assert!(!out.contains("<a"), "{out}");

        let html = r#"<p>before <a id="c"/> after</p>"#;
        let strip = strip_source_ids(html).expect("the anchor goes");
        assert_eq!(strip.text, "<p>before after</p>");
        let map = source_id_offset_map(&strip.edits);
        assert_eq!(
            map(html.find("<a").unwrap()),
            strip.text.find("after").unwrap()
        );

        // After an <hr/> kindlegen keeps the one space that separated the
        // source marker from the headword, and a link lands past it.
        let html = r#"<hr/><a id="_kindling_ncx_1"></a><a id="src"/> <b>x</b>"#;
        let strip = strip_source_ids(html).expect("the source anchor goes");
        assert_eq!(strip.text, r#"<hr/><a id="_kindling_ncx_1"></a> <b>x</b>"#);
        let map = source_id_offset_map(&strip.edits);
        assert_eq!(
            map(html.find("<a id=\"src\"").unwrap()),
            strip.text.find("<b>").unwrap()
        );

        // A page break is a block boundary: kindlegen leaves no space on
        // either side, including the anchor's own gap.
        let html = r#"<mbp:pagebreak/> <a id="src"/> <b>x</b>"#;
        let strip = strip_source_ids(html).expect("the source anchor goes");
        assert_eq!(strip.text, r#"<mbp:pagebreak/><b>x</b>"#);
        assert_eq!(
            source_id_offset_map(&strip.edits)(html.find("<a id=\"src\"").unwrap()),
            strip.text.find("<b>").unwrap()
        );

        let html = r#"<mbp:pagebreak/><a id="_kindling_ncx_1"></a><a id="src"/> <b>x</b>"#;
        let strip = strip_source_ids(html).expect("the source anchor goes");
        assert_eq!(
            strip.text,
            r#"<mbp:pagebreak/><a id="_kindling_ncx_1"></a><b>x</b>"#
        );
        let map = source_id_offset_map(&strip.edits);
        assert_eq!(
            map(html.find("<a id=\"src\"").unwrap()),
            strip.text.find("<b>").unwrap()
        );
    }

    /// A comment spans several lines in this source, so the pattern has to be
    /// able to cross them.
    #[test]
    fn a_multiline_comment_does_not_ship() {
        let out = strip_idx_markup(
            "<idx:entry><b>a</b><!-- hidden\n   still hidden --><b>b</b></idx:entry>",
        );
        assert!(!out.contains("hidden"), "{out}");
        assert!(
            out.contains("<b>a</b>") && out.contains("<b>b</b>"),
            "{out}"
        );
    }

    /// An image is laid out as a block of its own, so the whitespace beside it
    /// is not a word space — but the MOBI7 engine gives that whitespace a line
    /// of its own, and kindlegen keeps it. Measured on the Wadoku cover:
    /// kindlegen writes `<p> <img/> </p>` for the logo, kindling welded it to
    /// `<p><img/></p>`, and every line below the logo sat 12 px higher.
    #[test]
    fn a_space_beside_an_image_ships() {
        let out = strip_idx_markup(
            "<body><p>\n   <img src=\"logo.png\" alt=\"logo\"/>\n</p><p>text</p></body>",
        );
        assert!(
            out.contains("<p> <img src=\"logo.png\" alt=\"logo\"/> </p>"),
            "the space either side of the image is kept: {out}"
        );
    }

    /// The gap between two inline elements is a word space, and kindlegen
    /// ships it: on device the card reads `2 n.`, and a build that welds the
    /// tags reads `2n.`. Between two block elements the same gap never reaches
    /// the screen, so it stays dropped and the entry text stays small.
    #[test]
    fn a_space_between_inline_elements_ships() {
        let html = concat!(
            "<idx:entry><idx:orth><b>\u{72ac}</b></idx:orth>",
            "<span><font size=\"-3\">2</font></span>\n  <span><i>n.</i></span>",
            "<ruby><rb>\u{620c}\u{5e74}</rb> <rt>\u{3069}\u{3057}</rt></ruby>",
            "</blockquote>\n<div>next block</div>",
            "</idx:entry>"
        );
        let out = strip_idx_markup(html);
        assert!(
            out.contains("</span> <span><i>n.</i></span>"),
            "the gap between the two spans is a word space: {out}"
        );
        assert!(
            out.contains("</rb> <rt>"),
            "the ruby base and its reading stay apart: {out}"
        );
        assert!(
            out.contains("</blockquote><div>"),
            "a gap between blocks is dropped: {out}"
        );
    }

    #[test]
    fn strip_idx_markup_drops_scripts_as_kindlegen_does() {
        let out = strip_idx_markup(
            r#"<idx:entry><idx:orth>zeta</idx:orth> sixth letter<script>var zzscript = 1;</script> and <SCRIPT src="a.js"/>more</idx:entry>"#,
        );
        assert!(!out.to_ascii_lowercase().contains("script"), "{out}");
        assert!(
            out.contains("sixth letter") && out.contains("more"),
            "{out}"
        );
    }

    /// reader-dict (issues #16 and #56): numbered senses are `<ol>`, and
    /// lettered or roman sub-senses declare an inline `list-style-type`.
    ///
    /// A decimal level keeps `value="N"`, the one marker the MOBI7 popup is
    /// confirmed to draw on every firmware. A declared lettered or roman
    /// level is written as plain lines with its marker as text, and each
    /// nested literal-marker level gains three non-breaking spaces: an
    /// ordered item without a `value` draws nothing on firmware 5.18.1 but
    /// 65535 on 5.19.2, so none may be left.
    #[test]
    fn a_declared_sub_list_becomes_plain_lines() {
        let html = concat!(
            "<idx:entry><idx:orth><b>peri</b></idx:orth>",
            "<p><b>Nom</b></p><ol>",
            "<li>main sense</li>",
            "<ol style=\"list-style-type:lower-alpha\">",
            "<li>sub one</li><li>sub two</li>",
            "<ol style=\"list-style-type:lower-roman\"><li>sub sub</li></ol>",
            "</ol><li>second sense</li></ol></idx:entry>"
        );
        let out = strip_idx_markup(html);

        // The decimal level is unchanged, and its counter is not disturbed by
        // the nested lists between its two items.
        assert!(out.contains("<li value=\"1\">main sense</li>"), "{out}");
        assert!(out.contains("<li value=\"2\">second sense</li>"), "{out}");

        // The declared levels are plain lines with their marker as text.
        assert!(out.contains("<div>a. sub one</div>"), "{out}");
        assert!(out.contains("<div>b. sub two</div>"), "{out}");
        assert!(
            out.contains("<div>\u{a0}\u{a0}\u{a0}i. sub sub</div>"),
            "the nested roman level keeps one indentation step: {out}"
        );
        // No ordered item is left without a value.
        assert!(!out.contains("<li>"), "an unnumbered ordered item: {out}");
        assert_eq!(
            out.matches("<ol").count(),
            1,
            "only the decimal level is a list: {out}"
        );

        assert!(!out.contains("style="), "style attr must be gone: {out}");
        assert!(
            !out.contains("list-style"),
            "list-style must be gone: {out}"
        );
        assert!(
            !out.contains("type="),
            "no <ol type> attribute is emitted: {out}"
        );
    }

    /// An undeclared list is still decimal through `value`, which is what
    /// every dictionary that does not ask for anything else gets.
    #[test]
    fn an_undeclared_list_stays_decimal() {
        let out = strip_idx_markup(
            "<idx:entry><idx:orth><b>x</b></idx:orth><ol><li>one</li>\
             <ol><li>nested</li></ol><li>two</li></ol></idx:entry>",
        );
        assert_eq!(
            out.matches("<li value=\"1\">").count(),
            2,
            "both lists open at value 1: {out}"
        );
        assert!(out.contains("<li value=\"2\">two</li>"), "{out}");
        assert!(
            !out.contains("a."),
            "no letters where none were asked for: {out}"
        );
    }

    #[test]
    fn markers_count_the_way_a_list_counts() {
        // Bijective base 26: there is no zero digit, so 26 is z and 27 is aa.
        assert_eq!(alpha_marker(1, false), "a");
        assert_eq!(alpha_marker(26, false), "z");
        assert_eq!(alpha_marker(27, false), "aa");
        assert_eq!(alpha_marker(28, false), "ab");
        assert_eq!(alpha_marker(3, true), "C");
        assert_eq!(roman_marker(1, false), "i");
        assert_eq!(roman_marker(4, false), "iv");
        assert_eq!(roman_marker(9, false), "ix");
        assert_eq!(roman_marker(14, false), "xiv");
        assert_eq!(roman_marker(4, true), "IV");
        // Past the table a number beats a wrong numeral.
        assert_eq!(roman_marker(4000, false), "4000");
    }

    #[test]
    fn entry_close_appends_only_the_horizontal_rule() {
        // kindlegen does not put a page break after every entry. It writes
        // one at each source-document boundary, which the dictionary
        // assembler does; the entry close itself is just the rule.
        let out = strip_idx_markup(
            "<idx:entry><idx:orth value=\"alpha\"><h5>alpha</h5></idx:orth><p>first</p></idx:entry>\
             <idx:entry><idx:orth value=\"bravo\"><h5>bravo</h5></idx:orth><p>second</p></idx:entry>",
        );
        assert_eq!(out.matches("<hr/>").count(), 2, "{out}");
        assert_eq!(out.matches("<mbp:pagebreak/>").count(), 0, "{out}");
    }

    #[test]
    fn entry_boundary_accepts_padded_hr_pagebreak_junction() {
        // A headword now follows <hr/><mbp:pagebreak/> rather than a bare
        // <hr/>, and pad_text_for_chunking can leave a run of spaces between
        // the page break and the headword when a record ends there. Both
        // shapes must count as an entry boundary; a <b> inside a paragraph
        // must not.
        let filler = "<p>x</p>".repeat(40);
        let tight = format!("{filler}<hr/><mbp:pagebreak/><b>next</b>");
        let padded = format!("{filler}<hr/><mbp:pagebreak/>        <b>next</b>");
        let inline = format!("{filler}<p>see <b>next</b></p>");
        for (text, expect) in [(&tight, true), (&padded, true), (&inline, false)] {
            let at = text.rfind("<b>").unwrap();
            assert_eq!(
                is_entry_boundary(text.as_bytes(), at),
                expect,
                "is_entry_boundary at byte {at} of {text:?}"
            );
        }
    }

    #[test]
    fn convert_list_markers_ul_untouched_and_value_preserved() {
        // <ul> items are not numbered (bullets need no value); an existing <li
        // value> is preserved; non-list tags and <link> are left alone.
        let out = convert_list_markers(
            "<ul><li>x</li><li>y</li></ul>\
             <ol><li value=\"5\">a</li><li>b</li></ol>\
             <p style=\"color:red\">keep</p>",
        );
        assert!(
            !out.contains("<li value=\"1\">x"),
            "<ul> items must not be numbered: {out}"
        );
        assert!(
            out.contains("<li value=\"5\">a</li>"),
            "existing <li value> preserved: {out}"
        );
        assert!(
            out.contains("<li value=\"6\">b</li>"),
            "counter continues past an explicit value: {out}"
        );
        // Non-list tags are left exactly as-is by this pass.
        assert!(
            out.contains("<p style=\"color:red\">"),
            "non-list tag untouched: {out}"
        );
        // <link> must not be mistaken for <li>.
        let link = convert_list_markers("<link href=\"x.css\"/>");
        assert_eq!(link, "<link href=\"x.css\"/>", "<link> untouched: {link}");
    }

    /// Strip the two trailing bytes (TBS 0x81 + multibyte 0x00) written by
    /// both record-producing functions.
    fn strip_trailers(rec: &[u8]) -> &[u8] {
        assert!(rec.len() >= 2, "record too small to contain trailers");
        // TBS is the LAST byte, multibyte is the byte before it
        // (libmobi parses from the end backwards, bit 1 = TBS first).
        let tbs_byte = rec[rec.len() - 1];
        assert_eq!(tbs_byte, 0x81, "TBS byte must be 0x81 at end of record");
        let mb_byte = rec[rec.len() - 2];
        assert_eq!(mb_byte & 0x3, 0, "multibyte byte overhang must be 0");
        &rec[..rec.len() - 2]
    }

    /// Minimal PalmDOC (LZ77 + RLE) decompressor for round-trip testing.
    fn palmdoc_decompress(src: &[u8]) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::with_capacity(src.len() * 2);
        let mut i = 0usize;
        while i < src.len() {
            let b = src[i];
            i += 1;
            if b == 0 {
                out.push(0);
            } else if (1..=8).contains(&b) {
                let n = b as usize;
                let end = (i + n).min(src.len());
                out.extend_from_slice(&src[i..end]);
                i = end;
            } else if (9..=0x7F).contains(&b) {
                out.push(b);
            } else if (0x80..=0xBF).contains(&b) {
                if i >= src.len() {
                    break;
                }
                let b2 = src[i];
                i += 1;
                let word = ((b as u16) << 8) | (b2 as u16);
                let distance = ((word >> 3) & 0x7FF) as usize;
                let length = ((word & 0x7) as usize) + 3;
                if distance == 0 || distance > out.len() {
                    break;
                }
                let start = out.len() - distance;
                for k in 0..length {
                    let byte = out[start + k];
                    out.push(byte);
                }
            } else {
                // 0xC0..=0xFF: space + (b ^ 0x80)
                out.push(0x20);
                out.push(b ^ 0x80);
            }
        }
        out
    }

    #[test]
    fn incomplete_utf8_tail_bytes_on_clean_ascii() {
        assert_eq!(incomplete_utf8_tail_bytes(b"hello"), 0);
    }

    #[test]
    fn incomplete_utf8_tail_bytes_on_complete_two_byte() {
        // "αβ" is two 2-byte characters, total 4 bytes.
        assert_eq!(incomplete_utf8_tail_bytes("αβ".as_bytes()), 0);
    }

    #[test]
    fn locale_code_covers_grc_cyrillic_and_latin() {
        // Ancient Greek shares modern Greek's LCID so the firmware folds Greek
        // instead of treating the text as English (issue #8).
        assert_eq!(locale_code("grc"), 0x0408);
        assert_eq!(locale_code("el"), 0x0408);
        // Cyrillic and Latin additions resolve to their own LCID, not en-US.
        assert_eq!(locale_code("uk"), 0x0422);
        assert_eq!(locale_code("bg"), 0x0402);
        assert_eq!(locale_code("pl"), 0x0415);
        assert_eq!(locale_code("vi"), 0x042A);
        // Case- and separator-insensitive, like the existing entries.
        assert_eq!(locale_code("PL"), 0x0415);
        assert_eq!(locale_code("uk-UA"), 0x0422);
        // Unmapped codes still fall back to en-US.
        assert_eq!(locale_code("xx"), 0x0409);

        // The MOBI locale field keeps only the neutral primary id (except
        // ko/fr), so grc and el land on the same Greek-neutral value, and none
        // of the new languages carry a sublanguage tag that would make the
        // firmware skip normalization (the issue #11 regression).
        assert_eq!(mobi_locale_code("grc"), 0x0008);
        assert_eq!(mobi_locale_code("el"), 0x0008);
        assert_eq!(mobi_locale_code("uk"), 0x0022);
        assert_eq!(mobi_locale_code("pl"), 0x0015);
        assert_eq!(mobi_locale_code("xx"), 0x0009);
        // Korean and French keep their full LCID, per kindlegen.
        assert_eq!(mobi_locale_code("ko"), 0x0412);
        assert_eq!(mobi_locale_code("fr"), 0x040C);

        // Arabic-script languages get their own neutral primary LCID (they
        // route through the generated all-literal ORDT like ar).
        assert_eq!(mobi_locale_code("fa"), 0x0029);
        assert_eq!(mobi_locale_code("ur"), 0x0020);
        assert_eq!(mobi_locale_code("ps"), 0x0063);
        assert_eq!(mobi_locale_code("ckb"), 0x0092);

        // Thai has its own id, as kindlegen writes it; Esperanto has none.
        assert_eq!(mobi_locale_code("th"), 0x001E);
        assert_eq!(mobi_locale_code("eo"), 0x0009);
    }

    #[test]
    fn incomplete_utf8_tail_bytes_on_lead_only_two_byte() {
        // "α" = CE B1. Drop the B1 to leave a dangling lead byte.
        let bytes = [0xCEu8];
        assert_eq!(incomplete_utf8_tail_bytes(&bytes), 1);
    }

    #[test]
    fn incomplete_utf8_tail_bytes_on_lead_only_three_byte() {
        // U+2020 DAGGER = E2 80 A0. Various partial prefixes.
        assert_eq!(incomplete_utf8_tail_bytes(&[0xE2]), 1);
        assert_eq!(incomplete_utf8_tail_bytes(&[0xE2, 0x80]), 2);
        assert_eq!(incomplete_utf8_tail_bytes(&[0xE2, 0x80, 0xA0]), 0);
    }

    #[test]
    fn incomplete_utf8_tail_bytes_on_lead_only_four_byte() {
        // "͵Ζ" ... actually "͵Ζ" is two 2-byte chars (CD B4 CE 96).
        // For a 4-byte test use U+1F600 GRINNING FACE = F0 9F 98 80.
        assert_eq!(incomplete_utf8_tail_bytes(&[0xF0]), 1);
        assert_eq!(incomplete_utf8_tail_bytes(&[0xF0, 0x9F]), 2);
        assert_eq!(incomplete_utf8_tail_bytes(&[0xF0, 0x9F, 0x98]), 3);
        assert_eq!(incomplete_utf8_tail_bytes(&[0xF0, 0x9F, 0x98, 0x80]), 0);
    }

    #[test]
    fn split_on_utf8_boundaries_fixed_chunks() {
        // Records must be exactly chunk_size bytes (except the last),
        // regardless of UTF-8 character boundaries. Kindle firmware uses
        // byte_offset / text_record_size to route popup lookups and any
        // per-record drift accumulates across records.
        let mut text = vec![b'x'; 4095];
        text.extend_from_slice("α".as_bytes()); // straddles 4095..4097
        text.extend_from_slice(&[b'y'; 100]);
        let ranges = split_on_utf8_boundaries(&text, 4096);
        assert_eq!(ranges[0], (0, 4096));
        // First chunk ends mid-α (incomplete UTF-8 in this record is
        // an accepted tradeoff; the router stays byte-exact).
    }

    #[test]
    fn split_on_utf8_boundaries_reassembles_to_original() {
        let mut text: Vec<u8> = Vec::new();
        for i in 0..5000 {
            if i % 7 == 0 {
                text.extend_from_slice("αβγ".as_bytes());
            } else if i % 11 == 0 {
                text.extend_from_slice("\u{2020}".as_bytes());
            } else {
                text.push(b'a' + (i as u8 % 26));
            }
        }
        let ranges = split_on_utf8_boundaries(&text, 4096);
        let mut reassembled = Vec::with_capacity(text.len());
        for (s, e) in &ranges {
            reassembled.extend_from_slice(&text[*s..*e]);
            assert!(e - s <= 4096);
        }
        assert_eq!(reassembled, text);
    }

    /// Count matching `<tag>` and `</tag>` pairs in a byte slice. Used
    /// by HTML-safety tests to assert each record is balanced.
    fn count_tag_balance(bytes: &[u8], tag: &str) -> i32 {
        let haystack = std::str::from_utf8(bytes).unwrap_or("");
        let open = format!("<{}>", tag);
        let close = format!("</{}>", tag);
        let opens = haystack.matches(&open).count() as i32;
        let closes = haystack.matches(&close).count() as i32;
        opens - closes
    }

    #[test]
    fn strip_trailers_removes_tbs_and_multibyte() {
        let mut rec = b"hello world".to_vec();
        rec.push(0x00); // multibyte trailer (overhang = 0)
        rec.push(0x81); // TBS trailer
        let stripped = strip_trailers(&rec);
        assert_eq!(stripped, b"hello world");
    }

    #[test]
    fn palmdoc_compress_decompress_round_trip() {
        let original = b"The quick brown fox jumps over the lazy dog. \
                         The quick brown fox jumps over the lazy dog.";
        let compressed = super::palmdoc::compress(original);
        let decompressed = palmdoc_decompress(&compressed);
        assert_eq!(decompressed, original);
    }

    #[test]
    fn count_tag_balance_balanced_and_unbalanced() {
        // Balanced: two open <p> and two close </p>
        let balanced = b"<p>hello</p><p>world</p>";
        assert_eq!(count_tag_balance(balanced, "p"), 0);

        // Unbalanced: two open <p> but only one close </p>
        let unbalanced = b"<p>hello<p>world</p>";
        assert_eq!(count_tag_balance(unbalanced, "p"), 1);
    }
}

/// The inline tags a dictionary source may wrap its headwords in.
///
/// PyGlossary picks the wrapper by writing system: `<b>` for Latin, Cyrillic
/// and Arabic, `<big>` for Hangul, CJK, Devanagari, Armenian, Bengali, Burmese
/// and Greek. kindling only ever built a `<b>headword</b>` needle, so on a
/// `<big>` source every entry fell through to the bare-headword fallback,
/// failed its boundary check, and was stored as `(0, 0)`. On device the
/// headword was still found (the INDX label is built separately) but the popup
/// rendered blank, because the entry's text span was zero length. That is
/// issue #22: reported as Korean, but it hits every non-Latin dictionary
/// PyGlossary produces. kindlegen accepts the same input, so this was ours.
///
/// Order matters only for tie-breaking; `<b>` is listed first because it is by
/// far the common case and the scan stops at the first wrapper that lands.
const HEADWORD_WRAPPERS: [(&[u8], &[u8]); 2] = [(b"<b>", b"</b>"), (b"<big>", b"</big>")];

/// Scan `text_bytes` for the first occurrence of `needle` that lands at an
/// entry boundary (so we don't pick up headword mentions inside etymologies,
/// definitions, or cross-refs). Returns `(wrapper_pos, headword_start)`.
///
/// `open_tag_len` is the length of the wrapper's opening tag, which is what
/// separates the two returned offsets. It used to be hardcoded as 3 for
/// `"<b>"`, which silently mis-positioned `<big>` entries by two bytes even in
/// the one case where they did resolve.
fn scan_for_bold_at_boundary(
    text_bytes: &[u8],
    needle: &[u8],
    open_tag_len: usize,
    start: usize,
) -> Option<(usize, usize)> {
    let mut scan_from = start;
    loop {
        match find_bytes_from(text_bytes, needle, scan_from) {
            Some(bold_pos) => {
                if is_entry_boundary(text_bytes, bold_pos) {
                    return Some((bold_pos, bold_pos + open_tag_len));
                }
                scan_from = bold_pos + needle.len();
            }
            None => return None,
        }
    }
}

/// Find the last headword wrapper opening tag in `hay`, whichever it is.
///
/// Used by the bare-headword fallback to anchor an entry's stored span on the
/// wrapper rather than on the headword text itself. `<b>` is not a substring
/// of `<big>`, so the two searches cannot alias.
fn rfind_headword_wrapper(hay: &[u8]) -> Option<usize> {
    HEADWORD_WRAPPERS
        .iter()
        .filter_map(|(open, _)| rfind_bytes(hay, open))
        .max()
}

/// Build the `<tag>headword</tag>` search needle for one wrapper.
fn headword_needle(open: &[u8], headword_bytes: &[u8], close: &[u8]) -> Vec<u8> {
    let mut needle = Vec::with_capacity(open.len() + headword_bytes.len() + close.len());
    needle.extend_from_slice(open);
    needle.extend_from_slice(headword_bytes);
    needle.extend_from_slice(close);
    needle
}

/// Try every known headword wrapper in turn, returning the first that lands at
/// an entry boundary.
fn scan_wrappers_at_boundary(
    text_bytes: &[u8],
    headword_bytes: &[u8],
    start: usize,
) -> Option<(usize, usize)> {
    for (open, close) in HEADWORD_WRAPPERS {
        let needle = headword_needle(open, headword_bytes, close);
        if let Some(found) = scan_for_bold_at_boundary(text_bytes, &needle, open.len(), start) {
            return Some(found);
        }
    }
    None
}

/// An entry's span, from `block_start` to the `<hr/>` that `strip_idx_markup`
/// writes in place of `</idx:entry>`, searching from `after` so a separator
/// belonging to the previous entry is not picked up.
///
/// Returns the span length and the offset just past the separator, which is
/// where the next entry begins.
fn entry_span(text_bytes: &[u8], block_start: usize, after: usize) -> (usize, usize) {
    match find_bytes_from(text_bytes, b"<hr/>", after) {
        Some(hr) => (hr - block_start, hr + b"<hr/>".len()),
        None => {
            let end =
                find_bytes_from(text_bytes, b"<mbp:pagebreak/>", after).unwrap_or(text_bytes.len());
            (end - block_start, end)
        }
    }
}

/// Locate an entry by the opening bytes it contributed.
///
/// `pad_text_for_chunking` runs before this and inserts a run of spaces between
/// a `>` and the `<` that follows it, so roughly one entry per PalmDOC record
/// no longer matches byte for byte. Padding normally appears at a `><`
/// junction, but a very long text node can make a boundary land inside the
/// following tag; the padder then inserts spaces immediately before `<`.
/// Split the needle before tags and allow a space run there.
fn find_entry_anchor(text_bytes: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let mut segments: Vec<&[u8]> = Vec::new();
    let mut seg_start = 0usize;
    for i in 1..needle.len() {
        if needle[i] == b'<' {
            segments.push(&needle[seg_start..i]);
            seg_start = i;
        }
    }
    segments.push(&needle[seg_start..]);

    // Every segment after the first opens with `<` by construction, so skipping
    // spaces ahead of it can never swallow whitespace the segment needs.
    let mut cursor = from;
    loop {
        let start = find_bytes_from(text_bytes, segments[0], cursor)?;
        let mut pos = start + segments[0].len();
        let mut matched = true;
        for segment in &segments[1..] {
            while text_bytes.get(pos) == Some(&b' ') {
                pos += 1;
            }
            if text_bytes.len() < pos + segment.len()
                || &text_bytes[pos..pos + segment.len()] != *segment
            {
                matched = false;
                break;
            }
            pos += segment.len();
        }
        if matched {
            return Some(start);
        }
        cursor = start + 1;
    }
}

/// Find the byte position of each dictionary entry in the stripped text.
///
/// When `needles` is populated (the by-letter assembler path) each entry is
/// anchored on the opening bytes of its own contribution to the blob, which is
/// exact whatever markup the entry wears.
///
/// Otherwise this falls back to searching for `<b>headword</b>` at entry
/// boundaries, which only ever worked for entries whose text opens with their
/// own headword in a wrapper kindling recognizes. Anything else, a headword
/// inside `<p>`/`<h1>`/`<span>`, an entry leading with an image, a body that
/// never repeats its own title, was stored as `(0, 0)` and popped up blank,
/// and each miss cost two scans of the whole blob, which is what made large
/// builds quadratic (issue #27).
fn find_entry_positions(
    text_bytes: &[u8],
    entries: &[DictionaryEntry],
    needles: &[Box<[u8]>],
    gaps: &[String],
) -> Result<Vec<(usize, usize)>, String> {
    let mut positions = Vec::with_capacity(entries.len());
    let mut search_start: usize = 0;
    let mut anchored = 0usize;

    for (idx, entry) in entries.iter().enumerate() {
        // Step over the run of non-entry text that precedes this entry
        // (issue #42). Without this the run sits inside the window the needle
        // search scans, and a run that opens like the entry after it takes
        // that entry's anchor: the stored offset then points at a letter
        // heading or at the prose of a rejected entry, which is issue #27's
        // failure with a new cause. The whole run is matched rather than a
        // prefix, so this cannot land halfway. A miss leaves the cursor where
        // it was, which is exactly today's behavior: an image inside a run is
        // rewritten to a recindex after this text was captured, so its run
        // will not be found and the search simply proceeds without the skip.
        if let Some(gap) = gaps.get(idx).filter(|g| !g.is_empty()) {
            if let Some(at) = find_entry_anchor(text_bytes, gap.as_bytes(), search_start) {
                search_start = at + gap.len();
            }
        }
        // Exact anchor: the entry's own opening bytes. Entries are concatenated
        // into the blob in this order, so the first occurrence at or after the
        // cursor is this entry's, including when two entries share byte-for-byte
        // identical text. That case used to hand both to the same offset.
        if let Some(needle) = needles.get(idx).filter(|n| !n.is_empty()) {
            if let Some(block_start) = find_entry_anchor(text_bytes, needle, search_start) {
                // Search the separator from the entry's own first byte: a 48-byte
                // needle overruns a short entry, so starting at the end of the
                // needle would find the NEXT entry's separator instead.
                let (text_len, next) = entry_span(text_bytes, block_start, block_start);
                positions.push((block_start, text_len));
                // Park the cursor past this entry's separator: the next entry
                // starts there, so its own anchor matches immediately instead
                // of scanning forward through this entry's body.
                search_start = next;
                anchored += 1;
                continue;
            }
        }

        // HTML-escape the headword to match the text blob, which retains entities
        // like &#x27; for apostrophes. The headword was unescaped during parsing,
        // so we need to re-escape for searching.
        let escaped_hw = entry
            .headword
            .replace('&', "&amp;")
            .replace('\'', "&#x27;")
            .replace('"', "&quot;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let headword_bytes = escaped_hw.as_bytes();

        // PyGlossary's xhtml emits raw `&` and raw `'` in headwords (e.g.
        // `<b>& al.</b>`, `<b>C'est gucci</b>`) rather than the `&amp;` /
        // `&#x27;` entity forms that kindling-generated dicts use. Both forms
        // survive strip_idx_markup verbatim, so a dict built with
        // apostrophe- or ampersand-containing headwords misses every one of
        // them with a single escape strategy. Build a "minimal escape"
        // variant (just `<`/`>`, which can never appear raw in valid HTML
        // text) and try it when the fully-escaped form misses.
        let raw_entities_hw = if entry.headword.contains('&') || entry.headword.contains('\'') {
            Some(
                entry
                    .headword
                    .replace('"', "&quot;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;"),
            )
        } else {
            None
        };

        // Search for <wrapper>headword</wrapper> at an entry boundary, trying
        // each wrapper kindling knows (see HEADWORD_WRAPPERS).
        // Entry headings are preceded by "<hr/>" or "/>" (after <br/>) plus
        // any trailing space padding from pad_text_for_chunking, or appear
        // near the start of the body. Skip matches inside example sentences
        // or other content.
        let mut found = scan_wrappers_at_boundary(text_bytes, headword_bytes, search_start);

        // Escaped needle didn't land: try the minimal-escape variant that
        // covers PyGlossary-style raw-`&` / raw-`'` headwords.
        if found.is_none() {
            if let Some(raw_hw) = &raw_entities_hw {
                found = scan_wrappers_at_boundary(text_bytes, raw_hw.as_bytes(), search_start);
            }
        }

        let (block_start, pos) = match found {
            Some(result) => result,
            None => {
                // Fallback: search for bare headword (for entries without <b>
                // tags). Require the match to sit at an entry boundary so a
                // random `&amp;` or other byte sequence elsewhere in the body
                // doesn't get mistaken for an entry head — mismatches here
                // used to cascade via search_start on PyGlossary-shaped input.
                let mut bare_found: Option<(usize, usize)> = None;
                let mut scan_from = search_start;
                while let Some(p) = find_bytes_from(text_bytes, headword_bytes, scan_from) {
                    let search_from = p.saturating_sub(10);
                    // Anchor on whichever wrapper precedes the headword
                    // text. Looking for `<b>` alone left `<big>` entries
                    // anchored on the text itself, which then failed
                    // is_entry_boundary because its window saw `/><big>`
                    // rather than the `/>` it needs (issue #22).
                    let bs = match rfind_headword_wrapper(&text_bytes[search_from..p]) {
                        Some(rel) => search_from + rel,
                        None => p,
                    };
                    if is_entry_boundary(text_bytes, bs) {
                        bare_found = Some((bs, p));
                        break;
                    }
                    scan_from = p + headword_bytes.len();
                }
                match bare_found {
                    Some(result) => result,
                    None => {
                        positions.push((0, 0));
                        continue;
                    }
                }
            }
        };

        positions.push((block_start, entry_span(text_bytes, block_start, pos).0));
        search_start = pos + headword_bytes.len();
    }

    if !needles.is_empty() && anchored < entries.len() {
        eprintln!(
            "Note: {} of {} entries fell back to headword search (the blob no longer \
             opens with the bytes the entry contributed)",
            entries.len() - anchored,
            entries.len()
        );
    }

    let unfound: Vec<_> = entries
        .iter()
        .zip(positions.iter())
        .filter(|(_, (s, l))| *s == 0 && *l == 0)
        .map(|(e, _)| e.headword.clone())
        .collect();
    if !unfound.is_empty() {
        // An entry stored as (0, 0) has a zero-length text span, so the firmware
        // finds the headword and renders an empty popup. That is a real defect,
        // and 0.29.0 made it abort the build for exactly that reason.
        //
        // That was the wrong call and it shipped a worse regression than the bug
        // it guarded. The reasoning was that PyGlossary's Mobi writer pipes
        // stderr, logs only stdout, and never checks the return code, so a
        // warning could not reach reader.dict; a non-zero exit was the only
        // signal left. But a wrapper that ignores the exit code and looks for the
        // output file gets NOTHING when we abort, which turns "some definitions
        // are blank" into "the dictionary finds no words at all". Degrading the
        // artifact beats withholding it, especially for the one consumer that
        // cannot observe the failure.
        //
        // So: warn loudly, write the file, exit 0. Set KINDLING_STRICT_ENTRIES=1
        // to abort instead, which is the right setting for a CI job or anyone
        // who does check exit codes.
        let mut msg = format!(
            "{} / {} entries could not be located in the text blob and will \
             render as blank lookups on device",
            unfound.len(),
            entries.len()
        );
        for hw in unfound.iter().take(20) {
            msg.push_str(&format!("\n  Not found: {:?}", hw));
        }
        if unfound.len() > 20 {
            msg.push_str(&format!("\n  ... and {} more", unfound.len() - 20));
        }
        if strict_entries() {
            msg.push_str("\n  Aborting because KINDLING_STRICT_ENTRIES is set.");
            return Err(msg);
        }
        eprintln!("Warning: {}", msg);
        eprintln!(
            "  The dictionary was still written. Set KINDLING_STRICT_ENTRIES=1 to fail \
             the build on this instead."
        );
    }

    Ok(positions)
}

/// Opt in to aborting the build when an entry cannot be located.
///
/// Off by default: see the comment above for why refusing to write the file is
/// worse than writing a partially blank one. Follows the same convention as
/// `KINDLING_FOLD_ACCENTS` / `KINDLING_STRICT_ACCENTS`, an env var, because the
/// wrappers that most need it (PyGlossary's Mobi writer, used by reader.dict)
/// control the command line and cannot pass a flag.
fn strict_entries() -> bool {
    matches!(
        std::env::var("KINDLING_STRICT_ENTRIES").as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE")
    )
}

/// Check if a `<b>` tag position is at an entry boundary (a headword heading).
///
/// Entry headings in the stripped text are preceded by `<hr/> `, `"/> `,
/// `<h5>` (the block-level headword wrapper), or appear near the start of
/// the text (first entry in the body). Bold text inside example sentences
/// or etymologies is preceded by `>` from a `<p>` or `<i>` tag.
fn is_entry_boundary(text_bytes: &[u8], bold_pos: usize) -> bool {
    // First entry: near the start of the body
    if bold_pos < 200 {
        return true;
    }

    // Skip over any run of trailing spaces before the <b>. `pad_text_for_chunking`
    // (called after strip_idx_markup) inserts space bytes at 4096-byte record
    // boundaries to keep multi-byte UTF-8 chars intact; those spaces often land
    // between `<hr/>` and the next `<b>` headword. Without this skip,
    // pad-affected entries fall out of find_entry_positions (~3k / 500k on
    // large PyGlossary dicts), cascading search_start misses.
    let mut end = bold_pos;
    while end > 0 && text_bytes[end - 1] == b' ' {
        end -= 1;
    }

    // First content entry: the dictionary body opens with `<mbp:frameset>`,
    // and the first headword follows it directly. When the book has front
    // matter (a usage/about page before the entries), this first `<b>` is
    // past the 200-byte shortcut above and is preceded by `<mbp:frameset>`
    // rather than an `<hr/>`/`<h5>` separator. Without this the very first
    // entry of every such dictionary is never located and renders as a
    // blank lookup page. 14 bytes, so use a window wide enough to hold it.
    let frameset_start = end.saturating_sub(14);
    if text_bytes[frameset_start..end].ends_with(b"<mbp:frameset>") {
        return true;
    }

    // Look backward from the <b> position for the preceding context.
    // Entry headings can be preceded by any of:
    //   <h5><b>  (the block-level headword wrapper inserted by strip_idx_markup)
    //   <hr/> <b>  (with space between, legacy path when no h5 wrap)
    //   /> <b>  (after <br/> or other self-closing tags at end of prev entry)
    let check_start = end.saturating_sub(8);
    let preceding = &text_bytes[check_start..end];

    // Check for "<h5>" immediately before (block-level headword wrapper)
    if preceding.ends_with(b"<h5>") {
        return true;
    }

    // Check for "<hr/> " immediately before
    if preceding.ends_with(b"<hr/> ") || preceding.ends_with(b"<hr/>") {
        return true;
    }

    // Check for "/> " (after <br/> or other self-closing tags). The form
    // without trailing space is post-space-skip redundant and accepted for
    // clarity.
    if preceding.ends_with(b"/> ") || preceding.ends_with(b"/>") {
        // Tighten: only accept when the self-close is from a block-level
        // separator (<hr/>, <mbp:pagebreak/>), not an in-line <br/> or
        // <img/> which can legitimately appear inside an entry body.
        let wider_start = end.saturating_sub(24);
        let wider = &text_bytes[wider_start..end];
        if wider.ends_with(b"<hr/>")
            || wider.ends_with(b"<mbp:pagebreak/>")
            || wider.ends_with(b"<h5>")
        {
            return true;
        }
    }

    false
}

/// Build the complete list of lookup terms for the orth index.
///
/// Flattens headwords and inflected forms into a single sorted list
/// where every form is a direct orth INDX entry pointing at its
/// headword's text position. Matches lemma v1.0.0 / kindling v0.5.0
/// behavior, the last demonstrably on-device-working state.
///
/// Whether a dictionary's headwords are predominantly Latin-script. Used to
/// pick the default accent collation: Latin dictionaries default to the
/// exact-accent table, while Greek, Cyrillic and other scripts keep plain
/// UTF-16 labels. Either way the labels are sorted by the weights a Kindle
/// lookup gives each character (see `crate::ordt::device_weight`). A
/// pure-ASCII (English) headword set counts as Latin.
fn headwords_are_latin(entries: &[DictionaryEntry]) -> bool {
    let mut latin = 0usize;
    let mut other = 0usize;
    for entry in entries {
        for ch in entry.headword.chars() {
            let cp = ch as u32;
            // Only non-ASCII letters carry script signal; ASCII is shared.
            if cp <= 0x7F || !ch.is_alphabetic() {
                continue;
            }
            match cp {
                // Latin-1 Supplement, Latin Extended-A/B, Latin Extended
                // Additional (Vietnamese etc.).
                0x00C0..=0x024F | 0x1E00..=0x1EFF => latin += 1,
                _ => other += 1,
            }
        }
    }
    // No non-ASCII letters at all (plain ASCII Latin), or a Latin majority.
    other == 0 || latin >= other
}

/// Whether a dictionary's headwords are predominantly Cyrillic-script.
/// Mirrors `headwords_are_latin`, but a pure-ASCII set is NOT Cyrillic.
/// Gates the stress/case lookup-alias pass (issue #17).
fn headwords_are_cyrillic(entries: &[DictionaryEntry]) -> bool {
    let mut cyrillic = 0usize;
    let mut other = 0usize;
    for entry in entries {
        for ch in entry.headword.chars() {
            let cp = ch as u32;
            if cp <= 0x7F || !ch.is_alphabetic() {
                continue;
            }
            match cp {
                // Cyrillic, Cyrillic Supplement, Extended-A/B.
                0x0400..=0x052F | 0x2DE0..=0x2DFF | 0xA640..=0xA69F => cyrillic += 1,
                _ => other += 1,
            }
        }
    }
    cyrillic > 0 && cyrillic >= other
}

/// Strip the combining stress marks Wiktionary-derived Cyrillic sources
/// place over vowels: acute (U+0301, Russian primary stress) and grave
/// (U+0300, secondary stress). These are the only two that appear as
/// combining marks in practice; real letters like й and ё are precomposed
/// code points and pass through untouched.
fn strip_stress_marks(form: &str) -> String {
    form.chars()
        .filter(|&c| c != '\u{0300}' && c != '\u{0301}')
        .collect()
}

/// How many letters of `label` are accented Latin letters from U+00C0 to
/// U+017F that weigh as a letter from `a` to `z`, such as `é`, `Å` and `ş`.
/// `Ø`, `Đ`, `Ħ`, `Ĳ`, `Ł`, `Ŀ`, `Ŋ` and `Ŧ` with their lowercase forms, and
/// `İ` and `ı`, do not count: when a Kindle picks among labels it compares the
/// case of the first eight, reads `İ` as `I` followed by a dot above and `ı` as
/// a letter apart from `i`, so moving them would change which label a lookup
/// opens.
fn accented_letter_count(label: &str) -> usize {
    label
        .chars()
        .filter(|&c| {
            matches!(c, '\u{C0}'..='\u{17F}')
                && !matches!(
                    c,
                    'Ø' | 'ø'
                        | 'Ł'
                        | 'ł'
                        | 'Ŀ'
                        | 'ŀ'
                        | 'Đ'
                        | 'đ'
                        | 'Ħ'
                        | 'ħ'
                        | 'İ'
                        | 'ı'
                        | 'Ĳ'
                        | 'ĳ'
                        | 'Ŋ'
                        | 'ŋ'
                        | 'Ŧ'
                        | 'ŧ'
                )
                && matches!(crate::ordt::device_weight(c as u16), 0x61..=0x7A)
        })
        .count()
}

/// For languages on the generated-ORDT path (Japanese, Chinese, Korean,
/// Arabic; see `crate::ordt::uses_generated_ordt`), labels are encoded
/// as ORDT symbol sequences and sorted by their collation keys instead
/// of UTF-16BE byte order; the returned `OrdtTables` must then be
/// embedded in the orth primary INDX. See `crate::ordt` and issue #11.
fn build_lookup_terms(
    entries: &[DictionaryEntry],
    positions: &[(usize, usize)],
    text_bytes: &[u8],
    headwords_only: bool,
    dict_lang: &str,
    strict_accents: bool,
    fold_accents: bool,
) -> (Vec<LookupTerm>, Option<crate::ordt::OrdtTables>) {
    use std::collections::HashMap;

    // The span one label opens: entry start, text length, the headword's
    // length in the entry, and the entry's ordinal in the source.
    type Span = (usize, usize, usize, usize);

    let mut terms: HashMap<String, Span> = HashMap::new();
    let mut headwords: HashSet<String> = HashSet::new();
    // Labels in document (first-appearance) order. The generated-ORDT
    // symbol table is numbered in this order (symbol 3 is the first
    // label's lead byte; trailing high-byte symbols follow first
    // appearance), so it must match kindlegen's scan order. See crate::ordt.
    let mut ordered_labels: Vec<String> = Vec::new();
    // Spans of labels a second entry carries too. kindlegen writes one index
    // record per entry bearing a label — three entries spelled `いぬ` are
    // three records, and the card pages through all three — while a table
    // keyed by the label string holds one span and every later entry
    // overwrites it. The earlier spans are kept here and appended to the
    // label's run when the terms are emitted, so a repeated label costs one
    // extra record per repeat and nothing at all for the usual unique label.
    let mut repeated: HashMap<String, Vec<Span>> = HashMap::new();

    for (entry_ordinal, (entry, &(start_pos, text_len))) in
        entries.iter().zip(positions.iter()).enumerate()
    {
        let hw = &entry.headword;
        let hw_bytes = hw.as_bytes();
        let mut hw_display_len = 3 + hw_bytes.len() + 4 + 1;

        if start_pos > 0 && start_pos + hw_display_len <= text_bytes.len() {
            let mut expected = Vec::new();
            expected.extend_from_slice(b"<b>");
            expected.extend_from_slice(hw_bytes);
            expected.extend_from_slice(b"</b> ");
            let actual = &text_bytes[start_pos..start_pos + hw_display_len];
            if actual != expected.as_slice() {
                hw_display_len = 3 + hw_bytes.len() + 4;
            }
        }

        if let Some(previous) = terms.insert(
            hw.clone(),
            (start_pos, text_len, hw_display_len, entry_ordinal),
        ) {
            repeated.entry(hw.clone()).or_default().push(previous);
        } else {
            ordered_labels.push(hw.clone());
        }
        headwords.insert(hw.clone());

        // The entry's other orths are index labels over the SAME span: a
        // lookup for any of them should open this entry, so they need no
        // locating of their own. They are inserted before the inflections
        // loop below, which is the order kindlegen's per-orth labels follow,
        // and they bypass `headwords_only` because they are spellings of the
        // headword rather than separate inflected forms.
        for alias in &entry.aliases {
            if alias.is_empty() {
                continue;
            }
            let span = (start_pos, text_len, hw_display_len, entry_ordinal);
            match terms.entry(alias.clone()) {
                // Another entry already carries this orth. kindlegen gives
                // each of them its own record, which is what lets a lookup
                // offer both definitions instead of only the last one read.
                std::collections::hash_map::Entry::Occupied(mut slot) => {
                    let previous = *slot.get();
                    if previous.3 != entry_ordinal {
                        repeated.entry(alias.clone()).or_default().push(previous);
                    }
                    slot.insert(span);
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    ordered_labels.push(slot.key().clone());
                    slot.insert(span);
                    headwords.insert(alias.clone());
                }
            }
        }
    }

    if !headwords_only {
        let bad_chars: HashSet<char> = "()[]{}".chars().collect();
        for (entry_ordinal, (entry, &(start_pos, text_len))) in
            entries.iter().zip(positions.iter()).enumerate()
        {
            for iform in &entry.inflections {
                if !terms.contains_key(iform) && !iform.chars().any(|c| bad_chars.contains(&c)) {
                    let hw = &entry.headword;
                    let hw_display_len = if let Some((_, _, hdl, _)) = terms.get(hw) {
                        *hdl
                    } else {
                        3 + iform.len() + 4 + 1
                    };
                    ordered_labels.push(iform.clone());
                    terms.insert(
                        iform.clone(),
                        (start_pos, text_len, hw_display_len, entry_ordinal),
                    );
                }
            }
        }
    }

    // Cyrillic lookup aliases (issue #17): books disagree about stress marks
    // (пробормота́в vs пробормотав) and the firmware's case-folded search
    // misses forms that only exist upper-cased (an all-caps ФСБ entry is
    // never found until a lowercase фсб label exists; see
    // reader-dict/monolingual#2623, where sources work around both by
    // duplicating entries). Add stress-stripped and lowercased spellings of
    // every indexed form as extra flat entries pointing at the same
    // definition, so a source only needs to ship one spelling. Forms the
    // source already provides dedupe.
    //
    // `--strict-accents` (the exact-match override) skips the stress-stripped
    // spellings. A Russian dictionary still gets the lowercase one: the
    // Paperwhite 4 (firmware 5.16.5) lowercases every word it looks up in a
    // Russian dictionary, so there a capitalized headword with no lowercase
    // label ("Москва", "США") is found by no spelling at all. Ukrainian,
    // Bulgarian and other Cyrillic dictionaries are looked up as typed on the
    // Kindle 4 and the Paperwhite 4, so under `--strict-accents` they get
    // no alias.
    let russian = locale_code(dict_lang) & 0xFF == 0x19;
    if (!strict_accents || russian) && headwords_are_cyrillic(entries) {
        // In a Russian dictionary the lowercase alias is lowercased the way
        // the Paperwhite 4 and 5 lowercase the word they search for, which
        // keeps `σ` in `ΑΣ1Α` and `ΑΣ-Α` and writes `ς` in `ΑΣ:Α`.
        let lowercase = |word: &str| {
            if russian {
                crate::lookup::lowercase_for_russian(word)
            } else {
                word.to_lowercase()
            }
        };
        let mut added = 0usize;
        let snapshot: Vec<String> = ordered_labels.clone();
        for label in snapshot {
            let target = terms[&label];
            let aliases = if strict_accents {
                vec![lowercase(&label)]
            } else {
                let stripped = strip_stress_marks(&label);
                let lowered = lowercase(&label);
                let lowered_stripped = lowercase(&stripped);
                vec![stripped, lowered, lowered_stripped]
            };
            for alias in aliases {
                if alias != label && !terms.contains_key(&alias) {
                    ordered_labels.push(alias.clone());
                    terms.insert(alias, target);
                    added += 1;
                }
            }
        }
        if added > 0 {
            if strict_accents {
                eprintln!("  Added {added} Cyrillic lowercase lookup aliases");
            } else {
                eprintln!("  Added {added} Cyrillic stress/case lookup aliases");
            }
        }
    }

    // Non-breaking and other exotic spaces (issue #36). A scraped headword
    // picks these up easily: "A&nbsp;B" indexes as U+00A0 while a reader who
    // taps the phrase sends U+0020, and nothing folds the two, so the entry is
    // simply unreachable. Add a plain-space spelling of every affected label,
    // pointing at the same definition. Additive, like the Cyrillic pass above,
    // so a source that already ships both forms just dedupes.
    {
        let mut added = 0usize;
        let snapshot: Vec<String> = ordered_labels.clone();
        for label in snapshot {
            let alias = normalize_exotic_spaces(&label);
            if alias != label && !alias.trim().is_empty() && !terms.contains_key(&alias) {
                let target = terms[&label];
                ordered_labels.push(alias.clone());
                terms.insert(alias, target);
                added += 1;
            }
        }
        if added > 0 {
            eprintln!("  Added {added} plain-space lookup aliases");
        }
    }

    // Romanian s and t with a comma below (ș ț) or a cedilla (ş ţ). Both
    // spellings are common in Romanian text, and the Kindle 4 and the
    // Paperwhite 4 weigh them differently: the comma-below letters count for
    // nothing, the cedilla letters as s and t. So "şcoală" typed with a
    // cedilla never finds a headword written "școală", and the other way
    // round. Every label with a comma-below letter gets its cedilla spelling,
    // which the search weighs as the same word written with a plain s or t.
    // So where the dictionary lacks those words, the alias also opens for the
    // plain spelling ("tară" opens "țară") and for a word whose comma-below
    // letters, weighing nothing, leave the same letters: "servește" opens
    // "șervete" and "știe" opens "ție". A word the dictionary has as a label
    // still opens its own entry. A label with a cedilla letter gets its
    // comma-below spelling only in a Romanian dictionary: elsewhere, as in
    // Turkish "şehir", that alias would weigh as "ehir" and open for words
    // that merely lack the letter.
    //
    // Japanese, Chinese, Korean and Arabic-script dictionaries get no such
    // alias. Their generated tables sort "Timişoara" before "Timișoara", the
    // reverse of the Kindle's order, so there the alias hid the headword it
    // was added for.
    let generated = crate::ordt::uses_generated_ordt(dict_lang);
    if !generated {
        let romanian = locale_code(dict_lang) & 0xFF == 0x18;
        let mut added = 0usize;
        let snapshot: Vec<String> = ordered_labels.clone();
        for label in snapshot {
            let target = terms[&label];
            for alias in romanian_letter_aliases(&label, romanian) {
                if let std::collections::hash_map::Entry::Vacant(slot) = terms.entry(alias) {
                    ordered_labels.push(slot.key().clone());
                    slot.insert(target);
                    added += 1;
                }
            }
        }
        if added > 0 {
            eprintln!("  Added {added} Romanian s/t spelling lookup aliases");
        }
    }

    // The spelling a Kindle looks a label up by. A Kindle rewrites a tapped
    // word before searching (`lookup::kindle_spellings` gives the Paperwhite
    // 5's rewrite and the Kindle 4's), so a label the rewrite changes is never
    // matched as written. When the rewrite only drops characters that weigh
    // nothing, as in "Bsp." and "Bsp", the label is still found. When it drops
    // letters or digits it is not: "MP3" is looked up as "MP", "COVID-19" as
    // "COVID", a Thai word ending in U+0E4C without it, and in an Italian or
    // French book "l'altro" as "altro". Such a label gets the rewritten
    // spelling as an alias for its entry, for a book in the dictionary's
    // language and for a book in a language with no rules of its own. The
    // Kindle 4 also drops the marks at the end of a word that the Paperwhite 4
    // and 5 keep, such as the Thai vowel signs and tone marks and a final
    // combining accent, so a label also gets the spelling the Kindle 4 looks
    // it up by in a book in the dictionary's language, except with
    // --strict-accents. The alias is left out when some label, or another
    // rewritten spelling, of a different entry weighs the same, since the
    // alias would then take that entry's lookups or open for the wrong word:
    // "MP3" and "MP4" get no "MP".
    // The Japanese, Chinese, Korean and Arabic-script dictionaries keep the
    // labels the source gives.
    if !generated {
        use rayon::prelude::*;
        let language = (locale_code(dict_lang) & 0xFF) as u8;
        // The weights of a label as it is stored, before any length cut.
        let key_of = |text: &str| {
            let units: Vec<u16> =
                crate::ordt::label_codepoints(&crate::ordt::stored_label_text(text))
                    .into_iter()
                    .filter_map(char::from_u32)
                    .collect::<String>()
                    .encode_utf16()
                    .collect();
            crate::ordt::device_collation_key(&units)
        };
        // Each rewritten spelling no label has and whose weights differ from
        // its label's, with those weights, whether only the Kindle 4 looks
        // the label up by it, and the label's term, in label order.
        type Alias = (String, Vec<u16>, bool, (usize, usize, usize, usize));
        let aliases: Vec<Alias> = ordered_labels
            .par_iter()
            .flat_map_iter(|label| {
                let target = terms[label];
                let mut label_key = None;
                let mut out = Vec::new();
                // A label that spells a letter as its marker and second letter,
                // as an unpacked dictionary does, is stored as that letter, so
                // it is rewritten as that letter too: U+0001 followed by
                // "Euvre" is "Œuvre", which the rewrite leaves alone, and not
                // "Euvre", which would become an alias.
                let written = crate::ordt::marker_pairs_joined(label);
                for spelling in crate::lookup::kindle_spellings(&written, language) {
                    // A Kindle 4 spelling can drop a combining accent, which
                    // --strict-accents asks to keep.
                    if (strict_accents && spelling.kindle4_only)
                        || terms.contains_key(&spelling.text)
                    {
                        continue;
                    }
                    let key = key_of(&spelling.text);
                    if !key.is_empty() && key != *label_key.get_or_insert_with(|| key_of(label)) {
                        out.push((spelling.text, key, spelling.kindle4_only, target));
                    }
                }
                out
            })
            .collect();
        if !aliases.is_empty() {
            // For each key an alias would have, whether only Kindle 4
            // spellings have it, and the entry it would open, or None once
            // two entries weigh the same. A Paperwhite spelling takes the key
            // from Kindle 4 spellings of other entries, so a Kindle 4 alias
            // never takes a key a Paperwhite looks some label up by.
            let mut claims: HashMap<Vec<u16>, (bool, Option<usize>)> = HashMap::new();
            for (_, key, kindle4_only, target) in &aliases {
                let claim = claims
                    .entry(key.clone())
                    .or_insert((*kindle4_only, Some(target.3)));
                if claim.0 && !*kindle4_only {
                    *claim = (false, Some(target.3));
                } else if claim.0 == *kindle4_only && claim.1 != Some(target.3) {
                    claim.1 = None;
                }
            }
            let taken: Vec<Vec<u16>> = terms
                .par_iter()
                .filter_map(|(label, target)| {
                    let key = key_of(label);
                    match claims.get(&key) {
                        Some((_, Some(entry))) if *entry != target.3 => Some(key),
                        _ => None,
                    }
                })
                .collect();
            for key in taken {
                if let Some(claim) = claims.get_mut(&key) {
                    claim.1 = None;
                }
            }
            let mut added = 0usize;
            for (spelling, key, kindle4_only, target) in aliases {
                if claims[&key] != (kindle4_only, Some(target.3)) {
                    continue;
                }
                if let std::collections::hash_map::Entry::Vacant(slot) = terms.entry(spelling) {
                    ordered_labels.push(slot.key().clone());
                    slot.insert(target);
                    added += 1;
                }
            }
            if added > 0 {
                eprintln!("  Added {added} lookup aliases spelled the way a Kindle looks them up");
            }
        }
    }

    // A capitalized prefix such as "Nach-" in a German dictionary. A Kindle
    // looks up a tapped "Nach-" as "Nach", and a German book tells case apart
    // when it chooses among the labels found, so with no label spelled "Nach"
    // it opens the first label that begins with the word: "Nach-", not
    // "nach". A sentence that starts with "Nach", "Zu" or "Über" then opens
    // the prefix, on the Kindle 4 (firmware 4.1.4), the Paperwhite 4
    // (firmware 5.16.5) and the Paperwhite 5 (firmware 5.19.2) alike. Such
    // words are far more common in text than a capitalized prefix, so the
    // spelling without the hyphen becomes an alias of the entry whose label
    // is that spelling with a lowercase first letter, when no label is
    // spelled that way. "Nach" and "Nach-" then open "nach", as they do in a
    // kindlegen dictionary that lists "Nach-" as an inflected form.
    if locale_code(dict_lang) & 0xFF == 0x07 {
        let mut added = 0usize;
        let snapshot: Vec<String> = ordered_labels.clone();
        for label in snapshot {
            let word = label.trim_end_matches('-');
            let mut chars = word.chars();
            let Some(first) = chars.next() else { continue };
            if word.len() == label.len() || !first.is_uppercase() {
                continue;
            }
            let lowercase: String = first.to_lowercase().chain(chars).collect();
            let Some(&target) = terms.get(&lowercase) else {
                continue;
            };
            if target.3 == terms[&label].3 {
                continue;
            }
            if let std::collections::hash_map::Entry::Vacant(slot) = terms.entry(word.to_string()) {
                ordered_labels.push(slot.key().clone());
                slot.insert(target);
                added += 1;
            }
        }
        if added > 0 {
            eprintln!("  Added {added} German capitalized lookup aliases");
        }
    }

    eprintln!("Encoding {} unique lookup terms...", terms.len());
    // A Kindle weighs the Hangul jamo in an order this sort does not
    // reproduce (see `ordt::is_unmodeled_hangul_jamo`), so name the labels
    // that may be out of reach rather than leave that to a failed lookup.
    if !generated {
        let mut jamo: Vec<&String> = terms
            .keys()
            .filter(|label| {
                label
                    .encode_utf16()
                    .any(crate::ordt::is_unmodeled_hangul_jamo)
            })
            .collect();
        if !jamo.is_empty() {
            jamo.sort_unstable();
            let examples: Vec<String> = jamo.iter().take(5).map(|l| format!("{l:?}")).collect();
            let (terms_contain, these, them) = if jamo.len() == 1 {
                ("lookup term contains", "this term", "it")
            } else {
                ("lookup terms contain", "these terms", "them")
            };
            eprintln!(
                "Warning: {} {terms_contain} Hangul jamo (U+1100 to U+11F9 or U+3131 to \
                 U+318E): {}{}. A Kindle weighs these characters in an order kindling does not \
                 reproduce in this dictionary, so {these}, and terms stored near {them}, may \
                 open nothing on the device.",
                jamo.len(),
                examples.join(", "),
                if jamo.len() > examples.len() {
                    format!(" and {} more", jamo.len() - examples.len())
                } else {
                    String::new()
                }
            );
        }
    }
    // Is this a Latin-script dictionary? Latin dictionaries default to the
    // exact-accent table below; Greek, Cyrillic and other scripts keep plain
    // UTF-16 labels. Either way the labels are sorted the way the Kindle
    // weighs them (see `crate::ordt::device_weight`).
    let is_latin = headwords_are_latin(entries);

    // Label storage:
    //   - Japanese, Chinese, Korean and Arabic-script dictionaries: generated
    //     kana/literal ORDT tables (per character).
    //   - Exact mode: a per-character ORDT in which every character is its own
    //     symbol, so the Kindle shows each headword as written. The DEFAULT for
    //     Latin dictionaries (kindlegen's Latin layout too), and what
    //     `--strict-accents` forces for any script.
    //   - Ukrainian: plain UTF-16 labels with identity symbols below U+0300
    //     and zero-weight punctuation, in both default and strict modes.
    //   - Otherwise plain UTF-16 labels: with the ORDT/SPL blob taken from a
    //     kindlegen Greek dictionary for Greek, and for Latin with
    //     `--fold-accents`; with no blob for Cyrillic and other scripts.
    //   Outside the generated tables every mode sorts labels by
    //   `ordt::device_collation_key`, so the modes open the same entries.
    let want_exact = strict_accents || (is_latin && !fold_accents);
    let gen_ordt = if locale_code(dict_lang) & 0xFF == 0x22 {
        // Ukrainian native lookup needs Latin query symbols (#74) and a
        // zero-weight NUL (#71), with the existing UTF-16 label values.
        // Keeping the letters literal also avoids the native path's failed
        // Cyrillic-to-symbol conversion in --strict-accents builds (#72).
        Some(crate::ordt::OrdtTables::new_unicode())
    } else if generated {
        let refs: Vec<&str> = ordered_labels.iter().map(|s| s.as_str()).collect();
        Some(crate::ordt::OrdtTables::new(&refs))
    } else if want_exact {
        let refs: Vec<&str> = ordered_labels.iter().map(|s| s.as_str()).collect();
        Some(crate::ordt::OrdtTables::new_exact(&refs))
    } else {
        None
    };

    let mut label_bytes_map: HashMap<String, Vec<u8>> = HashMap::new();
    for label in terms.keys() {
        let bytes = match &gen_ordt {
            Some(tables) => tables.encode_label(label),
            // Plain UTF-16 labels are stored as the exact table stores them
            // (see `ordt::encode_plain_label`).
            None => crate::ordt::encode_plain_label(label),
        };
        label_bytes_map.insert(label.clone(), bytes);
    }

    let mut sorted_labels: Vec<String> = terms.keys().cloned().collect();
    {
        // The order the firmware searches in, whatever form the labels are
        // stored in: plain UTF-16, an exact table's symbols, or a generated
        // kana/literal table. The Kindle decodes each stored label through
        // ORDT2 and weighs the *characters* it gets back
        // (see `ordt::device_collation_key`), so a generated table's ORDT1
        // weight order is NOT the lookup order - a Latin letter in a
        // Japanese dictionary is a low code point to the firmware ("E.T."
        // and "r" sort between the digits and the kana), while its ORDT
        // symbol can sit anywhere in the table. Sorting a Japanese
        // dictionary by its symbol numbers put 1,120 of 68,238 label pairs
        // out of the firmware's order and hid the entries behind them
        // (Wadoku on a Kindle Basic 5); kindlegen's own build is out of it
        // 430 times. A label sorted anywhere
        // else can be missed, and so can neighbors the search steps over:
        // "T-shirt" sorted with its hyphen as a low letter hid "tabacco",
        // Romanian "școală" sorted as "scoala" hid "copil", "из-под" in
        // byte order hid "изба", and "Zebra" in byte order hid "apple".
        //
        // The Kindle returns every label with the word's key, in stored
        // order, and opens the one spelled exactly like the word, else the
        // first one equal to it ignoring case (German books compare the
        // case of every letter too, and Danish books the case of `a`, `c`,
        // `d`, `e`, `i`, `o` and `y`), else a prefix match, else the first
        // of them. So among equal keys the order decides what opens for a
        // word spelled like none of them. The order is:
        //
        // 1. A label the Kindle rewrites when it is tapped (see
        //    `lookup::kindle_rewrites_label`). Such a label never equals
        //    the word it is looked up by, so it opens for its own spelling
        //    only as the first of its run, while a label the Kindle keeps
        //    is still found by its exact spelling wherever it is stored. In
        //    a Norwegian dictionary "-aren" is looked up as "aren", and
        //    now opens itself rather than "åren".
        // 2. More apostrophes (', ’ or ʼ): a tapped "Дем’янюка" is looked
        //    up as "Дем'янюка", which equals neither "Дем’янюка" nor
        //    "Демянюка" in that comparison, and "donʼt" equals neither
        //    "don't" nor "dont", so they would otherwise open "Демянюка"
        //    and "dont".
        // 3. Outside Danish dictionaries, fewer accented Latin letters. A
        //    word that equals none of the labels then opens the plain one:
        //    in a Norwegian dictionary "FØRER" opens "fører" rather than
        //    "fôrer", and in a German book a sentence-initial "Schlagen"
        //    opens "schlagen" rather than "Schlägen". Most books ignore the
        //    case of accented letters in that comparison, so an accented
        //    label still opens for its own spelling in capitals. A German
        //    book compares case, so there "ABSCHLÄGE" equals none of the
        //    labels and opens "abschlage" rather than "Abschläge". In a
        //    Danish dictionary, where `å` is a letter of its own, counting
        //    accents made capitalized words such as "ÅRET" open a different
        //    word.
        // 4. Fewer capital letters, so a sentence-initial "If" opens "if"
        //    rather than "IF". In a German or Danish dictionary only a label
        //    with no lowercase letter moves back: there a word in capitals
        //    equals neither twin and opens the first, and "HAUS" should
        //    open "Haus" rather than "haus". Capitals do not count for
        //    rewritten labels: "A.I." and "a.i." are both looked up without
        //    the last period, so only the first opens, and "A.I." opens for
        //    its own spelling, as it did in 0.45.1.
        // 5. Fewer units that weigh nothing.
        // 6. The spelling without `ß`, `æ`, `œ` or `ĳ` ("DASS" opens
        //    "dass" rather than "daß" in a German book).
        // 7. The units that weigh nothing, compared in code order, so
        //    "andr-" comes before "Andr." and opens for its own spelling,
        //    as it did in 0.45.1.
        // 8. Encoded bytes. Labels stored as the same bytes, such as two
        //    cut to the same 254 bytes, are then ordered by their text, so
        //    every build of a dictionary writes the same file.
        //
        // The keys and the other counts that come from the stored label
        // use the units as stored, cut to the entry writer's 254 bytes,
        // since that is what the Kindle compares.
        struct Order {
            key: Vec<u16>,
            rewritten: bool,
            apostrophes: usize,
            accented: usize,
            capitals: usize,
            skipped: Vec<u16>,
            pairs: usize,
        }
        let language = (locale_code(dict_lang) & 0xFF) as u8;
        // Danish (0x06) and German (0x07).
        let case_compared = matches!(language, 0x06 | 0x07);
        let danish = language == 0x06;
        let orders: HashMap<&String, Order> = label_bytes_map
            .iter()
            .map(|(label, bytes)| {
                let stored = &bytes[..bytes.len().min(indx::MAX_INDX_LABEL_BYTES)];
                let units: Vec<u16> = match &gen_ordt {
                    Some(tables) => tables.stored_units(stored),
                    None => stored
                        .chunks_exact(2)
                        .map(|c| u16::from_be_bytes([c[0], c[1]]))
                        .collect(),
                };
                // The letters a label spells as a marker and its second
                // letter count as the letters they are stored as.
                let text = crate::ordt::marker_pairs_joined(label);
                let rewritten = crate::lookup::kindle_rewrites_label(&units, language);
                let capitals = if rewritten {
                    0
                } else if case_compared {
                    usize::from(
                        text.chars().any(char::is_uppercase)
                            && !text.chars().any(char::is_lowercase),
                    )
                } else {
                    text.chars().filter(|c| c.is_uppercase()).count()
                };
                let order = Order {
                    key: crate::ordt::device_collation_key(&units),
                    rewritten,
                    apostrophes: text
                        .chars()
                        .filter(|c| matches!(c, '\'' | '\u{2019}' | '\u{2BC}'))
                        .count(),
                    accented: if danish {
                        0
                    } else {
                        accented_letter_count(&text)
                    },
                    capitals,
                    skipped: crate::ordt::skipped_units(&units),
                    pairs: crate::ordt::one_letter_pair_count(label),
                };
                (label, order)
            })
            .collect();
        sorted_labels.sort_by(|a, b| {
            let (oa, ob) = (&orders[a], &orders[b]);
            oa.key
                .cmp(&ob.key)
                .then_with(|| ob.rewritten.cmp(&oa.rewritten))
                .then_with(|| ob.apostrophes.cmp(&oa.apostrophes))
                .then_with(|| oa.accented.cmp(&ob.accented))
                .then_with(|| oa.capitals.cmp(&ob.capitals))
                .then_with(|| oa.skipped.len().cmp(&ob.skipped.len()))
                .then_with(|| oa.pairs.cmp(&ob.pairs))
                .then_with(|| oa.skipped.cmp(&ob.skipped))
                .then_with(|| label_bytes_map[a].cmp(&label_bytes_map[b]))
                .then_with(|| a.cmp(b))
        });
    }

    // One record per entry carrying the label, in the label's own run. The
    // firmware returns every label with the word's key in stored order and
    // opens the first of them, so the repeats take their source order back
    // here: kindlegen lists the three `いぬ` records by position, and so does
    // this, which is what makes the card open on the same entry as its own.
    let record_count = sorted_labels.len() + repeated.values().map(Vec::len).sum::<usize>();
    let mut lookup_terms: Vec<LookupTerm> = Vec::with_capacity(record_count);
    for label in &sorted_labels {
        let mut spans: Vec<Span> = repeated.get(label).cloned().unwrap_or_default();
        spans.push(terms[label]);
        if spans.len() > 1 {
            spans.sort_by_key(|span| span.3);
        }
        for (start_pos, text_len, hw_display_len, source_ordinal) in spans {
            lookup_terms.push(LookupTerm {
                label: label.clone(),
                label_bytes: label_bytes_map[label].clone(),
                start_pos,
                text_len,
                headword_display_len: hw_display_len,
                source_ordinal,
            });
        }
    }
    (lookup_terms, gen_ordt)
}

#[cfg(test)]
mod punctuated_label_order_tests {
    use super::*;

    fn entry(headword: &str) -> DictionaryEntry {
        DictionaryEntry {
            headword: headword.to_string(),
            aliases: Vec::new(),
            inflections: Vec::new(),
            html_content: String::new(),
        }
    }

    // Labels around the ones a Kindle 4 could not find in reader.dict's
    // Italian dictionary (tabacco, T-shirt, tabaccaio, tutta, posta, -a, a,
    // 'ndrangheta, cittadini, sia), mixed with other labels from that
    // dictionary and with made-up ones (ts, tutt’altro, post-it, a.C., aaa,
    // ndrangheta, l'acqua, «ciao», ciaa, sì—no, n, n.º, naa, nzz, Fuß,
    // Futter, exa, tshirt) that pin the Latin-1, General Punctuation and ß
    // cases.
    const LATIN: &[&str] = &[
        "tabacco",
        "T-shirt",
        "tabaccaio",
        "tè",
        "tsunami",
        "ts",
        "tutta",
        "tutt'al più",
        "tutt’altro",
        "tutto",
        "posta",
        "post-it",
        "postare",
        "a.C.",
        "aaa",
        "abaco",
        "-a",
        "a",
        "'ndrangheta",
        "ndrangheta",
        "città",
        "cittadini",
        "perché",
        "l'acqua",
        "lacca",
        "«ciao»",
        "ciaa",
        "ciao",
        "sì—no",
        "sia",
        "sinistra",
        "n",
        "n.º",
        "naa",
        "nzz",
        "Fuß",
        "Futter",
        "fusa",
        "ex",
        "ex-",
        "exa",
        "tshirt",
    ];

    /// The key a Kindle lookup compares these labels by, written out
    /// independently of `crate::ordt`: case and the few accents used above
    /// folded, the punctuation the Kindle skips left out, and ß compared as ss.
    fn device_key(s: &str) -> Vec<char> {
        s.replace('ß', "ss")
            .chars()
            .filter(|c| !matches!(c, '-' | '\'' | '.' | '’' | '«' | '»' | '—' | 'º'))
            .flat_map(char::to_lowercase)
            .map(|c| match c {
                'à' => 'a',
                'è' | 'é' => 'e',
                'ì' => 'i',
                'ù' => 'u',
                c => c,
            })
            .collect()
    }

    fn sorted(headwords: &[&str], lang: &str, fold_accents: bool) -> Vec<String> {
        let entries: Vec<DictionaryEntry> = headwords.iter().map(|h| entry(h)).collect();
        let positions: Vec<(usize, usize)> = entries.iter().map(|_| (0, 0)).collect();
        let (terms, _) =
            build_lookup_terms(&entries, &positions, b"", false, lang, false, fold_accents);
        terms.into_iter().map(|t| t.label).collect()
    }

    #[test]
    fn ukrainian_uses_literal_letters_in_default_and_strict_modes() {
        let words = ["одразу", "сум’яття", "сум'яття", "сумʼяття", "Київ", "𠀀"];
        let entries: Vec<DictionaryEntry> = words.iter().map(|h| entry(h)).collect();
        let positions: Vec<(usize, usize)> = entries.iter().map(|_| (0, 0)).collect();
        for language in ["uk", "uk-UA", "UK_ua"] {
            for strict in [false, true] {
                let (terms, table) =
                    build_lookup_terms(&entries, &positions, b"", false, language, strict, false);
                let table = table.expect("native Ukrainian lookup needs the NUL weight");
                assert_eq!(table.count(), 0x300);
                assert_eq!(table.ordt_type(), 0);
                for term in terms {
                    assert_eq!(
                        term.label_bytes,
                        crate::ordt::encode_plain_label(&term.label)
                    );
                }
            }
        }
    }

    #[test]
    fn punctuated_latin_headwords_sort_as_if_unpunctuated() {
        for fold_accents in [false, true] {
            let labels = sorted(LATIN, "it", fold_accents);
            // The one alias is "acqua", the spelling an Italian book looks
            // "l'acqua" up by.
            assert_eq!(labels.len(), LATIN.len() + 1);
            assert!(labels.iter().any(|l| l == "acqua"));
            for w in labels.windows(2) {
                assert!(
                    device_key(&w[0]) <= device_key(&w[1]),
                    "fold_accents={fold_accents}: {:?} sorts before {:?} in {labels:?}",
                    w[0],
                    w[1]
                );
            }
            let pos = |s: &str| labels.iter().position(|l| l == s).unwrap();
            assert!(pos("ts") < pos("T-shirt") && pos("T-shirt") < pos("tsunami"));
            assert!(pos("tutta") < pos("tutt'al più") && pos("tutt'al più") < pos("tutto"));
            assert!(pos("tutt’altro") < pos("tutto"));
            assert!(pos("ciaa") < pos("«ciao»") && pos("«ciao»") < pos("sia"));
            assert!(pos("sia") < pos("sinistra") && pos("sinistra") < pos("sì—no"));
            assert!(pos("n.º") < pos("naa"), "º is skipped, not sorted after z");
            assert!(pos("fusa") < pos("Fuß") && pos("Fuß") < pos("Futter"));
            // Equal keys: a label the Kindle rewrites ("ex-" is looked up as
            // "ex") comes first, then the one with more apostrophes, then the
            // one with fewer accented letters, then fewer capitals, then fewer
            // skipped characters.
            assert!(pos("tshirt") < pos("T-shirt"));
            assert!(pos("ex-") < pos("ex") && pos("ex") < pos("exa"));
            assert!(pos("'ndrangheta") < pos("ndrangheta"));
        }
    }

    #[test]
    fn punctuated_cyrillic_headwords_sort_as_if_unpunctuated() {
        // Byte order for the letters, as before, with hyphens and periods
        // skipped: "из-под" collates as "изпод", "т.к." as "тк". "те" and
        // "т.е." have the same letters. The Kindle looks "т.е." up without
        // its last period, so it comes first, while "ό,τι", which it looks up
        // as written, comes after "ότι", which has fewer skipped characters.
        let labels = sorted(
            &["т.к.", "из-под", "изба", "т.е.", "те", "театр", "избегать"],
            "ru",
            false,
        );
        assert_eq!(
            labels,
            ["изба", "избегать", "из-под", "т.е.", "те", "театр", "т.к."]
        );
        let labels = sorted(&["κλπ", "ότι", "κ.λπ.", "ό,τι"], "el", false);
        assert_eq!(labels, ["κ.λπ.", "κλπ", "ότι", "ό,τι"]);
    }

    #[test]
    fn two_letter_forms_sort_spelled_out_in_every_path() {
        // ß, æ and œ sort as ss, ae and oe, and ĳ as ij, whether the labels
        // use the exact table, the fold blob or plain UTF-16 labels. Among equal
        // keys the spelling without the letter comes first.
        let de = [
            "Futter", "Fuß", "Fusion", "Strasse", "Straße", "Strauch", "daß", "dass", "da",
        ];
        for fold_accents in [false, true] {
            let labels = sorted(&de, "de", fold_accents);
            assert_eq!(
                labels,
                [
                    "da", "dass", "daß", "Fusion", "Fuß", "Futter", "Strasse", "Straße", "Strauch"
                ],
                "fold_accents={fold_accents}"
            );
        }
        let labels = sorted(
            &["zebra", "cœur", "Zebra", "apple", "Fuß", "из", "coeur"],
            "ru",
            false,
        );
        // The Cyrillic case aliases of the Latin labels come along.
        let pos = |s: &str| labels.iter().position(|l| l == s).unwrap();
        assert!(pos("apple") < pos("cœur") && pos("coeur") < pos("Fuß"));
        assert!(pos("Fuß") < pos("Zebra") && pos("zebra") < pos("из"));
    }

    #[test]
    fn plain_utf16_labels_store_the_marker_form() {
        let entries: Vec<DictionaryEntry> = ["Straße", "из"].iter().map(|h| entry(h)).collect();
        let positions: Vec<(usize, usize)> = entries.iter().map(|_| (0, 0)).collect();
        let (terms, tables) =
            build_lookup_terms(&entries, &positions, b"", false, "ru", false, false);
        assert!(tables.is_none());
        let strasse = terms.iter().find(|t| t.label == "Straße").unwrap();
        let units: Vec<u16> = strasse
            .label_bytes
            .chunks(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(units, [0x53, 0x74, 0x72, 0x61, 5, 0x73, 0x65]);
    }

    #[test]
    fn cyrillic_no_break_space_and_superscripts_sort_as_space_and_digit() {
        // In raw byte order U+00A0 and ² sort after every ASCII character, so
        // "м²" landed after "м3" and "до\u{A0}свидания" after "до2".
        let labels = sorted(
            &["м3", "м²", "м1", "до2", "до\u{A0}свидания", "до1"],
            "ru",
            false,
        );
        // The build also adds the plain-space spelling as an alias (issue
        // #36); it ties with the no-break one and sorts first by bytes.
        assert_eq!(
            labels,
            [
                "до свидания",
                "до\u{A0}свидания",
                "до1",
                "до2",
                "м1",
                "м²",
                "м3"
            ]
        );
        let labels = sorted(&["пʼять", "пан", "пап"], "uk", false);
        assert_eq!(labels, ["пан", "пап", "пʼять"]);
        // A character outside the BMP is written as a surrogate pair and
        // still takes part in the order.
        let labels = sorted(&["а\u{1F600}", "аа", "а"], "ru", false);
        assert_eq!(labels, ["а", "аа", "а\u{1F600}"]);
    }

    #[test]
    fn non_latin_capitals_sort_apart_from_lowercase() {
        // The Kindle 4 and the Paperwhite 4 find a Greek, Cyrillic or Armenian
        // capital only where its code point puts it (Ω before α, but Ѡ after
        // я and Ἀ after ἀ), in every mode and in a Latin dictionary too.
        let entries: Vec<DictionaryEntry> = ["πχ", "π.Χ.", "πάθος", "πατέρας", "πυρ"]
            .iter()
            .map(|h| entry(h))
            .collect();
        let positions = vec![(0, 0); entries.len()];
        let (terms, _) = build_lookup_terms(&entries, &positions, b"", false, "el", true, false);
        let labels: Vec<String> = terms.into_iter().map(|t| t.label).collect();
        assert_eq!(labels, ["π.Χ.", "πάθος", "πατέρας", "πυρ", "πχ"]);

        let latin = [
            "ω", "Ω", "β", "Β", "zebra", "più", "però", "perché", "così", "città",
        ];
        for fold_accents in [false, true] {
            assert_eq!(
                sorted(&latin, "it", fold_accents),
                [
                    "città", "così", "perché", "però", "più", "zebra", "Β", "Ω", "β", "ω"
                ],
                "fold_accents = {fold_accents}"
            );
        }
    }

    /// The labels a build writes, in index order, for each way it can store
    /// them.
    fn sorted_in(headwords: &[&str], lang: &str, strict: bool, fold: bool) -> Vec<String> {
        let entries: Vec<DictionaryEntry> = headwords.iter().map(|h| entry(h)).collect();
        let positions = vec![(0, 0); entries.len()];
        let (terms, _) = build_lookup_terms(&entries, &positions, b"", false, lang, strict, fold);
        terms.into_iter().map(|t| t.label).collect()
    }

    /// Every build path: the exact table (Latin default, `--strict-accents`),
    /// plain UTF-16 labels with the fold blob (`--fold-accents`, Greek) and
    /// without it (Cyrillic).
    const PATHS: &[(&str, bool, bool)] = &[
        ("it", false, false),
        ("it", false, true),
        ("uk", false, false),
        ("uk", true, false),
        ("el", false, false),
        ("el", true, false),
    ];

    /// Asserts that `want` appears in `labels` in this order, whatever
    /// aliases the build added in between.
    fn assert_in_order(labels: &[String], want: &[&str], path: &(&str, bool, bool)) {
        let positions: Vec<usize> = want
            .iter()
            .map(|w| {
                labels
                    .iter()
                    .position(|l| l == w)
                    .unwrap_or_else(|| panic!("{path:?}: {w:?} missing from {labels:?}"))
            })
            .collect();
        assert!(
            positions.windows(2).all(|p| p[0] < p[1]),
            "{path:?}: want {want:?}, got {labels:?}"
        );
    }

    #[test]
    fn romanian_comma_below_letters_weigh_nothing_in_every_path() {
        // On the Kindle 4 and the Paperwhite 4, ș and ț weigh nothing, so
        // "școală" is searched for between "coală" and "copil". Sorted as s
        // and t, these words left "școală", "șarpe", "țară" and "țigară"
        // out of reach: "școală" and "țară" opened "coală" and "ară", and
        // "șarpe" and "țigară" opened nothing.
        let words = [
            "școală", "copil", "coală", "stat", "șarpe", "sat", "țară", "ară", "tară", "timp",
            "țigară", "acasă", "scoală",
        ];
        let want = [
            "acasă", "ară", "țară", "șarpe", "coală", "școală", "copil", "țigară", "sat", "scoală",
            "stat", "tară", "timp",
        ];
        for (strict, fold) in [(false, false), (false, true), (true, false)] {
            let labels: Vec<String> = sorted_in(&words, "ro", strict, fold)
                .into_iter()
                .filter(|l| words.contains(&l.as_str()))
                .collect();
            assert_eq!(labels, want, "strict={strict} fold={fold}");
        }
    }

    #[test]
    fn romanian_s_and_t_get_their_other_spelling() {
        // The cedilla letters weigh as s and t and the comma-below letters as
        // nothing, so each spelling is found only by itself unless the other
        // one is stored too.
        for (strict, fold) in [(false, false), (false, true), (true, false)] {
            let labels = sorted_in(&["școală", "Timişoara", "sat"], "ro", strict, fold);
            let mut sorted = labels.clone();
            sorted.sort_unstable();
            assert_eq!(
                sorted,
                ["Timişoara", "Timișoara", "sat", "şcoală", "școală"],
                "strict={strict} fold={fold}"
            );
            // Both spellings of "școală" sort where the Kindle looks for them:
            // the cedilla one as "scoala", after "sat".
            let pos = |s: &str| labels.iter().position(|l| l == s).unwrap();
            assert!(pos("școală") < pos("sat") && pos("sat") < pos("şcoală"));
        }
        // Outside Romanian a cedilla letter is a letter of its own (Turkish
        // "şehir"), so it gets no comma-below spelling, while a comma-below
        // headword still gets its cedilla one.
        let labels = sorted_in(&["şehir", "șarpe", "kapı"], "tr", false, false);
        let mut sorted = labels.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, ["kapı", "şarpe", "şehir", "șarpe"]);
        assert!(romanian_letter_aliases("casa", true).is_empty());
    }

    #[test]
    fn mixed_scripts_and_supplementary_characters_sort_by_code_unit_in_every_path() {
        // Latin letters fold in any dictionary; Greek, Cyrillic and Latin
        // Extended Additional keep their code units, capitals first; a
        // character outside the BMP sorts as its surrogates, after U+D7FF and
        // before U+E000.
        let words = [
            "Zebra", "apple", "из", "Из", "x😀y", "xﬁy", "xay", "Ω", "ω", "ẞa", "Ḃx", "bx",
        ];
        let want = [
            "apple", "bx", "xay", "x😀y", "xﬁy", "Zebra", "Ω", "ω", "Из", "из", "Ḃx", "ẞa",
        ];
        for path in PATHS {
            assert_in_order(&sorted_in(&words, path.0, path.1, path.2), &want, path);
        }
        // Modifier letters and the skipped Extended-B and IPA letters weigh
        // nothing; ư and ơ weigh as u and o.
        let words = [
            "Hawaiʻi", "hawaiian", "hawaii", "ǆep", "ep", "eq", "ưa", "ua", "ub", "ʃip", "ip",
        ];
        let want = [
            "ep", "ǆep", "eq", "hawaii", "Hawaiʻi", "hawaiian", "ip", "ʃip", "ua", "ưa", "ub",
        ];
        for path in PATHS {
            assert_in_order(&sorted_in(&words, path.0, path.1, path.2), &want, path);
        }
    }

    #[test]
    fn generated_ordt_labels_sort_by_device_weight() {
        // Japanese, Chinese, Korean and Arabic-script dictionaries keep their
        // generated ORDT table for label *encoding* but sort by the weights the
        // firmware gives the decoded characters, not by the table's symbol
        // numbers: a Latin letter in a Japanese table is a low letter to the
        // Kindle, not the high symbol index its first appearance earned it.
        // `%`, `_` and `-` weigh nothing at all, so the labels of one key order
        // by the skipped units in code order.
        let ascii = |labels: Vec<String>| -> Vec<String> {
            labels.into_iter().filter(|l| l.is_ascii()).collect()
        };
        for (strict, fold) in [(false, false), (true, false), (false, true)] {
            assert_eq!(
                ascii(sorted_in(
                    &["ba", "ab", "a-b", "a%b", "かき"],
                    "ja",
                    strict,
                    fold
                )),
                ["ab", "a%b", "a-b", "ba"]
            );
            assert_eq!(
                ascii(sorted_in(&["ab", "a_b", "a%b", "水"], "zh", strict, fold)),
                ["ab", "a%b", "a_b"]
            );
        }
    }

    #[test]
    fn generated_ordt_dictionaries_get_no_romanian_aliases() {
        for lang in ["ja", "zh", "ko", "ar", "fa"] {
            let mut labels = sorted_in(&["Timișoara", "şcoală", "水"], lang, false, false);
            labels.sort_unstable();
            assert_eq!(labels, ["Timișoara", "şcoală", "水"], "{lang}");
        }
    }

    #[test]
    fn labels_stored_as_the_same_bytes_sort_by_their_text() {
        // As plain UTF-16 and in the Japanese table these labels are cut to the
        // same 254 bytes (the one-byte exact table stores them whole and
        // apart); whatever order they are read in, they are written in one
        // order.
        let long = "д".repeat(130);
        let words: Vec<String> = ["в", "б", "а"]
            .iter()
            .map(|tail| format!("{long}{tail}"))
            .chain(["кот".to_string()])
            .collect();
        for (lang, strict) in [("ru", false), ("ru", true), ("ja", false)] {
            for rotation in 0..words.len() {
                let mut input: Vec<&str> = words.iter().map(String::as_str).collect();
                input.rotate_left(rotation);
                let labels = sorted_in(&input, lang, strict, false);
                let long_ones: Vec<&String> = labels.iter().filter(|l| l.len() > 200).collect();
                let mut want = long_ones.clone();
                want.sort_unstable();
                assert_eq!(long_ones, want, "{lang} strict={strict}");
            }
        }
    }

    #[test]
    fn plain_utf16_labels_fold_the_prolonged_sound_mark() {
        // The exact table stores ー after kana as a marker for the vowel it
        // lengthens, and plain UTF-16 labels do the same, so "カード" is
        // stored with U+3095 in place of ー and weighs as "かあど".
        for (lang, strict, fold) in [
            ("it", false, true),
            ("ru", false, false),
            ("el", false, false),
        ] {
            let entries: Vec<DictionaryEntry> = ["カード", "かと", "かど", "かあど"]
                .iter()
                .map(|h| entry(h))
                .collect();
            let positions = vec![(0, 0); entries.len()];
            let (terms, tables) =
                build_lookup_terms(&entries, &positions, b"", false, lang, strict, fold);
            assert!(tables.is_none());
            let card = terms.iter().find(|t| t.label == "カード").unwrap();
            assert_eq!(
                card.label_bytes,
                [0x30, 0xAB, 0x30, 0x95, 0x30, 0xC9],
                "{lang}"
            );
            let labels: Vec<&str> = terms.iter().map(|t| t.label.as_str()).collect();
            assert_eq!(labels, ["かあど", "カード", "かと", "かど"], "{lang}");
        }
    }

    #[test]
    fn equal_keys_put_fewer_skipped_units_then_the_spelled_out_form_first() {
        let words = ["Stras-se", "Straße", "Strasse", "T-shirt", "tshirt"];
        let want = ["Strasse", "Straße", "Stras-se", "tshirt", "T-shirt"];
        for path in PATHS {
            assert_in_order(&sorted_in(&words, path.0, path.1, path.2), &want, path);
        }
    }

    #[test]
    fn equal_keys_put_rewritten_labels_apostrophes_accents_then_capitals_first() {
        // A word spelled like none of these labels opens the first one equal
        // to it ignoring case, else the first of them all. "-aren" is looked
        // up as "aren", which equals neither "-aren" nor "åren"; "donʼt" with
        // U+02BC equals neither "don't" nor "dont"; "If" equals both "if" and
        // "IF"; "A.I." and "a.i." are both looked up without the last period.
        let words = [
            "åren",
            "-aren",
            "'n",
            "-n",
            "dont",
            "don't",
            "Демянюка",
            "Дем’янюка",
            "kudamm",
            "Ku'damm",
            "IF",
            "if",
            "a.i.",
            "A.I.",
            "Andr.",
            "andr-",
            "пять",
            "пʼять",
        ];
        let want: [[&str; 2]; 9] = [
            ["-aren", "åren"],
            // A rewritten label before one with more apostrophes.
            ["-n", "'n"],
            ["don't", "dont"],
            ["Дем’янюка", "Демянюка"],
            // U+02BC counts as an apostrophe: "п’ять" is looked up as
            // "п'ять", which equals neither label, so the first one opens.
            ["пʼять", "пять"],
            // More apostrophes before fewer capitals.
            ["Ku'damm", "kudamm"],
            ["if", "IF"],
            // Capitals do not count for labels the Kindle rewrites.
            ["A.I.", "a.i."],
            // Then the characters that weigh nothing, in code order.
            ["andr-", "Andr."],
        ];
        let languages = ["de", "da", "tr", "fr", "en"];
        let paths = PATHS
            .iter()
            .copied()
            .chain(languages.iter().map(|&lang| (lang, false, false)));
        for path in paths {
            let labels = sorted_in(&words, path.0, path.1, path.2);
            for pair in &want {
                assert_in_order(&labels, pair, &path);
            }
        }
    }

    #[test]
    fn german_and_danish_ties_move_back_only_labels_without_lowercase_and_danish_skips_accents() {
        // Elsewhere the label with fewer accented letters comes first, then
        // the one with fewer capitals: in a Norwegian dictionary "FØRER"
        // opens "fører" rather than "fôrer" ("ø" does not count, since its
        // case is compared). German books compare the case of every letter,
        // and Danish books the case of `a`, `c`, `d`, `e`, `i`, `o` and `y`, so
        // a word in capitals usually equals neither twin and opens the first;
        // there only a label with no lowercase letter moves back, and
        // "Email" comes before "e-mail", which has a character that weighs
        // nothing. A German dictionary still puts fewer accents first, so a
        // sentence-initial "Schlagen" opens "schlagen" and "wolf" opens
        // "Wolf"; a Danish one does not.
        let words = [
            "fôrer",
            "fører",
            "Email",
            "e-mail",
            "HAUS",
            "Haus",
            "État",
            "état",
            "Schlägen",
            "schlagen",
            "wölf",
            "Wolf",
        ];
        for path in PATHS
            .iter()
            .copied()
            .chain([("tr", false, false), ("fr", false, false)])
        {
            let labels = sorted_in(&words, path.0, path.1, path.2);
            assert_in_order(&labels, &["fører", "fôrer"], &path);
            assert_in_order(&labels, &["e-mail", "Email"], &path);
            assert_in_order(&labels, &["Haus", "HAUS"], &path);
            // Every capital counts, not only the ASCII ones: "ÉTAT" opens
            // "état".
            assert_in_order(&labels, &["état", "État"], &path);
        }
        for lang in ["de", "da"] {
            let path = (lang, false, false);
            let labels = sorted_in(&words, lang, false, false);
            assert_in_order(&labels, &["Email", "e-mail"], &path);
            assert_in_order(&labels, &["Haus", "HAUS"], &path);
        }
        let de = ("de", false, false);
        let labels = sorted_in(&words, "de", false, false);
        assert_in_order(&labels, &["fører", "fôrer"], &de);
        assert_in_order(&labels, &["schlagen", "Schlägen"], &de);
        assert_in_order(&labels, &["Wolf", "wölf"], &de);
        let da = ("da", false, false);
        let labels = sorted_in(&words, "da", false, false);
        assert_in_order(&labels, &["Schlägen", "schlagen"], &da);
    }

    #[test]
    fn a_label_the_kindle_rewrites_gets_its_rewritten_spelling() {
        let headwords = [
            "MP3",
            "COVID-19",
            "l'altro",
            "Bsp.",
            "G7",
            "G8",
            "Ab1",
            "ab",
            "Bb2",
            "tesi",
            "Tesi2",
            "dell'anno1",
            "123",
        ];
        let entries: Vec<DictionaryEntry> = headwords.iter().map(|h| entry(h)).collect();
        let positions: Vec<(usize, usize)> = (0..entries.len()).map(|i| (100 * i, 10)).collect();
        for (strict, fold) in [(false, false), (false, true), (true, false)] {
            let (terms, _) =
                build_lookup_terms(&entries, &positions, b"", false, "it", strict, fold);
            let start = |label: &str| terms.iter().find(|t| t.label == label).map(|t| t.start_pos);
            // Digits or letters rewritten away: the spelling the Kindle looks
            // up opens the same entry, an Italian elision included.
            assert_eq!(start("MP"), Some(0));
            assert_eq!(start("COVID"), Some(100));
            assert_eq!(start("altro"), Some(200));
            assert_eq!(start("Bb"), Some(800));
            // A book in a language with no rules of its own keeps the
            // elision and drops only the digit.
            assert_eq!(start("anno"), Some(1100));
            assert_eq!(start("dell'anno"), Some(1100));
            // "123" is looked up as nothing, so it gets no empty label.
            assert!(terms.iter().all(|t| !t.label.is_empty()));
            // Only characters that weigh nothing dropped: "Bsp." is found by
            // "Bsp" as it is.
            assert_eq!(start("Bsp"), None);
            // Another entry weighs the same: "G7" and "G8" would share "G",
            // "Ab" would weigh like "ab", and "Tesi" like "tesi".
            assert_eq!(start("G"), None);
            assert_eq!(start("Ab"), None);
            assert_eq!(start("Tesi"), None);
            assert_eq!(
                terms.len(),
                headwords.len() + 6,
                "strict={strict} fold={fold}"
            );
        }
        // An English book drops no Italian article, so an English dictionary
        // gets no "altro"; it drops a final 's instead.
        let labels = sorted_in(&["l'altro", "people's"], "en", false, false);
        let mut labels_sorted = labels.clone();
        labels_sorted.sort_unstable();
        assert_eq!(labels_sorted, ["l'altro", "people", "people's"]);
        // A Thai word loses a final U+0E4C in any book.
        let labels = sorted_in(&["พระจันทร์"], "th", false, false);
        assert!(labels.iter().any(|l| l == "พระจันทร"), "{labels:?}");
        // "Straße" is stored and weighed as "Strasse", so the "Strasse" that
        // "Strasse3" is looked up by weighs like it and gets no alias.
        let labels = sorted_in(&["Straße", "Strasse3"], "de", false, false);
        assert_eq!(labels.len(), 2, "{labels:?}");
        // U+0870 became a letter after Unicode 12.1, so "abc\u{870}" is
        // looked up as "abc".
        let labels = sorted_in(&["abc\u{870}"], "en", false, false);
        assert!(labels.iter().any(|l| l == "abc"), "{labels:?}");
        // The Japanese, Chinese, Korean and Arabic-script dictionaries keep
        // their labels.
        for lang in ["ja", "zh", "ko", "ar"] {
            assert_eq!(sorted_in(&["MP3"], lang, false, false), ["MP3"], "{lang}");
        }
    }

    /// Three entries spelled `いぬ` are three index records, the way
    /// kindlegen writes them, and in source order so the firmware's "first of
    /// the run" is the entry kindlegen opens on too. Before this the label
    /// table held one span and the last entry read overwrote the others, so a
    /// lookup offered one of the three and the card said `1 / 2` where
    /// kindlegen's said `1 / 3`.
    #[test]
    fn a_repeated_label_keeps_one_record_per_entry() {
        let entries: Vec<DictionaryEntry> =
            ["\u{3044}\u{306c}"; 3].iter().map(|h| entry(h)).collect();
        let positions = vec![(100, 10), (200, 20), (300, 30)];
        let (terms, _) = build_lookup_terms(&entries, &positions, b"", false, "ja", false, false);
        let spans: Vec<(usize, usize, usize)> = terms
            .iter()
            .filter(|t| t.label == "\u{3044}\u{306c}")
            .map(|t| (t.start_pos, t.text_len, t.source_ordinal))
            .collect();
        assert_eq!(spans, [(100, 10, 0), (200, 20, 1), (300, 30, 2)]);
        // The label is still one label: a repeated one must not be numbered
        // twice in the generated symbol table.
        assert_eq!(
            terms
                .iter()
                .filter(|t| t.label == "\u{3044}\u{306c}")
                .count(),
            3
        );
    }

    /// An orth two entries name keeps both records as well: kindlegen indexes
    /// each entry's own `<idx:orth>` annotation.
    #[test]
    fn an_orth_two_entries_share_keeps_both_records() {
        let mut first = entry("\u{72ac}");
        first.aliases = vec!["\u{3053}\u{3044}\u{306c}".to_string()];
        let mut second = entry("\u{3042}\u{306c}");
        second.aliases = vec!["\u{3053}\u{3044}\u{306c}".to_string()];
        let entries = vec![first, second];
        let positions = vec![(10, 5), (60, 7)];
        let (terms, _) = build_lookup_terms(&entries, &positions, b"", false, "ja", false, false);
        let spans: Vec<(usize, usize, usize)> = terms
            .iter()
            .filter(|t| t.label == "\u{3053}\u{3044}\u{306c}")
            .map(|t| (t.start_pos, t.text_len, t.source_ordinal))
            .collect();
        assert_eq!(spans, [(10, 5, 0), (60, 7, 1)]);
    }

    #[test]
    fn german_capitalized_prefix_gives_its_word_to_the_lowercase_entry() {
        let headwords = [
            "ein", "Ein-", "nach", "Nach-", "Sonder", "sonder", "Sonder-", "Ab-",
        ];
        let entries: Vec<DictionaryEntry> = headwords.iter().map(|h| entry(h)).collect();
        let positions = vec![(0, 0); entries.len()];
        let (terms, _) = build_lookup_terms(&entries, &positions, b"", false, "de", false, false);
        let entry_of = |label: &str| {
            terms
                .iter()
                .find(|t| t.label == label)
                .map(|t| t.source_ordinal)
        };
        // A sentence that starts with "Ein" or "Nach" opens "ein" or "nach",
        // and so does a tapped "Ein-".
        assert_eq!(entry_of("Ein"), entry_of("ein"));
        assert_eq!(entry_of("Nach"), entry_of("nach"));
        // "Sonder" is a label already, and "Ab-" has no "ab" to give it to.
        assert_eq!(terms.iter().filter(|t| t.label == "Sonder").count(), 1);
        assert_eq!(entry_of("Sonder"), Some(4));
        assert_eq!(entry_of("Ab"), None);
        assert_eq!(terms.len(), headwords.len() + 2);
        // Other dictionaries get no such alias.
        assert_eq!(sorted_in(&["ein", "Ein-"], "it", false, false).len(), 2);
        // Only the first letter is lowercased, and every final hyphen is
        // removed: "ÜBER-" adds no alias for "über", and "Zu--" adds "Zu",
        // which opens "zu".
        let labels = sorted_in(&["über", "ÜBER-", "zu", "Zu--"], "de", false, false);
        assert!(!labels.iter().any(|l| l == "ÜBER"), "{labels:?}");
        assert!(labels.iter().any(|l| l == "Zu"), "{labels:?}");
    }

    #[test]
    fn a_label_the_kindle_4_trims_further_gets_that_spelling_too() {
        let start_in = |headwords: &[&str], lang: &str, strict: bool| {
            let entries: Vec<DictionaryEntry> = headwords.iter().map(|h| entry(h)).collect();
            let positions: Vec<(usize, usize)> =
                (0..entries.len()).map(|i| (100 * i, 10)).collect();
            let (terms, _) =
                build_lookup_terms(&entries, &positions, b"", false, lang, strict, false);
            let starts: std::collections::HashMap<String, usize> =
                terms.into_iter().map(|t| (t.label, t.start_pos)).collect();
            starts
        };
        // The Kindle 4 drops the Thai vowel signs and tone marks at the end of
        // a word, which the Paperwhite 4 and 5 keep.
        let th_words = ["กระทู้", "กระจู้", "กระจู๋", "ดี", "ดู", "ครู", "คร์"];
        let th = start_in(&th_words, "th", false);
        assert_eq!(th.get("กระท"), Some(&0));
        // Two entries would share the spelling.
        assert_eq!(th.get("กระจ"), None);
        assert_eq!(th.get("ด"), None);
        // Every Kindle looks "คร์" up as "คร", so that spelling stays with it
        // and "ครู" does not get it.
        assert_eq!(th.get("คร"), Some(&600));
        assert_eq!(th.len(), 9, "{th:?}");
        // A final combining accent goes too, except where the Kindle 4 shows
        // no popup for the word that is left.
        let it_words = ["citta\u{300}", "il\u{301}", "e\u{300}"];
        let it = start_in(&it_words, "it", false);
        assert_eq!(it.get("citta"), Some(&0));
        assert_eq!(it.len(), 4, "{it:?}");
        // --strict-accents keeps only the spellings every Kindle looks up.
        let th = start_in(&th_words, "th", true);
        assert_eq!(th.get("กระท"), None);
        assert_eq!(th.get("คร"), Some(&600));
        assert_eq!(th.len(), 8, "{th:?}");
        assert_eq!(start_in(&it_words, "it", true).len(), 3);
        // Listed the other way around, "คร์" still gets "คร": the spelling
        // the Kindle 4 looks "ครู" up by does not take it from the spelling
        // every Kindle looks "คร์" up by.
        let th = start_in(&["คร์", "ครู"], "th", false);
        assert_eq!(th.get("คร"), Some(&0), "{th:?}");
    }

    #[test]
    fn letters_whose_case_a_kindle_compares_do_not_count_as_accented() {
        // A Kindle compares the case of Ł, Ŀ, Đ, Ħ, ı, Ŋ and Ŧ, so a word in
        // capitals with one of them equals neither twin and opens the first:
        // "ŁAN" opens "łan" and "COĿL" opens "coŀl". Every other accented Latin
        // letter up to U+017F counts, including those that weigh as z, so
        // "FØRER" opens "Fører" rather than "fōrer" and "ŻAR" opens "Zar"
        // rather than "žar".
        let words = [
            "Lan", "łan", "Dak", "đak", "Hal", "ħal", "Iko", "ıko", "Nam", "ŋam", "fōrer", "Fører",
            "žar", "Zar", "Coll", "coŀl", "Tak", "ŧak",
        ];
        let want = [
            ["łan", "Lan"],
            ["đak", "Dak"],
            ["ħal", "Hal"],
            ["ıko", "Iko"],
            ["ŋam", "Nam"],
            ["Fører", "fōrer"],
            ["Zar", "žar"],
            ["coŀl", "Coll"],
            ["ŧak", "Tak"],
        ];
        for path in PATHS.iter().copied().chain([("nb", false, false)]) {
            let labels = sorted_in(&words, path.0, path.1, path.2);
            for pair in &want {
                assert_in_order(&labels, pair, &path);
            }
        }
    }

    #[test]
    fn tie_rules_apply_in_their_order() {
        // In each pair two neighboring rules pick opposite labels, so the pair
        // keeps its order only while the rules do. A word spelled like neither
        // label opens the first one. Apostrophes before accents: "KU'DAMM"
        // opens "Ku'dämm" rather than "kudamm". Accents before capitals:
        // "FØRER" opens "Fører" rather than "fōrer" ("ø" does not count), and
        // "ŻAR" opens "Zar" rather than "žar". Letter pairs before the code
        // order of the characters that weigh nothing: "STRASSE" opens
        // "Stras.se" rather than "Stra-ße", although "-" comes before ".".
        let words = [
            "kudamm", "Ku'dämm", "fōrer", "Fører", "žar", "Zar", "Stra-ße", "Stras.se",
        ];
        let want = [
            ["Ku'dämm", "kudamm"],
            ["Fører", "fōrer"],
            ["Zar", "žar"],
            ["Stras.se", "Stra-ße"],
        ];
        for path in PATHS.iter().copied().chain([("nb", false, false)]) {
            let labels = sorted_in(&words, path.0, path.1, path.2);
            for pair in &want {
                assert_in_order(&labels, pair, &path);
            }
        }
    }

    #[test]
    fn only_a_paperwhite_rewrite_in_the_dictionary_language_moves_a_label_first() {
        // A French book looks "donne-moi" up as "donne", so it comes before
        // "donnemoi" and "donne_moi" opens it. A label that starts with Œ is
        // looked up as written, and only the Kindle 4 drops a voicing mark at
        // the end, so neither moves a label: "ŒUVRE" opens "oeuvre", and
        // "か\u{3099}き" opens "かき".
        let fr = ("fr", false, false);
        let labels = sorted_in(
            &["donnemoi", "donne-moi", "Œuvre", "oeuvre"],
            "fr",
            false,
            false,
        );
        assert_in_order(&labels, &["donne-moi", "donnemoi"], &fr);
        assert_in_order(&labels, &["oeuvre", "Œuvre"], &fr);
        for path in PATHS.iter().copied().chain([fr]) {
            let labels = sorted_in(&["かき\u{3099}", "かき"], path.0, path.1, path.2);
            assert_in_order(&labels, &["かき", "かき\u{3099}"], &path);
        }
    }

    /// A dictionary unpacked from a Kindle file can spell ß, æ and œ as the
    /// marker and the second letter (`Fu`, U+0005, `s`). Rebuilt, it stores
    /// the same labels in the same order as a source that spells the letters,
    /// with no alias for the spelling without the marker ("Euvre").
    #[test]
    fn an_unpacked_headword_builds_as_its_letter() {
        let letters = ["Œuvre", "Fuß", "Cæsar", "Straße", "Strasse", "bœuf", "Ærø"];
        let markers = [
            "\u{1}Euvre",
            "Fu\u{5}s",
            "C\u{4}esar",
            "Stra\u{5}se",
            "Strasse",
            "b\u{2}euf",
            "\u{3}Erø",
        ];
        let stored = |headwords: &[&str], path: &(&str, bool, bool)| -> Vec<Vec<u8>> {
            let entries: Vec<DictionaryEntry> = headwords.iter().map(|h| entry(h)).collect();
            let positions: Vec<(usize, usize)> =
                (0..entries.len()).map(|i| (100 * i, 10)).collect();
            let (terms, _) =
                build_lookup_terms(&entries, &positions, b"", false, path.0, path.1, path.2);
            terms.into_iter().map(|t| t.label_bytes).collect()
        };
        let de = [
            ("de", false, false),
            ("de", false, true),
            ("de", true, false),
        ];
        for path in PATHS.iter().chain(&de) {
            let want = stored(&letters, path);
            assert_eq!(want.len(), letters.len(), "{path:?}");
            assert_eq!(stored(&markers, path), want, "{path:?}");
        }
    }
}

#[cfg(test)]
mod orth_alias_tests {
    use super::*;

    /// One `<idx:entry>` carries an average of 4.86 `<idx:orth>` across the
    /// Wadoku Japanese-German dictionary and up to 306 on a single entry. All
    /// of them have to become index labels pointing at that one entry, or the
    /// headwords that are not the entry's first orth do not resolve.
    #[test]
    fn every_orth_of_an_entry_becomes_a_label_over_that_entry() {
        let entry = DictionaryEntry {
            headword: "あ".into(),
            aliases: vec!["亜".into(), "東亜".into(), "とうあ".into()],
            inflections: vec!["ありゅう".into()],
            html_content: String::new(),
        };
        let positions = vec![(11_976, 4_096)];
        let (terms, _) = build_lookup_terms(&[entry], &positions, b"", false, "ja", false, false);
        // Returned in the Kindle's search order, not source order: what
        // matters here is that each spelling is present at all.
        let labels: Vec<&str> = terms.iter().map(|t| t.label.as_str()).collect();
        for want in ["あ", "亜", "東亜", "とうあ", "ありゅう"] {
            assert!(
                labels.contains(&want),
                "{want:?} is indexed; got {labels:?}"
            );
        }
        for t in &terms {
            assert_eq!(t.start_pos, 11_976, "{} shares the entry's span", t.label);
            assert_eq!(t.text_len, 4_096, "{} shares the entry's length", t.label);
        }
    }

    /// The aliases are the headword spelled other ways, so they must be
    /// indexed even when inflected forms are switched off: dropping them
    /// there is what left 51,514 of Wadoku's 63,155 headwords unindexed.
    #[test]
    fn aliases_survive_headwords_only() {
        let entry = DictionaryEntry {
            headword: "あ".into(),
            aliases: vec!["亜".into()],
            inflections: vec!["ありゅう".into()],
            html_content: String::new(),
        };
        let positions = vec![(0, 100)];
        let (terms, _) = build_lookup_terms(&[entry], &positions, b"", true, "ja", false, false);
        let labels: Vec<&str> = terms.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, vec!["あ", "亜"]);
    }

    /// An orth that is already a label points at the entry that claimed it
    /// first, and must not be re-inserted under a later one.
    #[test]
    fn an_orth_already_used_stays_with_the_entry_that_claimed_it() {
        let entries = vec![
            DictionaryEntry {
                headword: "亜".into(),
                aliases: Vec::new(),
                inflections: Vec::new(),
                html_content: String::new(),
            },
            DictionaryEntry {
                headword: "東亜".into(),
                aliases: vec!["亜".into()],
                inflections: Vec::new(),
                html_content: String::new(),
            },
        ];
        let positions = vec![(100, 10), (200, 10)];
        let (terms, _) = build_lookup_terms(&entries, &positions, b"", false, "ja", false, false);
        let first = terms
            .iter()
            .find(|t| t.label == "亜")
            .expect("亜 is indexed");
        assert_eq!(first.start_pos, 100, "the earlier entry keeps the label");
    }
}

#[cfg(test)]
mod cyrillic_alias_tests {
    use super::*;

    fn entry(headword: &str, inflections: &[&str]) -> DictionaryEntry {
        DictionaryEntry {
            headword: headword.to_string(),
            aliases: Vec::new(),
            inflections: inflections.iter().map(|s| s.to_string()).collect(),
            html_content: String::new(),
        }
    }

    fn terms(entries: &[DictionaryEntry], strict_accents: bool) -> Vec<LookupTerm> {
        let positions: Vec<(usize, usize)> = entries.iter().map(|_| (0, 0)).collect();
        let (terms, _) =
            build_lookup_terms(entries, &positions, b"", false, "ru", strict_accents, false);
        terms
    }

    fn labels(terms: &[LookupTerm]) -> Vec<&str> {
        terms.iter().map(|t| t.label.as_str()).collect()
    }

    #[test]
    fn stressed_form_gets_bare_alias() {
        // Issue #17: a source that ships only the stressed spelling must
        // still resolve the bare spelling books without stress marks use.
        // The alias points at the same entry (source_ordinal).
        let e = [entry("пробормота́ть", &["пробормота́в"])];
        let t = terms(&e, false);
        let l = labels(&t);
        for form in ["пробормота́ть", "пробормотать", "пробормота́в", "пробормотав"]
        {
            assert!(l.contains(&form), "missing lookup form {form:?}");
        }
        for term in &t {
            assert_eq!(term.source_ordinal, 0);
        }
    }

    #[test]
    fn all_caps_abbreviation_gets_lowercase_alias() {
        // The reader-dict/monolingual#2623 workaround, now built in: an
        // uppercase-only entry needs a lowercase label to be found.
        let e = [entry("ФСБ", &[])];
        let l: Vec<String> = terms(&e, false).into_iter().map(|t| t.label).collect();
        assert!(l.contains(&"фсб".to_string()), "missing lowercase alias");
    }

    #[test]
    fn existing_forms_dedupe_and_plain_forms_add_nothing() {
        // A source that already ships both spellings must not get duplicate
        // labels, and an already-bare lowercase form gets no alias at all
        // (ё is a real letter, not a stress mark).
        let e = [entry("мир", &[]), entry("МИР", &[]), entry("берёза", &[])];
        let t = terms(&e, false);
        let mut l = labels(&t);
        assert_eq!(t.len(), 3, "unexpected labels: {l:?}");
        l.sort_unstable();
        l.dedup();
        assert_eq!(l.len(), 3);
    }

    #[test]
    fn strict_accents_keeps_only_the_russian_lowercase_alias() {
        // The Paperwhite 4 lowercases a word looked up in a Russian
        // dictionary, so ФСБ needs фсб even under --strict-accents; the
        // stress-stripped spelling is still left out.
        let e = [
            entry("ФСБ", &[]),
            entry("пробормота́в", &[]),
            entry("Москва́", &[]),
        ];
        let mut l: Vec<String> = terms(&e, true).into_iter().map(|t| t.label).collect();
        l.sort_unstable();
        assert_eq!(l, ["Москва́", "ФСБ", "москва́", "пробормота́в", "фсб"]);
        // Ukrainian is looked up as typed: no alias at all.
        let positions = vec![(0, 0); 2];
        let e = [entry("ЄС", &[]), entry("Київ", &[])];
        let (t, _) = build_lookup_terms(&e, &positions, b"", false, "uk", true, false);
        assert_eq!(t.len(), 2);
    }

    #[test]
    fn russian_lowercase_alias_lowers_sigma_like_the_kindle() {
        // A Russian dictionary's lowercase alias must be the word the
        // Paperwhite 4 and 5 search for: ΑΣ1Α as ασ1α and ΑΣ:Α as ας:α, not
        // Unicode's ας1α and ασ:α, which no tapped word reaches.
        for strict in [false, true] {
            let e = [
                entry("ΑΣ1Α", &[]),
                entry("ΑΣ:Α", &[]),
                entry("дом", &[]),
                entry("кот", &[]),
            ];
            let t = terms(&e, strict);
            let l = labels(&t);
            assert!(l.contains(&"ασ1α") && l.contains(&"ας:α"), "{l:?}");
            assert!(!l.contains(&"ας1α") && !l.contains(&"ασ:α"), "{l:?}");
        }
    }

    #[test]
    fn latin_dictionaries_are_untouched() {
        // The pass is gated on a Cyrillic headword majority; Latin keeps its
        // exact-accent path with no generated aliases.
        let e = [entry("café", &[]), entry("NASA", &[])];
        assert_eq!(terms(&e, false).len(), 2);
    }
}

/// Build record 0: PalmDOC header + MOBI header + EXTH header + full name.
///
/// `override_version`: if Some, overrides the MOBI version/min_version
/// (e.g., Some(6) for KF7 in dual-format mode).
/// `kf8_boundary_record`: if Some, adds EXTH 121 pointing to KF8 Record 0.
/// `hd_geometry`: if Some, adds EXTH 536 with HD image geometry (format: "WxH:start-end|").
#[allow(clippy::too_many_arguments)]
fn build_record0(
    opf: &OPFData,
    text_length: usize,
    text_record_count: usize,
    first_non_book_record: usize,
    orth_index_record: usize,
    infl_index_record: usize,
    names_index_record: usize,
    _total_records: usize,
    flis_record: usize,
    fcis_record: usize,
    no_compress: bool,
    headword_chars: &HashSet<u32>,
    is_dictionary: bool,
    first_image_record: usize,
    cover_offset: Option<u32>,
    thumb_offset: Option<u32>,
    kf8_thumb_uri: Option<&str>,
    fixed_layout: Option<&exth::FixedLayoutMeta>,
    override_version: Option<u32>,
    kf8_boundary_record: Option<u32>,
    srcs_record: Option<usize>,
    hd_geometry: Option<&str>,
    creator_tag: bool,
    doc_type: Option<&str>,
    resource_count: u32,
    // `(first model record, model record count)` when the text is huffdic
    // compressed; the count covers the HUFF record and its CDICs.
    huffdic: Option<(usize, usize)>,
    // The DATP record, when there is one (huffdic text only).
    datp: Option<usize>,
    // KF7 NCX primary index for dictionaries with a logical TOC.
    primary_index_record: Option<usize>,
) -> Vec<u8> {
    let default_name = if is_dictionary { "Dictionary" } else { "Book" };
    let full_name = if opf.title.is_empty() {
        default_name
    } else {
        &opf.title
    };
    let full_name_bytes = full_name.as_bytes();

    // PalmDOC header (16 bytes)
    let compression_type: u16 = if huffdic.is_some() {
        crate::huffcdic::COMPRESSION_HUFFDIC
    } else if no_compress {
        1
    } else {
        2
    };
    // Declare the chunk size the splitter actually used. `compute_chunk_size`
    // scales past 4096 once the text would otherwise need more than 65000
    // records, and it is the same function `compress_text` /
    // `split_text_uncompressed` chunk with, so this always agrees with the
    // bytes on disk.
    //
    // The old code recomputed a size from the record count instead, guarded on
    // `count > 65000`. That guard is unreachable: the scaling exists precisely
    // to hold the count at or under 65000, so it never fired and the header
    // always claimed 4096. A 300 MB dictionary therefore shipped 8192-byte
    // records described as 4096, and firmware routes popup lookups by
    // `byte_offset / record_size`, so everything past the first record
    // resolved to the wrong entry (issue #32).
    let record_size = compute_chunk_size(text_length);
    let text_rec_count = if text_record_count > 65535 {
        eprintln!(
            "Warning: {} text records exceeds the 65535 the PalmDOC header can \
             count; the file will be truncated on device",
            text_record_count
        );
        65535
    } else {
        text_record_count
    };

    let mut palmdoc = Vec::with_capacity(16);
    palmdoc.extend_from_slice(&compression_type.to_be_bytes());
    palmdoc.extend_from_slice(&0u16.to_be_bytes());
    palmdoc.extend_from_slice(&(text_length as u32).to_be_bytes());
    palmdoc.extend_from_slice(&(text_rec_count as u16).to_be_bytes());
    palmdoc.extend_from_slice(&(record_size as u16).to_be_bytes());
    palmdoc.extend_from_slice(&0u16.to_be_bytes());
    palmdoc.extend_from_slice(&0u16.to_be_bytes());
    assert_eq!(palmdoc.len(), 16);

    // MOBI header
    let mut mobi = vec![0u8; MOBI_HEADER_LENGTH];
    put_bytes(&mut mobi, 0, b"MOBI");
    put32(&mut mobi, 4, MOBI_HEADER_LENGTH as u32);
    // MOBI type: 2 = MOBI book, but kindlegen uses 2 for both books and dicts
    put32(&mut mobi, 8, 2);
    put32(&mut mobi, 12, 65001); // UTF-8

    // Unique ID from title hash
    let uid_hash = md5_simple(full_name.as_bytes());
    let unique_id = u32::from_be_bytes([uid_hash[0], uid_hash[1], uid_hash[2], uid_hash[3]]);
    put32(&mut mobi, 16, unique_id);

    let version = override_version.unwrap_or(7);
    put32(&mut mobi, 20, version); // file version
    put32(&mut mobi, 24, orth_index_record as u32);
    put32(&mut mobi, 28, infl_index_record as u32); // inflection index
    // The index-names index, whose single entry spells the OPF's
    // DefaultLookupIndex. This is the only way a device learns which of the
    // file's indices the default lookup uses, and kindling never set it.
    put32(&mut mobi, 32, names_index_record as u32);
    put32(&mut mobi, 36, 0xFFFFFFFF); // index keys
    for off in (40..64).step_by(4) {
        put32(&mut mobi, off, 0xFFFFFFFF); // extra indices
    }
    put32(&mut mobi, 64, first_non_book_record as u32);

    put32(&mut mobi, 76, mobi_locale_code(&opf.language));
    // kindlegen writes the book's dc:Language into the output-language slot
    // when the OPF omits <DictionaryOutLanguage>, so a source-only dictionary
    // still names a target language. This is the same fallback EXTH 532 uses.
    // Evidence: a dictionary with dc:Language=ja, DictionaryInLanguage=fr and
    // no <DictionaryOutLanguage> gets dict_out=0x11 (ja), not 0x0C (fr).
    let dict_out_lang = if opf.dict_out_language.is_empty() {
        opf.language.as_str()
    } else {
        opf.dict_out_language.as_str()
    };
    // Both dictionary language slots stay zero unless the OPF names an input
    // language. An OPF with only <DictionaryOutLanguage> is still built as a
    // dictionary (EXTH 532 is written), but kindlegen stores 0 in both header
    // words rather than the out-language code (probe `only_out`:
    // dc:Language=ja, out=de -> dict_in=0, dict_out=0, EXTH 532="de").
    let (dict_in_code, dict_out_code) = if is_dictionary && opf.dict_in_language.is_empty() {
        (0, 0)
    } else {
        (
            mobi_locale_code(&opf.dict_in_language),
            mobi_locale_code(dict_out_lang),
        )
    };
    put32(&mut mobi, 80, dict_in_code);
    put32(&mut mobi, 84, dict_out_code);
    put32(&mut mobi, 88, version); // min version = same as file version
    put32(&mut mobi, 92, first_image_record as u32); // first image record
    // Where the huffdic model lives, when the text is compressed with one.
    // Both are record numbers relative to this section's record 0.
    let (huff_record, huff_count) = huffdic.unwrap_or((0, 0));
    put32(&mut mobi, 96, huff_record as u32);
    put32(&mut mobi, 100, huff_count as u32);
    // kindlegen writes the DATP record number and a count of 1 here, and
    // Mobipocket Reader for Windows will not open a huffdic file that leaves
    // them at zero (issue #49).
    if let Some(datp) = datp {
        put32(&mut mobi, 104, datp as u32);
        put32(&mut mobi, 108, 1);
    }

    // EXTH flags / locale marker at offset 112.
    // Dictionaries: 0x50 (bit 6 = EXTH present, bit 4 set) - matches Kindle Previewer output.
    // KCC uses 0x850 for KF7 books/comics. 0x4850 was a Kindle Previewer
    // artifact that may cause rejection on real Kindle hardware.
    // kindlegen writes 0xD0 here for a dictionary, and our dictionaries have
    // all along written 0x50, which differs exactly in the 0x80 bit. The
    // device will not recognise a file as a dictionary carrying the lower
    // value, on the assumption that it is a book without a long-file-name
    // record (see the comparison to kindlegen that pinned this down).
    if is_dictionary {
        put32(&mut mobi, 112, 0xD0);
    } else {
        put32(&mut mobi, 112, 0x850);
    }

    put32(&mut mobi, 148, 0xFFFFFFFF); // DRM flags
    put32(&mut mobi, 152, 0xFFFFFFFF);

    // FDST flow count composite (KF7 only): high word = 1 (flow count),
    // low word = index of last content record before FLIS/FCIS.
    // KCC/kindlegen uses (flis_record - 1), NOT total_records.
    put32(&mut mobi, 176, (1u32 << 16) | ((flis_record - 1) as u32));
    put32(&mut mobi, 180, 1);

    // FLIS/FCIS pointers (kindlegen puts FCIS at 184, FLIS at 192)
    put32(&mut mobi, 184, fcis_record as u32);
    put32(&mut mobi, 188, 1);
    put32(&mut mobi, 192, flis_record as u32);
    put32(&mut mobi, 196, 1);

    // Extra record data flags (multibyte + TBS)
    put32(&mut mobi, 224, 3);

    // NCX and other indices. A dictionary with a logical TOC points this
    // field at its four-tag KF7 NCX index (issue #64).
    put32(&mut mobi, 216, 0xFFFFFFFF);
    put32(&mut mobi, 220, 0xFFFFFFFF);
    put32(
        &mut mobi,
        228,
        primary_index_record.map_or(0xFFFFFFFF, |idx| idx as u32),
    );
    put32(&mut mobi, 232, 0xFFFFFFFF);
    put32(&mut mobi, 236, 0xFFFFFFFF);
    put32(&mut mobi, 240, 0xFFFFFFFF);

    // SRCS record index and count
    // Offset 208/212 is where Kindle Previewer looks for SRCS
    // Offset 244/248 is documented on MobileRead wiki
    // Set both for compatibility
    if let Some(srcs_idx) = srcs_record {
        put32(&mut mobi, 208, srcs_idx as u32);
        put32(&mut mobi, 212, 1);
        put32(&mut mobi, 244, srcs_idx as u32);
        put32(&mut mobi, 248, 1);
    } else {
        put32(&mut mobi, 244, 0xFFFFFFFF);
        put32(&mut mobi, 248, 0xFFFFFFFF);
    }

    put32(&mut mobi, 256, 0xFFFFFFFF);

    // Build EXTH header
    let exth_data = if is_dictionary {
        exth::build_exth(
            full_name,
            &opf.author,
            &opf.date,
            &opf.subjects,
            &opf.language,
            &opf.dict_in_language,
            &opf.dict_out_language,
            &opf.identifier,
            headword_chars,
            creator_tag,
            cover_offset,
            thumb_offset,
            resource_count,
        )
    } else {
        let asin = doc_type.map(|_| exth::book_asin(&opf.dc_identifiers, full_name, &opf.author));
        exth::build_book_exth(
            full_name,
            &opf.author,
            &opf.date,
            &opf.language,
            cover_offset,
            thumb_offset,
            kf8_thumb_uri,
            fixed_layout,
            kf8_boundary_record,
            hd_geometry,
            creator_tag,
            doc_type,
            asin.as_deref(),
            None, // description
            None, // subject
            resource_count,
        )
    };

    // Full name offset
    let full_name_offset = 16 + MOBI_HEADER_LENGTH + exth_data.len();
    put32(&mut mobi, 68, full_name_offset as u32);
    put32(&mut mobi, 72, full_name_bytes.len() as u32);

    // Assemble record 0
    let mut record0 = Vec::new();
    record0.extend_from_slice(&palmdoc);
    record0.extend_from_slice(&mobi);
    record0.extend_from_slice(&exth_data);
    record0.extend_from_slice(full_name_bytes);

    // Pad to 4-byte boundary, then pad to minimum size matching
    // KCC/kindlegen output (~8K). DualMetaFix-style tools need
    // padding space to insert EXTH records without changing record size.
    while record0.len() % 4 != 0 {
        record0.push(0x00);
    }
    const MIN_RECORD0_SIZE: usize = 8892;
    if record0.len() < MIN_RECORD0_SIZE {
        record0.resize(MIN_RECORD0_SIZE, 0x00);
    }

    record0
}

/// Build KF8 Record 0: PalmDOC header + MOBI header (version=8) + EXTH + full name.
///
/// All record indices are KF8-relative (relative to this record as index 0).
/// In KF8-only mode, `srcs_record` points to the SRCS record and `hd_geometry`
/// provides the HD image geometry string. `_total_records` is no longer used
/// (the KF8 MOBI header's fdst_idx at offset 176 is now written unconditionally
/// to the FDST record index, matching the Calibre writer8 layout).
///
/// NOTE: For dual-format .mobi files, the Kindle reads the library title from
/// the KF8 Record 0's full name, not the KF7 Record 0. Both must be set but
/// the KF8 value is what appears in the Kindle library.
// These are the individual header fields the KF8 record 0 layout needs, and
// they are computed at different points of the build, so grouping them would
// not shorten the list.
#[allow(clippy::too_many_arguments)]
fn build_kf8_record0(
    opf: &OPFData,
    text_length: usize,
    text_record_count: usize,
    first_non_book_record: usize,
    fdst_record: usize,
    fdst_flow_count: usize,
    skeleton_indx_record: usize,
    fragment_indx_record: usize,
    ncx_record: usize,
    datp_record: usize,
    flis_record: usize,
    fcis_record: usize,
    no_compress: bool,
    cover_offset: Option<u32>,
    thumb_offset: Option<u32>,
    kf8_thumb_uri: Option<&str>,
    fixed_layout: Option<&exth::FixedLayoutMeta>,
    first_image_record: usize,
    creator_tag: bool,
    srcs_record: Option<usize>,
    hd_geometry: Option<&str>,
    _total_records: usize,
    doc_type: Option<&str>,
    resource_count: u32,
) -> Vec<u8> {
    let full_name = if opf.title.is_empty() {
        "Book"
    } else {
        &opf.title
    };
    let full_name_bytes = full_name.as_bytes();

    // PalmDOC header (16 bytes)
    let compression_type: u16 = if no_compress { 1 } else { 2 };
    // KF8 text is always split at exactly RECORD_SIZE (see compress_text_kf8
    // and split_text_uncompressed_kf8), so that is what the header declares.
    // The old guard here would have scaled it once the count passed 65000,
    // describing records the splitter never produces (issue #32).
    let record_size = RECORD_SIZE;
    let text_rec_count = if text_record_count > 65535 {
        eprintln!(
            "Warning: KF8 section has {} text records, more than the 65535 the \
             PalmDOC header can count; the file will be truncated on device",
            text_record_count
        );
        65535
    } else {
        text_record_count
    };

    let mut palmdoc = Vec::with_capacity(16);
    palmdoc.extend_from_slice(&compression_type.to_be_bytes());
    palmdoc.extend_from_slice(&0u16.to_be_bytes());
    palmdoc.extend_from_slice(&(text_length as u32).to_be_bytes());
    palmdoc.extend_from_slice(&(text_rec_count as u16).to_be_bytes());
    palmdoc.extend_from_slice(&(record_size as u16).to_be_bytes());
    palmdoc.extend_from_slice(&0u16.to_be_bytes());
    palmdoc.extend_from_slice(&0u16.to_be_bytes());
    assert_eq!(palmdoc.len(), 16);

    // MOBI header
    let mut mobi = vec![0u8; MOBI_HEADER_LENGTH];
    put_bytes(&mut mobi, 0, b"MOBI");
    put32(&mut mobi, 4, MOBI_HEADER_LENGTH as u32);
    put32(&mut mobi, 8, 2); // MOBI type = book
    put32(&mut mobi, 12, 65001); // UTF-8

    // Unique ID from title hash
    let uid_hash = md5_simple(full_name.as_bytes());
    let unique_id = u32::from_be_bytes([uid_hash[0], uid_hash[1], uid_hash[2], uid_hash[3]]);
    put32(&mut mobi, 16, unique_id);

    put32(&mut mobi, 20, 8); // file version = 8 (KF8)
    put32(&mut mobi, 24, fragment_indx_record as u32); // orth index = fragment INDX (matches KCC)
    put32(&mut mobi, 28, 0xFFFFFFFF); // inflection index
    put32(&mut mobi, 32, 0xFFFFFFFF); // index names
    put32(&mut mobi, 36, 0xFFFFFFFF); // index keys
    for off in (40..64).step_by(4) {
        put32(&mut mobi, off, 0xFFFFFFFF); // extra indices
    }
    put32(&mut mobi, 64, first_non_book_record as u32);

    put32(&mut mobi, 76, mobi_locale_code(&opf.language));
    put32(&mut mobi, 80, 0); // no dict_in for KF8
    put32(&mut mobi, 84, 0); // no dict_out for KF8
    put32(&mut mobi, 88, 8); // min version = 8
    put32(&mut mobi, 92, first_image_record as u32);
    put32(&mut mobi, 96, 0); // huffman record
    put32(&mut mobi, 100, 0); // huffman count

    put32(&mut mobi, 112, 0x50); // exth_flags (matches KCC KF8 section)

    put32(&mut mobi, 148, 0xFFFFFFFF); // DRM flags
    put32(&mut mobi, 152, 0xFFFFFFFF);

    // KF8 MOBI header layout per Calibre writer8/header.py and verified
    // against Calibre's MetadataHeader reader (palmDOC offset 0 = raw[16]):
    //
    //   160..176 unused / 0
    //   176      fdst_idx          (u32)
    //   180      num_flows         (u32)
    //   184      fcis_record_idx   (u32)
    //   188      fcis_count        (u32, =1)
    //   192      flis_record_idx   (u32)
    //   196      flis_count        (u32, =1)
    //   200..208 unknown6          (zero)
    //   208      srcs_record_idx   (u32)
    //   212      num_srcs_records  (u32)
    //   216..224 unknown7          (zero)
    //   224      extra_data_flags  (u32, bits 0+1 = multibyte + TBS = 3)
    //   228      primary_index_record  (NCX, u32)
    //   232      sect_idx          (fragment INDX, u32)
    //   236      skel_idx          (skeleton INDX, u32)
    //   240      datp_idx          (u32)
    //   244      oth_idx           (u32, 0xFFFFFFFF)
    //
    // Do NOT write fdst to offset 160 — that's a legacy KF7 field the
    // comic-format readers don't use, and calibre reads fdst exclusively
    // from offset 176.

    // FDST record / flow count
    put32(&mut mobi, 176, fdst_record as u32);
    put32(&mut mobi, 180, fdst_flow_count as u32);

    // FCIS/FLIS (KF8-relative)
    put32(&mut mobi, 184, fcis_record as u32);
    put32(&mut mobi, 188, 1);
    put32(&mut mobi, 192, flis_record as u32);
    put32(&mut mobi, 196, 1);

    // SRCS record index / count at 208/212
    if let Some(srcs_idx) = srcs_record {
        put32(&mut mobi, 208, srcs_idx as u32);
        put32(&mut mobi, 212, 1);
    } else {
        put32(&mut mobi, 208, 0xFFFFFFFF);
        put32(&mut mobi, 212, 0);
    }
    // Unknown fields at 216/220: 0xFFFFFFFF (matches KCC/kindlegen)
    put32(&mut mobi, 216, 0xFFFFFFFF);
    put32(&mut mobi, 220, 0xFFFFFFFF);

    // Extra record data flags: multibyte + TBS (matches KCC/kindlegen).
    // TBS data is appended to each KF8 text record by append_kf8_tbs().
    put32(&mut mobi, 224, 3);

    // NCX (primary index record)
    put32(&mut mobi, 228, ncx_record as u32);

    // Fragment / Skeleton / DATP / other INDX records (KF8-relative)
    put32(&mut mobi, 232, fragment_indx_record as u32);
    put32(&mut mobi, 236, skeleton_indx_record as u32);
    put32(&mut mobi, 240, datp_record as u32);
    put32(&mut mobi, 244, 0xFFFFFFFF);
    // Offsets 248-256: match KCC (248=0xFFFFFFFF, 252=0x00000000, 256=0xFFFFFFFF)
    put32(&mut mobi, 248, 0xFFFFFFFF);
    put32(&mut mobi, 252, 0x00000000);
    put32(&mut mobi, 256, 0xFFFFFFFF);

    // Build EXTH header
    // In KF8-only mode, include HD geometry (EXTH 536) if present.
    // Never include EXTH 121 (KF8 boundary) since there's no KF7 section.
    let asin = doc_type.map(|_| exth::book_asin(&opf.dc_identifiers, full_name, &opf.author));
    let exth_data = exth::build_book_exth(
        full_name,
        &opf.author,
        &opf.date,
        &opf.language,
        cover_offset,
        thumb_offset,
        kf8_thumb_uri,
        fixed_layout,
        None, // no KF8 boundary in KF8 header itself
        hd_geometry,
        creator_tag,
        doc_type,
        asin.as_deref(),
        None, // description
        None, // subject
        resource_count,
    );

    // Full name offset
    let full_name_offset = 16 + MOBI_HEADER_LENGTH + exth_data.len();
    put32(&mut mobi, 68, full_name_offset as u32);
    put32(&mut mobi, 72, full_name_bytes.len() as u32);

    // Assemble KF8 record 0
    let mut record0 = Vec::new();
    record0.extend_from_slice(&palmdoc);
    record0.extend_from_slice(&mobi);
    record0.extend_from_slice(&exth_data);
    record0.extend_from_slice(full_name_bytes);

    // Pad to match KCC/kindlegen Record 0 size
    while record0.len() % 4 != 0 {
        record0.push(0x00);
    }
    const MIN_RECORD0_SIZE: usize = 8892;
    if record0.len() < MIN_RECORD0_SIZE {
        record0.resize(MIN_RECORD0_SIZE, 0x00);
    }

    record0
}

/// Build the FLIS record.
fn build_flis() -> Vec<u8> {
    let mut flis = Vec::with_capacity(36);
    flis.extend_from_slice(b"FLIS");
    flis.extend_from_slice(&8u32.to_be_bytes());
    flis.extend_from_slice(&65u16.to_be_bytes());
    flis.extend_from_slice(&0u16.to_be_bytes());
    flis.extend_from_slice(&0u32.to_be_bytes());
    flis.extend_from_slice(&0xFFFFFFFFu32.to_be_bytes());
    flis.extend_from_slice(&1u16.to_be_bytes());
    flis.extend_from_slice(&3u16.to_be_bytes());
    flis.extend_from_slice(&3u32.to_be_bytes());
    flis.extend_from_slice(&1u32.to_be_bytes());
    flis.extend_from_slice(&0xFFFFFFFFu32.to_be_bytes());
    flis
}

/// Build the FCIS record.
fn build_fcis(text_length: usize, flow_count: usize) -> Vec<u8> {
    // FCIS entry count should match FDST flow count.
    // KCC/kindlegen uses entry_count=2 for dual-flow (HTML+CSS) files,
    // with an extra 8-byte block per additional flow.
    let entry_count = flow_count.max(1);
    let mut fcis = Vec::with_capacity(44 + (entry_count - 1) * 8);
    fcis.extend_from_slice(b"FCIS");
    fcis.extend_from_slice(&20u32.to_be_bytes());
    fcis.extend_from_slice(&16u32.to_be_bytes());
    fcis.extend_from_slice(&(entry_count as u32).to_be_bytes());
    fcis.extend_from_slice(&0u32.to_be_bytes());
    fcis.extend_from_slice(&(text_length as u32).to_be_bytes());
    fcis.extend_from_slice(&0u32.to_be_bytes());
    // Per-flow block: KCC uses 0x28 for 2-flow, 0x20 for 1-flow
    let block_size: u32 = if entry_count > 1 { 0x28 } else { 0x20 };
    fcis.extend_from_slice(&block_size.to_be_bytes());
    for _ in 1..entry_count {
        fcis.extend_from_slice(&0u32.to_be_bytes());
        fcis.extend_from_slice(&block_size.to_be_bytes());
    }
    fcis.extend_from_slice(&8u32.to_be_bytes());
    fcis.extend_from_slice(&1u16.to_be_bytes());
    fcis.extend_from_slice(&1u16.to_be_bytes());
    fcis.extend_from_slice(&0u32.to_be_bytes());
    fcis
}

/// Build a CMET (compilation metadata) record.
///
/// This is a simple ASCII string identifying the tool that built the MOBI.
/// Kindle ignores it, but some analysis tools look for it.
fn build_cmet() -> Vec<u8> {
    let version = env!("CARGO_PKG_VERSION");
    format!("kindling {}", version).into_bytes()
}

/// Build the EOF marker record.
fn build_eof() -> Vec<u8> {
    vec![0xE9, 0x8E, 0x0D, 0x0A]
}

/// The most records a PalmDB header can address.
///
/// The record count at offset 76 is 16 bits wide, so 65535 is the last value
/// it can hold. This is a hard limit of the container, not of any Kindle.
const PALMDB_MAX_RECORDS: usize = 65535;

/// Fixed ASCII spellings for the characters that have one but are not a single
/// letter [`crate::ordt::latin_base_letter`] folds.
///
/// The first group is the letters the device's fold table deliberately leaves
/// out, spelled as the Kindle reads them: its search treats `ß` as "ss" and
/// `æ`/`œ` as "ae"/"oe" (see [`crate::ordt::expansion_of`]), and kindlegen
/// stores `ĳ` as "ij". kindlegen's own name writer leaves the first three as
/// raw Windows-1252 bytes, which is the opposite of what the name field needs.
fn fixed_ascii_spelling(c: char) -> Option<&'static str> {
    Some(match c {
        'ß' => "ss",
        'ẞ' => "SS",
        'æ' => "ae",
        'Æ' => "AE",
        'œ' => "oe",
        'Œ' => "OE",
        'ĳ' => "ij",
        'Ĳ' => "IJ",
        // The typographic punctuation a title carries, as the ASCII it stands
        // for: the dash family, the single and double quotation marks, and the
        // ellipsis. kindlegen turns each of these into a letter from its code
        // point (`–` becomes `V`, `’` becomes `B`), which is a placeholder
        // falling out of its conversion, not a transliteration.
        '\u{2010}'..='\u{2015}' | '\u{2212}' | '\u{FE58}' | '\u{FE63}' | '\u{FF0D}' => "-",
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{2032}' | '\u{FF07}' => "'",
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{2033}' | '\u{FF02}' => "\"",
        '\u{2026}' => "...",
        // Separators that are not the hyphen: a word break in a title, and the
        // hyphen is the ASCII stand-in that keeps the words apart. kindlegen
        // drops the middle dot (so `Wort·Bedeutung` becomes `WortBedeutung`)
        // and answers the bullet family with a placeholder letter, so this is a
        // reading of the character rather than a copy of kindlegen's output.
        '\u{00B7}' | '\u{2022}' | '\u{2027}' | '\u{2219}' => "-",
        // Spaces other than U+0020, which the whitespace collapse turns into
        // the name's separator. The soft hyphen is invisible, so it leaves
        // nothing behind rather than a hyphen nobody typed.
        '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => " ",
        '\u{00AD}' => "",
        // Latin ligatures, which are the same letters written as one.
        '\u{FB00}' => "ff",
        '\u{FB01}' => "fi",
        '\u{FB02}' => "fl",
        '\u{FB03}' => "ffi",
        '\u{FB04}' => "ffl",
        '\u{FB05}' => "ft",
        '\u{FB06}' => "st",
        _ => return None,
    })
}

/// Append the ASCII spelling of one title character to `out`, or nothing when
/// the character has none.
///
/// The PalmDB name field is a filename token, not a label: Kindle's FSCK
/// indexer keys the index entry it caches per file off this name, which is why
/// the name is stripped of filesystem-unsafe characters below. Every name
/// kindlegen 2.9 writes is ASCII, so a name is kept ASCII here too.
///
/// kindlegen's own conversion has two usable rules and one that is noise. A
/// Latin letter with a diacritic folds to its base letter, case kept, and that
/// is exactly the fold the devices use ([`crate::ordt::latin_base_letter`],
/// which the drift test pins to kindlegen's own SPL1 spelling table), so `é`
/// becomes `e`, `Å` becomes `A` and `ø` becomes `o`. The typographic characters
/// a title carries are spelled by [`fixed_ascii_spelling`], and `ß`, `æ` and
/// `œ` with it. Everything else becomes one letter from its code point (`'A'`
/// plus the code point modulo 26): a Japanese title comes out of kindlegen as
/// `HWW_CE` for `日本語 辞典`, a Cyrillic one as `DZXXQOP_SURQUIHP_RRUIGWI`.
/// That is a placeholder, so this drops what has no ASCII spelling of its own
/// instead - a script outside Latin, a Latin letter the device's fold table
/// leaves out (Vietnamese `ạ`, Romanian `ș`), or a symbol with no ASCII
/// equivalent. A title that leaves nothing at all is handled by the caller.
fn push_ascii_spelling(out: &mut String, c: char) {
    if c.is_ascii() {
        out.push(c);
        return;
    }
    if let Some(spelling) = fixed_ascii_spelling(c) {
        out.push_str(spelling);
        return;
    }
    // The fullwidth forms U+FF01 to U+FF5E are the ASCII characters shifted up
    // by 0xFEE0, so the fullwidth letters a Japanese source uses in a title are
    // the same letters.
    if ('\u{FF01}'..='\u{FF5E}').contains(&c) {
        if let Some(ascii) = char::from_u32(c as u32 - 0xFEE0) {
            out.push(ascii);
        }
        return;
    }
    if (c as u32) <= u16::MAX as u32 {
        if let Some(base) = crate::ordt::latin_base_letter(c as u16) {
            let base = char::from(base);
            out.push(if c.is_uppercase() {
                base.to_ascii_uppercase()
            } else {
                base
            });
        }
    }
}

/// The title as the PalmDB database name spells it: ASCII only, the same
/// letters and words with the accents and typography folded away.
fn ascii_name(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    for c in title.chars() {
        push_ascii_spelling(&mut out, c);
    }
    out
}

#[cfg(test)]
mod palmdb_name_tests {
    use super::*;

    /// The name field is a filename token in the device's single-byte world, so
    /// a title is transliterated to ASCII: a Latin accent folds to its base
    /// letter, the letters the fold table leaves out are spelled as the Kindle
    /// reads them, and the typographic characters become the ASCII punctuation
    /// they stand for.
    #[test]
    fn transliterates_the_ascii_spelling_of_a_title() {
        assert_eq!(
            ascii_name("Wadoku – Japanisch-Deutsches Wörterbuch für Kindle"),
            "Wadoku - Japanisch-Deutsches Worterbuch fur Kindle"
        );
        assert_eq!(
            ascii_name("Fußball Ærø Œuvre ĳsland"),
            "Fussball AEro OEuvre ijsland"
        );
        assert_eq!(ascii_name("Ärø Øst Ångström"), "Aro Ost Angstrom");
        assert_eq!(ascii_name("L’homme “quoted”…"), "L'homme \"quoted\"...");
        assert_eq!(ascii_name("ﬁﬂﬀ"), "fiflff");
        assert_eq!(ascii_name("ＡＢＣ１２３"), "ABC123");
        assert_eq!(ascii_name("Fußball\u{00A0}Test"), "Fussball Test");
    }

    /// A name longer than 27 characters is elided the way kindlegen elides it:
    /// the first 12 characters, a hyphen, and the last 14. Every literal here
    /// is a string kindlegen 2.9 wrote for the same title, from a length sweep
    /// over single words, multi-word titles and accented titles.
    #[test]
    fn elides_a_long_name_like_kindlegen() {
        // kindlegen's own name for this title: it is on the committed
        // tests/fixtures/langs/en/en-kindlegen.mobi. 32 characters of name
        // become the first 12, a hyphen, and the last 14.
        assert_eq!(
            palmdb_name("Kindling English Test Dictionary"),
            "Kindling_Eng-est_Dictionary"
        );

        // The boundary, as measured: 27 characters pass through untouched, 28
        // elide to 27.
        let twenty_seven = format!("{}{}", "A".repeat(11), "B".repeat(16));
        assert_eq!(palmdb_name(&twenty_seven), twenty_seven);
        let twenty_eight = format!("{}{}", "A".repeat(11), "B".repeat(17));
        assert_eq!(palmdb_name(&twenty_eight), "AAAAAAAAAAAB-BBBBBBBBBBBBBB");

        // The count is of the converted name, not the title: a title that
        // converts to 27 name characters keeps all of them even though the
        // title itself is longer, since the script in it spells nothing.
        let mixed = format!("{}ABCDEFGHIJKLMNOPQRST", "\u{65e5}".repeat(20));
        assert_eq!(palmdb_name(&mixed), "ABCDEFGHIJKLMNOPQRST");

        // A long title keeps its last word. The real Wadoku title, against
        // kindlegen's `Wadoku_V_Jap-uch_fur_Kindle` for it: the same elision,
        // with a hyphen where kindlegen writes its placeholder `V` for the en
        // dash.
        assert_eq!(
            palmdb_name("Wadoku – Japanisch-Deutsches Wörterbuch für Kindle"),
            "Wadoku_-_Jap-uch_fur_Kindle"
        );
    }

    /// Greek, Cyrillic and CJK have no ASCII spelling here, and kindlegen's own
    /// answer is a placeholder letter from each code point (`日本語 辞典` comes
    /// out of it as `HWW_CE`), so they are dropped instead and the caller is
    /// left with an empty name to fall back from.
    #[test]
    fn drops_what_has_no_ascii_spelling() {
        assert_eq!(ascii_name("Λεξικό"), "");
        // The space between two dropped words is ASCII, so it survives: the
        // fallback is keyed on there being no alphanumeric left, not on the
        // name being empty.
        assert_eq!(ascii_name("Толковый словарь"), " ");
        assert_eq!(ascii_name("日本語 辞典"), " ");
        // A mixed title keeps the part that has an ASCII spelling; the runs of
        // space the dropped words leave behind are collapsed by the name
        // writer, which strips and joins on whitespace.
        assert_eq!(ascii_name("日本語 辞典 Japanese"), "  Japanese");
    }
}

/// A closed set of characters the PalmDB name may not contain, because
/// Kindle's FSCK indexer treats the name as a filename candidate and will
/// either rename or refuse to index a file whose name holds one. Brackets and
/// parentheses are stripped because they were historically problematic.
const PALMDB_NAME_STRIP_CHARS: &[char] = &[
    '(', ')', '[', ']', ':', '/', '\\', '*', '?', '"', '<', '>', '|',
];

/// The longest name kindlegen writes, and so the longest one this writes.
///
/// Measured against kindlegen 2.9 (the binary in this repository's root): a
/// converted name of 27 characters passes through untouched, and one of 28 is
/// elided (see [`PALMDB_NAME_HEAD`]). The count is of the converted name, not
/// the title: a 30-character title whose conversion drops three characters to
/// 27 name characters comes through whole, while a 31-character title that
/// converts to 28 is elided. The field itself holds 31 bytes plus a null, so a
/// name of this length is comfortably inside it.
const PALMDB_NAME_MAX: usize = 27;

/// What a name longer than [`PALMDB_NAME_MAX`] keeps: this many characters
/// from the front, a hyphen, and [`PALMDB_NAME_TAIL`] from the back.
///
/// kindlegen's elision is character-based, not word-based - it splits wherever
/// the twelfth character falls, mid-word included - and the hyphen both marks
/// the cut and keeps the survivors apart, which is why its names read like
/// `Kindling_Eng-est_Dictionary`. Every length from 28 characters up collapses
/// to 12 + 1 + 14 = 27.
const PALMDB_NAME_HEAD: usize = 12;

/// See [`PALMDB_NAME_HEAD`]. 27 - 12 - 1, and the last word of a long title
/// survives in this window.
const PALMDB_NAME_TAIL: usize = 14;

/// The name string the PalmDB header carries for a title.
///
/// The title is transliterated to ASCII first (see [`ascii_name`]): the name is
/// a filename token in the device's single-byte world, and a name with UTF-8
/// bytes in it is one the indexer may rename or refuse. The ASCII name is then
/// stripped of [`PALMDB_NAME_STRIP_CHARS`], with runs of whitespace collapsed to
/// a single underscore so that a title like `Star Wars: Darth Vader` does not
/// leave a double underscore behind. The result is elided the way kindlegen
/// elides it (see [`PALMDB_NAME_HEAD`]), so a long title keeps both its opening
/// words and its last one instead of losing everything after the first 28
/// characters.
fn palmdb_name(title: &str) -> String {
    let mut name = ascii_name(title);
    for ch in PALMDB_NAME_STRIP_CHARS {
        name = name.replace(*ch, "");
    }
    name = name.split_whitespace().collect::<Vec<_>>().join("_");
    // A title with no ASCII spelling of its own leaves nothing here: a Greek,
    // Cyrillic or CJK one, or a title that was nothing but stripped
    // punctuation. A name of nothing is no name at all for the indexer to key
    // on, so fall back to the title the rest of the build uses for a source
    // that carries none.
    if !name.chars().any(|c| c.is_ascii_alphanumeric()) {
        return "Dictionary".to_string();
    }
    if name.len() > PALMDB_NAME_MAX {
        // The name is ASCII by construction ([`ascii_name`] writes nothing
        // else), so these are character offsets as well as byte offsets, and
        // the two windows cannot overlap: 12 + 14 < 28 <= len.
        let tail = name.len() - PALMDB_NAME_TAIL;
        return format!("{}-{}", &name[..PALMDB_NAME_HEAD], &name[tail..]);
    }
    name
}

/// Build the complete PalmDB file from a list of records.
///
/// Refuses rather than wraps above [`PALMDB_MAX_RECORDS`] (issue #47). The
/// count is written with `as u16`, so one record past the limit used to make
/// the header say `total mod 65536`: 65536 records reported 0, and 69739
/// reported 4203. Every record offset stayed correct, so the file looked
/// well-formed and the reader simply could not see most of it, computing the
/// last visible record's length as everything to the end of the file. That is
/// the "Unable to Open Item" this produces on device.
///
/// This is the only place the count is written and every writer funnels
/// through it, and the call comes before the file is written, so a book that
/// crosses the limit leaves nothing on disk to mistake for a good build.
fn build_palmdb(title: &str, records: &[Vec<u8>]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let num_records = records.len();
    if num_records > PALMDB_MAX_RECORDS {
        return Err(format!(
            "{num_records} records exceeds the {PALMDB_MAX_RECORDS} a PalmDB header can \
             address. Text, images and index records all count toward it. The Kindle file \
             format cannot hold this in one file, so split the source into several books. \
             Note that --legacy-mobi stores the text twice and roughly halves what fits."
        )
        .into());
    }
    let header_size = 78 + num_records * 8 + 2;

    // Calculate record offsets
    let mut offsets = Vec::with_capacity(num_records);
    let mut current_offset = header_size;
    for rec in records {
        offsets.push(current_offset);
        current_offset += rec.len();
    }

    let palmdb_name = palmdb_name(title);

    let mut name_bytes = [0u8; 32];
    let name_raw = palmdb_name.as_bytes();
    let copy_len = name_raw.len().min(31);
    name_bytes[..copy_len].copy_from_slice(&name_raw[..copy_len]);

    let now = palm_timestamp();

    // Build PalmDB header (78 bytes)
    let mut header = vec![0u8; 78];
    header[0..32].copy_from_slice(&name_bytes);
    put16(&mut header, 32, 0); // attributes
    put16(&mut header, 34, 0); // version
    put32(&mut header, 36, now);
    put32(&mut header, 40, now);
    put32(&mut header, 44, 0); // backup date
    put32(&mut header, 48, 0); // modification number
    put32(&mut header, 52, 0); // app info offset
    put32(&mut header, 56, 0); // sort info offset
    header[60..64].copy_from_slice(b"BOOK");
    header[64..68].copy_from_slice(b"MOBI");
    put32(&mut header, 68, ((num_records - 1) * 2 + 1) as u32); // unique ID seed
    put32(&mut header, 72, 0); // next record list ID
    put16(&mut header, 76, num_records as u16);

    // Record list
    let mut record_list = Vec::with_capacity(num_records * 8);
    for (i, &offset) in offsets.iter().enumerate() {
        record_list.extend_from_slice(&(offset as u32).to_be_bytes());
        let uid = (i * 2) as u32;
        let attrs_uid = uid & 0x00FFFFFF;
        record_list.extend_from_slice(&attrs_uid.to_be_bytes());
    }

    // 2 bytes gap padding
    let gap = [0u8; 2];

    // Assemble
    let total_size: usize = header.len()
        + record_list.len()
        + gap.len()
        + records.iter().map(|r| r.len()).sum::<usize>();
    let mut output = Vec::with_capacity(total_size);
    output.extend_from_slice(&header);
    output.extend_from_slice(&record_list);
    output.extend_from_slice(&gap);
    for rec in records {
        output.extend_from_slice(rec);
    }

    Ok(output)
}

/// Convert a language code to a MOBI locale code.
/// Map a language tag to a Windows LCID (locale identifier).
/// KCC/kindlegen uses full LCIDs (e.g., 0x0409 for en-US), not just the
/// primary language ID (0x09). Using primary IDs causes Kindle to reject files.
/// MOBI-header Locale / input / output language code, matching kindlegen.
///
/// kindlegen writes the *neutral* (primary) LCID for most languages, e.g.
/// Arabic 0x0001 (not 0x0401 Arabic-Saudi), English 0x0009, Japanese
/// 0x0011. The firmware's per-language query normalization is keyed on this
/// field; a sublanguage-tagged LCID makes it skip normalization, which
/// silently breaks lookups (the Arabic regression in issue #11: water
/// resolved to sky).
///
/// A handful of languages get the full LCID instead, because Windows has no
/// neutral LCID for them and kindlegen passes the country-bearing one
/// through. Masking those left the Wadoku Japanese-German dictionary
/// declaring locale 7 ("no language") instead of 0x0407, in every field at
/// once, and the device had no reason to treat the file as German. The list
/// is measured, not guessed: differential builds of one dictionary against
/// kindlegen 2.9 for 52 language tags, reading the value it wrote back.
const FULL_LCID_LANGUAGES: &[&str] = &["de", "es", "fr", "it", "ko", "lt", "ms", "nb", "pt"];

fn mobi_locale_code(lang: &str) -> u32 {
    let full = locale_code(lang);
    let primary = lang
        .split(['-', '_'])
        .next()
        .unwrap_or(lang)
        .to_ascii_lowercase();
    if FULL_LCID_LANGUAGES.contains(&primary.as_str()) {
        full
    } else {
        full & 0x3FF // neutral primary LCID
    }
}

/// Map an OPF `dc:language` tag to a Windows LCID. Matching is
/// case-insensitive and tolerant of `_`/`-` separators, so `zh-cn`,
/// `zh-CN`, and `ZH_CN` all resolve to Chinese (Simplified) rather than
/// falling through to the en-US default (the bug behind issue #15's
/// `locale = 9` on a `zh-cn` book).
fn locale_code(lang: &str) -> u32 {
    locale_code_opt(lang).unwrap_or(0x0409) // default to en-US
}

/// True when `lang` maps to a known LCID rather than the en-US fallback.
/// Used to warn book builds about language tags the device will treat as
/// English, which degrades font selection for CJK content (issue #18).
pub(crate) fn locale_is_recognized(lang: &str) -> bool {
    locale_code_opt(lang).is_some()
}

fn locale_code_opt(lang: &str) -> Option<u32> {
    let norm = lang.replace('_', "-").to_ascii_lowercase();
    Some(match norm.as_str() {
        "en-gb" => 0x0809,
        "pt-pt" => 0x0816,
        "zh-tw" | "zh-hk" | "zh-hant" => 0x0404,
        _ => match norm.split('-').next().unwrap_or(&norm) {
            "en" => 0x0409,
            "el" => 0x0408,
            "de" => 0x0407,
            "fr" => 0x040C,
            // kindlegen writes 0x040A (Spain). The Modern Sort LCID this table
            // used to hold (0x0C0A) masks down to 10, which is no language at
            // all.
            "es" => 0x040A,
            "it" => 0x0410,
            // kindlegen writes 0x0816 (Portuguese Portugal), not 0x0416
            // (Brazil).
            "pt" => 0x0816,
            "nl" => 0x0413,
            "ru" => 0x0419,
            "ja" => 0x0411,
            "zh" => 0x0804,
            "ko" => 0x0412,
            "ar" => 0x0401,
            "he" => 0x040D,
            "tr" => 0x041F,
            // Greek script. Ancient Greek (grc) has no Windows LCID of its
            // own, so it shares modern Greek's, which is what the firmware
            // needs to fold Greek diacritics instead of treating the text as
            // English (issue #8).
            "grc" => 0x0408,
            // Cyrillic-script languages. Only the primary language id (low 10
            // bits) survives in the MOBI locale field, so any default-sublang
            // LCID per language is fine; these stop Cyrillic dictionaries from
            // defaulting to the English locale.
            "uk" => 0x0422,
            "bg" => 0x0402,
            "be" => 0x0423,
            "mk" => 0x042F,
            "sr" => 0x0C1A,
            "mn" => 0x0450,
            "ky" => 0x0440,
            "kk" => 0x043F,
            "tg" => 0x0428,
            "tt" => 0x0444,
            "ba" => 0x046D,
            // Latin-script languages. The firmware's English folding already
            // handles most Latin diacritics, but the language-correct LCID is
            // the right hint and avoids any English-specific normalization.
            "pl" => 0x0415,
            "cs" => 0x0405,
            "sk" => 0x041B,
            "hu" => 0x040E,
            "ro" => 0x0418,
            "hr" => 0x041A,
            "sl" => 0x0424,
            "fi" => 0x040B,
            "sv" => 0x041D,
            "da" => 0x0406,
            // Bokmål has no neutral LCID, so kindlegen keeps the Norwegian
            // Bokmål (Norway) one, which is the same sublanguage as `no`
            // plus the sort id; `no` itself is the neutral primary id.
            "nb" => 0x7C14,
            "nn" | "no" => 0x0414,
            "is" => 0x040F,
            "ca" => 0x0403,
            "eu" => 0x042D,
            "gl" => 0x0456,
            "et" => 0x0425,
            "lv" => 0x0426,
            "lt" => 0x0427,
            "sq" => 0x041C,
            "af" => 0x0436,
            "cy" => 0x0452,
            "ga" => 0x083C,
            "id" => 0x0421,
            // Hindi. Absent from this table it fell back to the English LCID,
            // and Hindi is one of the languages the device's dictionary
            // lookup library knows by name (see libYJDictionaryLookup).
            "hi" => 0x0439,
            // kindlegen writes 0x083E (Malay Malaysia), not 0x043E.
            "ms" => 0x083E,
            "vi" => 0x042A,
            "sw" => 0x0441,
            "mt" => 0x043A,
            "oc" => 0x0482,
            "mi" => 0x0481,
            "lb" => 0x046E,
            "fo" => 0x0438,
            // Thai, as kindlegen writes it. The Kindle 4 (firmware 4.1.4)
            // picks the dictionary whose language id matches the book's, so
            // it passed over a Thai dictionary written as English when a
            // word was looked up in a Thai book. Esperanto has no Windows
            // language id and kindlegen refuses to build it, so it keeps the
            // English fallback.
            "th" => 0x041E,
            // Arabic-script languages (generated all-literal ORDT, like ar).
            // The neutral primary LCID is what the firmware's per-language
            // query normalization is keyed on (issue #11).
            "fa" => 0x0429,
            "ur" => 0x0420,
            "ps" => 0x0463,
            "ug" => 0x0480,
            "sd" => 0x0859,
            "ckb" => 0x0492,
            _ => return None,
        },
    })
}

/// Get current time as a Palm OS timestamp (seconds since 1904-01-01).
fn palm_timestamp() -> u32 {
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    (unix_secs + 2082844800) as u32
}

/// Simple MD5 hash (reusing the same algorithm from exth).
fn md5_simple(data: &[u8]) -> [u8; 16] {
    // Implement inline to avoid circular dependency
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0x00);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xEFCDAB89;
    let mut c0: u32 = 0x98BADCFE;
    let mut d0: u32 = 0x10325476;

    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    for chunk in msg.chunks(64) {
        let mut m = [0u32; 16];
        for (i, word) in chunk.chunks(4).enumerate() {
            m[i] = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        }

        let mut a = a0;
        let mut b = b0;
        let mut c = c0;
        let mut d = d0;

        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                (a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g])).rotate_left(S[i]),
            );
            a = temp;
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut result = [0u8; 16];
    result[0..4].copy_from_slice(&a0.to_le_bytes());
    result[4..8].copy_from_slice(&b0.to_le_bytes());
    result[8..12].copy_from_slice(&c0.to_le_bytes());
    result[12..16].copy_from_slice(&d0.to_le_bytes());
    result
}

// --- Byte buffer helpers ---

fn put_bytes(buf: &mut [u8], offset: usize, data: &[u8]) {
    buf[offset..offset + data.len()].copy_from_slice(data);
}

fn put16(buf: &mut [u8], offset: usize, value: u16) {
    buf[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
}

fn put32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

/// Find a byte sequence in a slice, returning the start position.
///
/// Uses memchr's SIMD-accelerated two-way substring search (orders of
/// magnitude faster than `windows(n).position()` on large haystacks - the
/// find_entry_positions path scans the full 135MB text blob millions of
/// times on a large dictionary build).
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    memchr::memmem::find(haystack, needle)
}

/// Find a byte sequence starting from a given position.
fn find_bytes_from(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if start >= haystack.len() || needle.is_empty() {
        return None;
    }
    memchr::memmem::find(&haystack[start..], needle).map(|p| p + start)
}

/// Find a byte sequence searching backwards in a slice.
fn rfind_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    memchr::memmem::rfind(haystack, needle)
}

#[cfg(test)]
mod mobi_locale_tests {
    use super::*;

    /// The MOBI-header locale and the INDX header language for 52 language
    /// tags, as kindlegen 2.9 wrote them.
    ///
    /// Measured by differential builds: one dictionary OPF per language,
    /// built by kindlegen, then reading back the locale (rec0 offset 92), the
    /// input language (96) and the orth primary's language (INDX offset 32).
    /// All three agree in every row, which is what
    /// [`mobi_locale_code`] is now the single source for.
    const KINDLEGEN_TABLE: &[(&str, u32)] = &[
        ("af", 54),
        ("ar", 1),
        ("bg", 2),
        ("ca", 3),
        ("cs", 5),
        ("cy", 82),
        ("da", 6),
        ("de", 1031),
        ("el", 8),
        ("en", 9),
        ("es", 1034),
        ("et", 37),
        ("eu", 45),
        ("fa", 41),
        ("fi", 11),
        ("fr", 1036),
        ("ga", 60),
        ("gl", 86),
        ("he", 13),
        ("hi", 57),
        ("hr", 26),
        ("hu", 14),
        ("id", 33),
        ("is", 15),
        ("it", 1040),
        ("ja", 17),
        ("ko", 1042),
        ("lt", 1063),
        ("lv", 38),
        ("mk", 47),
        ("ms", 2110),
        ("mt", 58),
        ("nb", 31764),
        ("nl", 19),
        ("no", 20),
        ("pl", 21),
        ("pt", 2070),
        ("ro", 24),
        ("ru", 25),
        ("sk", 27),
        ("sl", 36),
        ("sq", 28),
        ("sv", 29),
        ("sw", 65),
        ("th", 30),
        ("tr", 31),
        ("ur", 32),
        ("vi", 42),
        ("zh", 4),
    ];

    /// Every language writes the locale kindlegen writes. Masking the LCID
    /// down to a primary-language id was right for most languages and wrong
    /// for German (7 = "no language" instead of 0x0407), which is what left
    /// the Wadoku dictionary unrecognised as German on device.
    #[test]
    fn the_locale_matches_kindlegen_for_every_language_measured() {
        for &(lang, want) in KINDLEGEN_TABLE {
            assert_eq!(
                mobi_locale_code(lang),
                want,
                "{lang}: MOBI locale should be kindlegen's {want} ({want:#05x})"
            );
        }
    }

    /// The three fields are one value. A dictionary that declares 0x0407 in
    /// its MOBI header while its index says 7 has told the firmware two
    /// different stories about which language it is, so the index language
    /// is taken from the same function rather than masked separately.
    #[test]
    fn the_locale_and_the_index_language_are_the_same_value() {
        for &(lang, want) in KINDLEGEN_TABLE {
            assert_eq!(mobi_locale_code(lang), want, "{lang}");
        }
    }

    /// Spanish and Hindi are the two rows where the old masking produced a
    /// value that is not a language at all: 10 for Spanish, because the table
    /// held the Modern Sort LCID 0x0C0A, and 9 (English) for Hindi, which
    /// was missing from the table entirely.
    #[test]
    fn spanish_and_hindi_are_not_mistaken_for_another_language() {
        assert_eq!(locale_code("es"), 0x040A);
        assert_eq!(mobi_locale_code("es"), 1034);
        assert_eq!(locale_code("hi"), 0x0439);
        assert_eq!(mobi_locale_code("hi"), 57);
        assert!(locale_is_recognized("hi"), "Hindi is a known language");
    }

    /// A regional tag resolves through its primary language, so `de-AT` gets
    /// the German LCID rather than falling back to English.
    #[test]
    fn a_regional_tag_resolves_through_its_primary_language() {
        assert_eq!(mobi_locale_code("de-AT"), 1031);
        assert_eq!(mobi_locale_code("de_DE"), 1031);
        assert_eq!(mobi_locale_code("pt-BR"), 2070);
        assert_eq!(mobi_locale_code("en-GB"), 9);
    }

    /// Bokmål is country-bearing where `no` is not, which is the difference
    /// between the two rows above; treating them alike gave Bokmål a neutral
    /// id kindlegen never writes.
    #[test]
    fn bokmal_and_norwegian_are_different_lcids() {
        assert_eq!(mobi_locale_code("nb"), 0x7C14);
        assert_eq!(mobi_locale_code("no"), 20);
        assert_eq!(mobi_locale_code("nn"), 20);
    }
}

#[cfg(test)]
mod record_size_header_tests {
    use super::*;

    /// What the old header guard, `if text_rec_count > 65000`, actually did.
    ///
    /// It is dead for every size where the chunk scaled, because the scaling
    /// exists precisely to hold the record count under 65000. It fires only in
    /// a 4095-byte-wide band just past 65000 * 4096, where the chunk has not
    /// scaled yet but the count has ticked over, and there it computes 4097 for
    /// records that are 4096. So above 65000 * 4096 the header was wrong either
    /// way (issue #32).
    #[test]
    fn the_old_header_guard_was_wrong_above_the_threshold() {
        // Reproduces the formula this commit replaced.
        fn old_declared_size(text_length: usize) -> usize {
            let chunk = compute_chunk_size(text_length);
            let records = text_length.div_ceil(chunk);
            if records > 65000 {
                std::cmp::max(RECORD_SIZE, (text_length / 65000) + 1)
            } else {
                RECORD_SIZE
            }
        }

        const THRESHOLD: usize = 65_000 * RECORD_SIZE;

        // At or below the threshold nothing scales and the old value was right.
        for len in [1_000_000usize, THRESHOLD] {
            assert_eq!(old_declared_size(len), compute_chunk_size(len));
        }

        // The narrow band where the guard does fire, and gets it wrong.
        for len in [THRESHOLD + 1, 65_001 * RECORD_SIZE - 1] {
            assert_eq!(compute_chunk_size(len), RECORD_SIZE);
            assert_eq!(len.div_ceil(RECORD_SIZE), 65_001, "the count ticks over");
            assert_eq!(
                old_declared_size(len),
                4097,
                "declares 4097 for 4096-byte records"
            );
        }

        // Everywhere above that the guard is dead: the count is back under
        // 65000 while the records are 8192 or larger, and the header said 4096.
        for len in [
            65_001 * RECORD_SIZE,
            300_000_000,
            532_480_001,
            1_000_000_000,
        ] {
            let chunk = compute_chunk_size(len);
            assert!(
                chunk > RECORD_SIZE,
                "len {len} should have scaled, got {chunk}"
            );
            assert!(
                len.div_ceil(chunk) <= 65000,
                "the scaling keeps the count under the guard, so it never runs"
            );
            assert_eq!(old_declared_size(len), RECORD_SIZE);
            assert_ne!(
                old_declared_size(len),
                chunk,
                "header claimed {} for {chunk}-byte records",
                RECORD_SIZE
            );
        }
    }

    /// Above the threshold the header must stop saying 4096, because the
    /// records genuinely are not 4096 any more. Firmware divides a byte offset
    /// by this number to pick a record.
    #[test]
    fn declared_record_size_tracks_the_real_chunk_size() {
        assert_eq!(compute_chunk_size(1_000_000), RECORD_SIZE);
        assert_eq!(compute_chunk_size(65_000 * RECORD_SIZE), RECORD_SIZE);
        for len in [300_000_000usize, 532_480_001, 1_000_000_000] {
            let chunk = compute_chunk_size(len);
            assert!(
                chunk > RECORD_SIZE,
                "len {len} must scale past {RECORD_SIZE}, got {chunk}"
            );
            assert!(
                chunk.is_power_of_two(),
                "chunk {chunk} should be a power of two"
            );
        }
    }

    /// Whatever the chunk size, the splitter must actually produce records of
    /// it, so the header value describes the bytes on disk. Records may be a
    /// few bytes short where a chunk boundary lands mid-character.
    #[test]
    fn splitter_records_never_exceed_the_declared_size() {
        // Multi-byte characters so the UTF-8 backoff is exercised.
        let text: Vec<u8> = "aé漢字z".repeat(4000).into_bytes();
        let chunk = compute_chunk_size(text.len());
        let ranges = split_on_utf8_boundaries(&text, chunk);
        assert!(!ranges.is_empty());
        for (start, end) in &ranges {
            assert!(
                end - start <= chunk,
                "a record of {} bytes exceeds the declared {chunk}",
                end - start
            );
        }
        let covered: usize = ranges.iter().map(|(s, e)| e - s).sum();
        assert_eq!(covered, text.len(), "the split must cover the whole text");
    }
}

#[cfg(test)]
mod low_hanging_fixes_tests {
    use super::*;

    /// A headword carrying a non-breaking space is unreachable without an
    /// alias, because the reader's query carries a plain one (issue #36).
    #[test]
    fn exotic_spaces_normalize_to_plain_ones() {
        assert_eq!(normalize_exotic_spaces("A\u{00A0}B"), "A B");
        assert_eq!(normalize_exotic_spaces("A\u{202F}B"), "A B");
        assert_eq!(normalize_exotic_spaces("A\u{2009}B"), "A B");
        assert_eq!(normalize_exotic_spaces("A\u{3000}B"), "A B");
        assert_eq!(normalize_exotic_spaces("plain text"), "plain text");
    }

    /// `kindle:flow:` is a KF8 scheme and the KF7 stream has no flows to
    /// resolve it against (issue #33).
    #[test]
    fn kf8_flow_links_are_dropped_from_kf7() {
        let html = b"<html><head>\n<title>Page 1</title>\n<link href=\"kindle:flow:0001?mime=text/css\" type=\"text/css\" rel=\"stylesheet\"/>\n</head><body>x</body></html>";
        let out = strip_kf8_flow_links(html);
        let out = String::from_utf8(out).unwrap();
        assert!(
            !out.contains("kindle:flow:"),
            "flow link should be gone:\n{out}"
        );
        assert!(
            out.contains("<title>Page 1</title>"),
            "the rest of the head must survive"
        );
    }

    /// Text with no flow link is returned unchanged.
    #[test]
    fn text_without_flow_links_is_untouched() {
        let html = b"<html><head><title>x</title></head><body>y</body></html>";
        assert_eq!(strip_kf8_flow_links(html), html.to_vec());
    }
}

#[cfg(test)]
mod entry_anchor_tests {
    use super::*;

    fn entry(headword: &str, html: &str) -> DictionaryEntry {
        DictionaryEntry {
            headword: headword.to_string(),
            aliases: Vec::new(),
            inflections: Vec::new(),
            html_content: html.to_string(),
        }
    }

    /// Concatenate the stripped bodies the way `build_text_content_by_letter`
    /// does, and return the blob alongside the needles and the true offsets.
    fn assemble(bodies: &[&str]) -> (Vec<u8>, Vec<Box<[u8]>>, Vec<usize>) {
        let mut blob = String::from("<html><head></head><body>");
        let mut truth = Vec::new();
        for body in bodies {
            truth.push(blob.len());
            blob.push_str(body);
        }
        blob.push_str("</body></html>");
        let needles = bodies.iter().map(|b| entry_needle(b)).collect();
        (blob.into_bytes(), needles, truth)
    }

    /// An entry is located by the bytes it contributed, whatever markup it wears.
    ///
    /// Every shape below except the first was stored as `(0, 0)` and popped up
    /// blank, because the old search only accepted a headword wrapped in `<b>`
    /// or `<big>` sitting at the start of the entry (issue #27).
    #[test]
    fn entries_are_located_whatever_markup_they_wear() {
        let bodies = [
            "<b>alpha</b><p>the blessed shape</p><hr/>",
            "<p><b>beta</b></p><p>headword inside a paragraph</p><hr/>",
            "<h1>gamma</h1><p>headword in a heading</p><hr/>",
            "<span>delta</span><p>headword in a span</p><hr/>",
            "<img src=\"x.jpg\"/><p>epsilon</p><hr/>",
            "<p>see the main article</p><hr/>",
        ];
        let headwords = ["alpha", "beta", "gamma", "delta", "epsilon", "zeta"];
        let entries: Vec<_> = headwords
            .iter()
            .zip(bodies.iter())
            .map(|(h, b)| entry(h, b))
            .collect();
        let (blob, needles, truth) = assemble(&bodies);

        let positions = find_entry_positions(&blob, &entries, &needles, &[]).unwrap();
        for (i, (&(start, len), &want)) in positions.iter().zip(truth.iter()).enumerate() {
            assert_eq!(
                start, want,
                "entry {i} ({}) anchored at {start}, should be {want}",
                headwords[i]
            );
            assert!(len > 0, "entry {i} ({}) has an empty span", headwords[i]);
        }
    }

    /// Two entries with byte-identical bodies get two distinct spans.
    ///
    /// The reporter on issue #27 had to inject each title into its own body to
    /// make every blob globally unique; deduping 231 identical bodies took his
    /// on-device lookup failures from 289 to 48.
    #[test]
    fn identical_bodies_get_distinct_spans() {
        let shared = "<p>redirects to the disambiguation page</p><hr/>";
        let bodies = [shared, "<b>between</b><p>a real entry</p><hr/>", shared];
        let entries: Vec<_> = ["1994", "between", "1995"]
            .iter()
            .zip(bodies.iter())
            .map(|(h, b)| entry(h, b))
            .collect();
        let (blob, needles, truth) = assemble(&bodies);

        let positions = find_entry_positions(&blob, &entries, &needles, &[]).unwrap();
        assert_eq!(positions[0].0, truth[0]);
        assert_eq!(positions[2].0, truth[2]);
        assert_ne!(
            positions[0].0, positions[2].0,
            "identical bodies must not collapse onto one offset"
        );
    }

    /// `pad_text_for_chunking` runs first and inserts spaces between a `>` and
    /// the `<` after it, so roughly one entry per PalmDOC record no longer
    /// matches its needle byte for byte.
    #[test]
    fn anchor_survives_record_boundary_padding() {
        let body = "<p><b>padded</b></p><p>definition</p><hr/>";
        let needle = entry_needle(body);
        // Split the way the padder does: after a `>`, before the next `<`.
        let junction = body.find("></p>").unwrap() + 1;
        let padded = format!(
            "<html><body>{}{}{}</body></html>",
            &body[..junction],
            " ".repeat(37),
            &body[junction..]
        );
        let want = "<html><body>".len();

        let found = find_entry_anchor(padded.as_bytes(), &needle, 0);
        assert_eq!(
            found,
            Some(want),
            "a needle straddling a padded junction must still anchor"
        );
    }

    /// A long text node can put the natural boundary inside its closing tag.
    /// The whole tag must move to the next record, and the resulting padding
    /// must not stop that entry from being located.
    #[test]
    fn long_text_padding_moves_a_partial_tag_and_keeps_the_anchor() {
        let body = format!("<b>long</b><p>{}</p><hr/>", "a".repeat(4090));
        let source = format!("<html><body>{body}</body></html>");
        let padded = pad_text_for_chunking(source.as_bytes(), 4096);
        let ranges = split_on_utf8_boundaries(&padded, 4096);
        let issues = crate::html_check::validate_records(&padded, &ranges, 20);
        assert!(
            issues.is_empty(),
            "padding left a record inside a tag: {issues:?}"
        );

        let needle = entry_needle(&body);
        assert_eq!(
            find_entry_anchor(&padded, &needle, 0),
            Some("<html><body>".len())
        );
    }

    #[test]
    fn long_text_padding_does_not_insert_spaces_inside_a_utf8_word() {
        let source = format!("<p>{}</p>", "λέξις μακρά ".repeat(30));
        let padded = pad_text_for_chunking(source.as_bytes(), 64);
        let ranges = split_on_utf8_boundaries(&padded, 64);
        for (start, end) in ranges {
            assert!(
                std::str::from_utf8(&padded[start..end]).is_ok(),
                "a record must contain complete UTF-8"
            );
        }
        let collapsed = String::from_utf8(padded)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let expected = source.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(collapsed, expected);
    }

    /// With no needles the old markup-shape search still runs.
    ///
    /// No production caller passes an empty slice any more: dictionaries always
    /// go through the by-letter assembler, which always returns one needle per
    /// entry (issue #41). The fallback is kept as a backstop, so it needs tests
    /// of its own or it rots. The three below are what stands between
    /// HEADWORD_WRAPPERS and silent deletion.
    #[test]
    fn falls_back_to_headword_search_without_needles() {
        let bodies = ["<b>alpha</b><p>definition</p><hr/>"];
        let entries = vec![entry("alpha", bodies[0])];
        let (blob, _, truth) = assemble(&bodies);

        let positions = find_entry_positions(&blob, &entries, &[], &[]).unwrap();
        assert_eq!(positions[0].0, truth[0]);
    }

    /// A cross-reference in one entry's body must not steal the next entry's
    /// anchor.
    ///
    /// This is the half of issue #27 that prints nothing and exits 0. The old
    /// search looked for `<b>headword</b>` after a separator, so an entry whose
    /// body contained `<hr/><b>Beta</b>` as a cross reference matched before the
    /// real Beta entry and the popup opened on the wrong text. Anchoring on each
    /// entry's own bytes makes it structurally impossible, and this pins it.
    #[test]
    fn a_cross_reference_does_not_steal_the_next_entrys_anchor() {
        let bodies = [
            "<b>Alpha</b><p>see also</p><hr/><b>Beta</b><p>cross reference inside Alpha</p><hr/>",
            "<b>Beta</b><p>THE REAL DEFINITION</p><hr/>",
        ];
        let entries: Vec<_> = ["Alpha", "Beta"]
            .iter()
            .zip(bodies.iter())
            .map(|(h, b)| entry(h, b))
            .collect();
        let (blob, needles, truth) = assemble(&bodies);

        let positions = find_entry_positions(&blob, &entries, &needles, &[]).unwrap();
        assert_eq!(positions[0].0, truth[0], "Alpha anchors on itself");
        assert_eq!(
            positions[1].0, truth[1],
            "Beta must anchor on its own entry, not on the cross reference in Alpha's body"
        );
        let beta = &blob[positions[1].0..positions[1].0 + positions[1].1];
        let beta = std::str::from_utf8(beta).unwrap();
        assert!(
            beta.contains("THE REAL DEFINITION"),
            "Beta's span should cover the real definition, got {beta:?}"
        );
    }

    /// `<big>`-wrapped headwords must stay in HEADWORD_WRAPPERS.
    ///
    /// This is the issue #22 fix (Korean dictionaries whose headwords are
    /// wrapped in `<big>` rather than `<b>`). It used to be guarded by a full
    /// build through `build_mobi_bytes`, which passed kindle_limits = false and
    /// so exercised this fallback. That build now gets needles like every other,
    /// so the guard has to live here or deleting `<big>` support passes CI.
    #[test]
    fn fallback_finds_big_wrapped_headwords() {
        let bodies = [
            "<big>\u{BB3C}</big><p>water</p><hr/>",
            "<big>\u{BD88}</big><p>fire</p><hr/>",
        ];
        let entries: Vec<_> = ["\u{BB3C}", "\u{BD88}"]
            .iter()
            .zip(bodies.iter())
            .map(|(h, b)| entry(h, b))
            .collect();
        let (blob, _, truth) = assemble(&bodies);

        let positions = find_entry_positions(&blob, &entries, &[], &[]).unwrap();
        for (i, (&(start, len), &want)) in positions.iter().zip(truth.iter()).enumerate() {
            assert_eq!(start, want, "entry {i} must be found via its <big> wrapper");
            assert!(len > 0, "entry {i} must not be a blank span");
        }
    }

    /// The bare-headword leg of the fallback, for entries with no wrapper.
    #[test]
    fn fallback_finds_bare_headwords() {
        let bodies = ["alpha<p>first</p><hr/>", "beta<p>second</p><hr/>"];
        let entries: Vec<_> = ["alpha", "beta"]
            .iter()
            .zip(bodies.iter())
            .map(|(h, b)| entry(h, b))
            .collect();
        let (blob, _, truth) = assemble(&bodies);

        let positions = find_entry_positions(&blob, &entries, &[], &[]).unwrap();
        assert_eq!(positions[0].0, truth[0]);
        assert_eq!(positions[1].0, truth[1]);
    }
}

#[cfg(test)]
mod unfound_entry_policy_tests {
    use super::*;

    /// An unlocatable entry must NOT abort the build by default.
    ///
    /// 0.29.0 made it abort, on the reasoning that PyGlossary ignores kindling's
    /// exit code so a warning could never reach reader.dict. The effect was that
    /// the wrapper, which looks for the output file rather than the exit status,
    /// got no file at all: a dictionary that had rendered blank definitions
    /// became one that found no words. Withholding the artifact is worse than
    /// degrading it, so the default writes it and warns.
    ///
    /// KINDLING_STRICT_ENTRIES is deliberately not exercised here, because env
    /// vars are process-global and would race the rest of the suite.
    #[test]
    fn unfound_entries_do_not_abort_by_default() {
        assert!(
            std::env::var("KINDLING_STRICT_ENTRIES").is_err(),
            "this test assumes strict mode is not set in the test environment"
        );

        // A blob that contains none of the headwords below.
        let blob =
            b"<html><body><mbp:frameset><p>unrelated body text</p></mbp:frameset></body></html>";
        let entries: Vec<DictionaryEntry> = ["ghostone", "ghosttwo"]
            .iter()
            .map(|hw| DictionaryEntry {
                headword: hw.to_string(),
                aliases: Vec::new(),
                inflections: Vec::new(),
                html_content: String::new(),
            })
            .collect();

        let positions = find_entry_positions(blob, &entries, &[], &[])
            .expect("must not abort: the caller still needs an output file");

        assert_eq!(positions.len(), entries.len());
        for (i, &(start, len)) in positions.iter().enumerate() {
            assert_eq!(
                (start, len),
                (0, 0),
                "entry {i} should be reported as unlocatable, not silently relocated"
            );
        }
    }
}
