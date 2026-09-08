//! Reading and editing the word index chunks of an existing bundle.
//!
//! A chunk file is the only place the postings of the pages Pagefind indexed
//! earlier still exist, so a run that reindexes part of a site reads back the
//! chunks holding the words it needs to change, edits those, and leaves every
//! other chunk — and its file — untouched.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use flate2::read::GzDecoder;

use crate::index::index_words::{decode_chunk, PackedWord};

/// The magic word the bundle writer puts in front of a compressed payload.
const MAGIC: &[u8] = b"pagefind_dcd";

pub(crate) fn chunk_path(bundle_output: &Path, hash: &str) -> PathBuf {
    bundle_output.join("index").join(format!("{hash}.pf_index"))
}

/// Read a chunk back out of the bundle.
pub(crate) fn read_chunk(bundle_output: &Path, hash: &str) -> Result<Vec<PackedWord>> {
    let path = chunk_path(bundle_output, hash);
    let compressed = std::fs::read(&path)?;

    let mut decoder = GzDecoder::new(&compressed[..]);
    let mut bytes = Vec::new();
    decoder.read_to_end(&mut bytes)?;

    if !bytes.starts_with(MAGIC) {
        bail!("{} is not a Pagefind index chunk", path.to_string_lossy());
    }

    decode_chunk(&bytes[MAGIC.len()..])
        .map_err(|e| anyhow::anyhow!("Failed to decode {}: {e}", path.to_string_lossy()))
}

/// Drop every trace of a page from a word, returning whether the word still
/// appears anywhere.
pub(crate) fn remove_page_from_word(word: &mut PackedWord, page: usize) {
    word.pages.retain(|p| p.page_number != page);
    for variant in word.additional_variants.iter_mut() {
        variant.pages.retain(|p| p.page_number != page);
    }
    word.additional_variants.retain(|v| !v.pages.is_empty());
}

pub(crate) fn word_is_empty(word: &PackedWord) -> bool {
    word.pages.is_empty() && word.additional_variants.is_empty()
}

/// Renumber a page within a word, keeping the page lists sorted.
pub(crate) fn renumber_page_in_word(word: &mut PackedWord, from: usize, to: usize) {
    let mut changed = false;
    for page in word.pages.iter_mut() {
        if page.page_number == from {
            page.page_number = to;
            changed = true;
        }
    }
    for variant in word.additional_variants.iter_mut() {
        for page in variant.pages.iter_mut() {
            if page.page_number == from {
                page.page_number = to;
                changed = true;
            }
        }
    }
    if changed {
        sort_word_pages(word);
    }
}

pub(crate) fn sort_word_pages(word: &mut PackedWord) {
    word.pages.sort_by_key(|p| p.page_number);
    for variant in word.additional_variants.iter_mut() {
        variant.pages.sort_by_key(|p| p.page_number);
    }
}

/// Fold a page's postings for one word into the word already in a chunk.
pub(crate) fn merge_word(existing: &mut PackedWord, incoming: PackedWord) {
    existing.pages.extend(incoming.pages);
    for variant in incoming.additional_variants {
        if let Some(existing_variant) = existing
            .additional_variants
            .iter_mut()
            .find(|v| v.form == variant.form)
        {
            existing_variant.pages.extend(variant.pages);
        } else {
            existing.additional_variants.push(variant);
        }
    }
    sort_word_pages(existing);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::index_words::PackedPage;

    fn word(word: &str, pages: Vec<usize>) -> PackedWord {
        PackedWord {
            word: word.into(),
            pages: pages
                .into_iter()
                .map(|page_number| PackedPage {
                    page_number,
                    locs: vec![1, 2, 3],
                    meta_locs: vec![],
                })
                .collect(),
            additional_variants: vec![],
        }
    }

    #[test]
    fn removing_a_page_leaves_the_others() {
        let mut w = word("apple", vec![0, 3, 90]);
        remove_page_from_word(&mut w, 3);
        let pages: Vec<_> = w.pages.iter().map(|p| p.page_number).collect();
        assert_eq!(pages, vec![0, 90]);
        assert!(!word_is_empty(&w));

        let mut only = word("apple", vec![3]);
        remove_page_from_word(&mut only, 3);
        assert!(word_is_empty(&only));
    }

    #[test]
    fn renumbering_keeps_pages_sorted() {
        let mut w = word("apple", vec![0, 3, 90]);
        renumber_page_in_word(&mut w, 90, 1);
        let pages: Vec<_> = w.pages.iter().map(|p| p.page_number).collect();
        assert_eq!(pages, vec![0, 1, 3]);
    }

    #[test]
    fn merging_a_word_keeps_pages_sorted() {
        let mut existing = word("apple", vec![0, 90]);
        merge_word(&mut existing, word("apple", vec![4]));
        let pages: Vec<_> = existing.pages.iter().map(|p| p.page_number).collect();
        assert_eq!(pages, vec![0, 4, 90]);
    }
}
