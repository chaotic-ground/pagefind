//! The state a build records for a later run to pick up.
//!
//! A full build reads every page of a site and writes a whole bundle, which is the
//! right thing for a site that is built from scratch anyway. A site that is rebuilt
//! continuously — a live wiki, a docs site behind a CMS — instead changes a handful
//! of pages per build, and pays for the whole site every time.
//!
//! With a cache directory configured, a build writes down what it produced: where
//! each page ended up, which words it contributed, and how the word index is laid
//! out. That is everything a later run needs to reindex only the pages that changed
//! rather than the whole site.
//!
//! Everything here lives in the cache directory, never in the search bundle. The
//! cache is only ever an optimisation, and deleting it costs one full build.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use path_slash::PathExt as _;
use rayon::prelude::*;

use crate::fossick::FossickedData;
use crate::index::PagefindIndexes;
use crate::SearchOptions;

mod state;

#[cfg(test)]
mod tests;

use state::{
    CacheState, ChunkState, FilterState, LanguageState, PageState, SortState, SourceState,
};

/// What a full build leaves behind for the next run to pick up.
pub(crate) struct LanguageSnapshot {
    pub(crate) language: String,
    /// Indexed by page number.
    pub(crate) pages: Vec<PageSnapshot>,
    pub(crate) chunks: Vec<ChunkSnapshot>,
    pub(crate) meta_fields: Vec<String>,
    pub(crate) filter_hashes: Vec<String>,
    pub(crate) meta_hash: String,
}

pub(crate) struct PageSnapshot {
    pub(crate) source: Option<PathBuf>,
    pub(crate) fragment_hash: String,
    pub(crate) full_fragment_hash: String,
    pub(crate) word_count: u32,
    pub(crate) filters: BTreeMap<String, Vec<String>>,
    pub(crate) sorts: BTreeMap<String, String>,
    pub(crate) words: Vec<String>,
}

pub(crate) struct ChunkSnapshot {
    pub(crate) first_word: String,
    pub(crate) last_word: String,
    pub(crate) hash: String,
    pub(crate) size: u64,
}

/// Record what a full build produced, so the next run can build on it.
///
/// Errors are the caller's to log and otherwise ignore: a cache that couldn't be
/// written only means the next run does the same full build again.
pub(crate) fn save_full_build(
    options: &SearchOptions,
    fossicked_pages: &[FossickedData],
    indexes: &[PagefindIndexes],
) -> Result<()> {
    let Some(cache_dir) = options.cache_dir.as_ref() else {
        return Ok(());
    };

    if fossicked_pages
        .iter()
        .any(|page| page.source_path.is_none())
    {
        bail!("this index holds pages that did not come from the site directory");
    }

    // Word lists are named by page number, so lists left by the previous state
    // would be read as belonging to this one.
    let _ = std::fs::remove_dir_all(cache_dir.join("words"));

    let mut cache = CacheState::new(options);
    cache.any_custom_body = fossicked_pages.iter().any(|page| page.has_custom_body);

    // Where each source ended up, so the sources can be recorded alongside.
    let mut placements: HashMap<String, (String, u32)> = HashMap::new();

    for index in indexes {
        let Some(snapshot) = index.snapshot.as_ref() else {
            bail!("the index was built without an incremental snapshot");
        };

        let words: Vec<(usize, &Vec<String>)> = snapshot
            .pages
            .iter()
            .enumerate()
            .map(|(page_number, page)| (page_number, &page.words))
            .collect();
        words.into_par_iter().try_for_each(|(page_number, words)| {
            state::write_words(cache_dir, &snapshot.language, page_number, words)
        })?;

        let mut pages = Vec::with_capacity(snapshot.pages.len());
        for (page_number, page) in snapshot.pages.iter().enumerate() {
            let Some(source) = page.source.as_ref() else {
                bail!("this index holds pages that did not come from the site directory");
            };
            let relative = relative_path(source);
            placements.insert(
                relative.clone(),
                (snapshot.language.clone(), page_number as u32),
            );
            pages.push(PageState {
                source: relative,
                fragment_hash: page.fragment_hash.clone(),
                full_fragment_hash: page.full_fragment_hash.clone(),
                word_count: page.word_count,
                filters: filters_to_state(&page.filters),
                sorts: sorts_to_state(&page.sorts),
            });
        }

        cache.languages.push(LanguageState {
            language: snapshot.language.clone(),
            pages,
            chunks: snapshot
                .chunks
                .iter()
                .map(|chunk| ChunkState {
                    first_word: chunk.first_word.clone(),
                    last_word: chunk.last_word.clone(),
                    hash: chunk.hash.clone(),
                    size: chunk.size,
                })
                .collect(),
            meta_fields: snapshot.meta_fields.clone(),
            meta_hash: snapshot.meta_hash.clone(),
            filter_hashes: snapshot.filter_hashes.clone(),
        });
    }

    for page in fossicked_pages {
        let Some(source) = page.source_path.as_ref() else {
            continue;
        };
        let relative = relative_path(source);
        let (size, modified) = file_stamp(&options.site_source.join(source));
        let placement = placements.get(&relative);
        cache.sources.push(SourceState {
            path: relative,
            size,
            modified,
            language: placement.map(|(language, _)| language.clone()),
            page: placement.map(|(_, page)| *page),
            raw_language: page.language.clone(),
            has_custom_body: page.has_custom_body,
            force_inclusion: page.force_inclusion,
            has_words: !page.word_data.is_empty(),
            has_old_bundle_reference: page.has_old_bundle_reference,
            has_default_ui_reference: page.has_default_ui_reference,
        });
    }

    // Pages with no language of their own were folded into one language by the
    // build; record which, so that the next run folds them the same way.
    cache.primary_language = cache
        .sources
        .iter()
        .find(|source| source.raw_language == "unknown" && source.language.is_some())
        .and_then(|source| source.language.clone())
        .unwrap_or_else(|| primary_language(&cache.sources, cache.any_custom_body));

    cache.write(cache_dir)?;

    Ok(())
}

/// The language pages without one of their own are folded into: whichever language
/// the most pages declare, matching how a full build picks one.
fn primary_language(sources: &[SourceState], any_custom_body: bool) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for source in sources.iter() {
        if source.raw_language == "unknown" || !source.is_indexed(any_custom_body) {
            continue;
        }
        *counts.entry(source.raw_language.as_str()).or_default() += 1;
    }

    counts
        .into_iter()
        .max_by(|(language_a, count_a), (language_b, count_b)| {
            count_a
                .cmp(count_b)
                .then_with(|| language_b.cmp(language_a))
        })
        .map(|(language, _)| language.to_string())
        .unwrap_or_else(|| "unknown".into())
}

/// Size and modification time, as the pair a run compares to decide whether a file
/// needs reading again. A filesystem that reports no modification time gives 0,
/// which never compares equal, so such a file is always reindexed.
fn file_stamp(path: &Path) -> (u64, u64) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return (0, 0);
    };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| since.as_nanos() as u64)
        .unwrap_or(0);
    (metadata.len(), modified)
}

fn relative_path(path: &Path) -> String {
    path.to_slash_lossy().to_string()
}

fn filters_to_state(filters: &BTreeMap<String, Vec<String>>) -> Vec<FilterState> {
    filters
        .iter()
        .map(|(filter, values)| FilterState {
            filter: filter.clone(),
            values: values.clone(),
        })
        .collect()
}

fn sorts_to_state(sorts: &BTreeMap<String, String>) -> Vec<SortState> {
    sorts
        .iter()
        .map(|(sort, value)| SortState {
            sort: sort.clone(),
            value: value.clone(),
        })
        .collect()
}
