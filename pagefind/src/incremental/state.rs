//! The state an incremental run carries between builds.
//!
//! Everything here lives in the cache directory, never in the search bundle:
//! the bundle stays exactly what it was, and deleting the cache only costs the
//! next run a full rebuild.

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use minicbor::{Decode, Encode};

use crate::{utils::full_hash, SearchOptions};

/// Bumped whenever the layout of the files in the cache directory changes.
/// A cache written by a different version is discarded rather than migrated.
pub(crate) const CACHE_FORMAT_VERSION: u32 = 1;

const STATE_FILE: &str = "pagefind-index-state.bin";
const WORDS_DIR: &str = "words";

#[derive(Encode, Decode, Debug)]
pub(crate) struct CacheState {
    #[n(0)]
    pub(crate) format_version: u32,
    /// The Pagefind version that wrote this cache. A different version may well
    /// write a different bundle for the same input, so the cache is dropped.
    #[n(1)]
    pub(crate) pagefind_version: String,
    /// Covers every option that changes what gets indexed, so that changing one
    /// reindexes the site instead of mixing two sets of rules into one bundle.
    #[n(2)]
    pub(crate) fingerprint: String,
    #[n(3)]
    pub(crate) sources: Vec<SourceState>,
    #[n(4)]
    pub(crate) languages: Vec<LanguageState>,
    /// The language pages without one of their own were folded into.
    #[n(5)]
    pub(crate) primary_language: String,
    /// Whether any source on the site carried a `data-pagefind-body`, which
    /// decides whether pages without one are indexed at all.
    #[n(6)]
    pub(crate) any_custom_body: bool,
}

/// One file on the site, indexed or not.
///
/// Files that were read but contributed no page are tracked too — otherwise every
/// run would treat them as new and read them again.
#[derive(Encode, Decode, Debug, Clone)]
pub(crate) struct SourceState {
    /// Path relative to the site directory, with forward slashes.
    #[n(0)]
    pub(crate) path: String,
    #[n(1)]
    pub(crate) size: u64,
    /// Modification time in milliseconds, or 0 where the filesystem didn't report one.
    #[n(2)]
    pub(crate) modified: u64,
    /// The language index this page landed in, or None when the file isn't indexed.
    #[n(3)]
    pub(crate) language: Option<String>,
    /// The page's number within its language.
    #[n(4)]
    pub(crate) page: Option<u32>,
    /// The language as the page declared it, before pages without one are folded
    /// into the site's primary language.
    #[n(5)]
    pub(crate) raw_language: String,
    #[n(6)]
    pub(crate) has_custom_body: bool,
    #[n(7)]
    pub(crate) force_inclusion: bool,
    #[n(8)]
    pub(crate) has_words: bool,
    #[n(9)]
    pub(crate) has_old_bundle_reference: bool,
    #[n(10)]
    pub(crate) has_default_ui_reference: bool,
}

impl SourceState {
    /// Whether this file is indexed, given whether the site uses `data-pagefind-body`.
    pub(crate) fn is_indexed(&self, any_custom_body: bool) -> bool {
        if any_custom_body && !self.has_custom_body && !self.force_inclusion {
            return false;
        }
        self.has_words
    }
}

#[derive(Encode, Decode, Debug)]
pub(crate) struct LanguageState {
    #[n(0)]
    pub(crate) language: String,
    /// Indexed by page number, and kept dense: removing a page moves the last
    /// page into the gap so that no page number is ever left dangling.
    #[n(1)]
    pub(crate) pages: Vec<PageState>,
    /// The word index chunks, in the order their words sort.
    #[n(2)]
    pub(crate) chunks: Vec<ChunkState>,
    #[n(3)]
    pub(crate) meta_fields: Vec<String>,
    /// Hashes of the files this language currently owns in the bundle, so that a
    /// run that replaces them can clean up the ones it superseded.
    #[n(4)]
    pub(crate) meta_hash: String,
    #[n(5)]
    pub(crate) filter_hashes: Vec<String>,
}

#[derive(Encode, Decode, Debug, Clone)]
pub(crate) struct PageState {
    /// The source file this page was built from, relative to the site directory.
    #[n(0)]
    pub(crate) source: String,
    /// The hash naming this page's fragment file.
    #[n(1)]
    pub(crate) fragment_hash: String,
    /// The untruncated hash, needed to tell a real collision from the same page.
    #[n(2)]
    pub(crate) full_fragment_hash: String,
    #[n(3)]
    pub(crate) word_count: u32,
    #[n(4)]
    pub(crate) filters: Vec<FilterState>,
    #[n(5)]
    pub(crate) sorts: Vec<SortState>,
}

#[derive(Encode, Decode, Debug, Clone)]
pub(crate) struct FilterState {
    #[n(0)]
    pub(crate) filter: String,
    #[n(1)]
    pub(crate) values: Vec<String>,
}

#[derive(Encode, Decode, Debug, Clone)]
pub(crate) struct SortState {
    #[n(0)]
    pub(crate) sort: String,
    #[n(1)]
    pub(crate) value: String,
}

#[derive(Encode, Decode, Debug, Clone)]
pub(crate) struct ChunkState {
    /// The first and last words actually held in the chunk. The `from`/`to` range
    /// published in the metadata is trimmed against the neighbouring chunks, so it
    /// can't be used to work out where a word belongs.
    #[n(0)]
    pub(crate) first_word: String,
    #[n(1)]
    pub(crate) last_word: String,
    /// The hash naming this chunk's file in the bundle.
    #[n(2)]
    pub(crate) hash: String,
    /// Roughly how many locations the chunk holds, in the same units as the
    /// configured chunk size, used to decide when a chunk should be split.
    #[n(3)]
    pub(crate) size: u64,
}

pub(crate) fn state_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(STATE_FILE)
}

/// Where a page's word list is kept.
///
/// The words a page contributed are what lets a later run take that page back out
/// of the index without the file it came from, so they're stored per page and read
/// only for the handful of pages a run actually touches.
pub(crate) fn words_path(cache_dir: &Path, language: &str, page: usize) -> PathBuf {
    cache_dir
        .join(WORDS_DIR)
        .join(language_dir(language))
        .join(format!("{page}.bin"))
}

/// A filesystem-safe directory name for a language, kept unique by a hash suffix
/// so that two languages can't collide into sharing one directory of word lists.
fn language_dir(language: &str) -> String {
    let safe: String = language
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let hash = full_hash(language.as_bytes());
    format!("{safe}-{}", &hash[0..6])
}

pub(crate) fn write_words(
    cache_dir: &Path,
    language: &str,
    page: usize,
    words: &[String],
) -> Result<()> {
    let path = words_path(cache_dir, language, page);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut encoded: Vec<u8> = Vec::new();
    minicbor::encode(words, &mut encoded)
        .map_err(|e| anyhow::anyhow!("Failed to encode a page's word list: {e}"))?;
    std::fs::write(path, encoded)?;
    Ok(())
}

pub(crate) fn read_words(cache_dir: &Path, language: &str, page: usize) -> Result<Vec<String>> {
    let path = words_path(cache_dir, language, page);
    let bytes = std::fs::read(&path)?;
    let words: Vec<String> = minicbor::decode(&bytes)
        .map_err(|e| anyhow::anyhow!("Failed to decode {}: {e}", path.to_string_lossy()))?;
    Ok(words)
}

pub(crate) fn remove_words(cache_dir: &Path, language: &str, page: usize) {
    let _ = std::fs::remove_file(words_path(cache_dir, language, page));
}

/// Drop every word list of a language, for when the language leaves the index.
pub(crate) fn remove_language_words(cache_dir: &Path, language: &str) {
    let _ = std::fs::remove_dir_all(cache_dir.join(WORDS_DIR).join(language_dir(language)));
}

/// Move a page's word list to a new page number, used when a page is moved to
/// fill the gap left by a deleted one.
pub(crate) fn move_words(cache_dir: &Path, language: &str, from: usize, to: usize) -> Result<()> {
    let from_path = words_path(cache_dir, language, from);
    let to_path = words_path(cache_dir, language, to);
    if let Some(parent) = to_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(from_path, to_path)?;
    Ok(())
}

impl CacheState {
    pub(crate) fn new(options: &SearchOptions) -> Self {
        Self {
            format_version: CACHE_FORMAT_VERSION,
            pagefind_version: options.version.to_string(),
            fingerprint: fingerprint(options),
            sources: Vec::new(),
            languages: Vec::new(),
            primary_language: "unknown".into(),
            any_custom_body: false,
        }
    }

    pub(crate) fn write(&self, cache_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(cache_dir)?;
        let mut encoded: Vec<u8> = Vec::new();
        minicbor::encode(self, &mut encoded)
            .map_err(|e| anyhow::anyhow!("Failed to encode the index cache: {e}"))?;
        // Written via a temporary file so that an interrupted run leaves the
        // previous state in place rather than a half-written one.
        let path = state_path(cache_dir);
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, encoded)?;
        std::fs::rename(&temp, &path)?;
        Ok(())
    }

    /// Read the cache written by a previous run, if it can be used for this one.
    pub(crate) fn read(cache_dir: &Path, options: &SearchOptions) -> Result<Self> {
        let bytes = std::fs::read(state_path(cache_dir))?;
        let state: CacheState = minicbor::decode(&bytes)
            .map_err(|e| anyhow::anyhow!("Failed to decode the index cache: {e}"))?;

        if state.format_version != CACHE_FORMAT_VERSION {
            bail!("the cache was written in an older format");
        }
        if state.pagefind_version != options.version {
            bail!(
                "the cache was written by Pagefind {}",
                state.pagefind_version
            );
        }
        if state.fingerprint != fingerprint(options) {
            bail!("the indexing options changed since the cache was written");
        }

        Ok(state)
    }
}

/// A digest of every option that changes what Pagefind puts in the index.
fn fingerprint(options: &SearchOptions) -> String {
    let include_characters: String = options.include_characters.iter().collect();
    let inputs = [
        options.site_source.to_string_lossy().to_string(),
        options.bundle_output.to_string_lossy().to_string(),
        options.root_selector.clone(),
        options.exclude_selectors.join("\u{0}"),
        options.glob.clone(),
        options.force_language.clone().unwrap_or_default(),
        include_characters,
        options.keep_index_url.to_string(),
        options.index_chunk_size.to_string(),
        // The extended build segments some languages differently, so an index
        // built by one binary can't be extended by the other.
        cfg!(feature = "extended").to_string(),
    ];
    full_hash(inputs.join("\u{1}").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_dirs_are_filesystem_safe_and_distinct() {
        assert_ne!(language_dir("en-us"), language_dir("en_us"));
        assert!(language_dir("zh-Hant")
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
    }

    #[test]
    fn language_dirs_are_stable() {
        assert_eq!(language_dir("en"), language_dir("en"));
    }
}
