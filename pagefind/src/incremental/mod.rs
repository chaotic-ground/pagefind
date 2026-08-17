//! Incremental indexing: reindex the pages that changed, keep the rest.
//!
//! A full build reads every page of a site and writes a whole bundle, which is the
//! right thing for a site that is built from scratch anyway. A site that is
//! rebuilt continuously — a live wiki, a docs site behind a CMS — instead changes
//! a handful of pages per build, and pays for the whole site every time.
//!
//! With a cache directory configured, a run keeps enough state to do the smaller
//! job: it reads only the files whose size or modification time changed, edits the
//! index chunks holding the words those pages contributed, and leaves every other
//! chunk — and its file in the bundle — exactly as it was.
//!
//! Anything the incremental path can't account for (a changed option, a cache from
//! another version, a site-wide change such as `data-pagefind-body` appearing for
//! the first time, or any error along the way) falls back to a full build, which
//! then writes a fresh cache. The cache is only ever an optimisation: deleting it
//! costs one full build and nothing else.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use futures::future::join_all;
use path_slash::PathExt as _;
use rayon::prelude::*;
use wax::walk::Entry;
use wax::Glob;

use crate::fossick::{FossickedData, Fossicker};
use crate::index::index_metadata::{MetaChunk, MetaIndex, MetaPage};
use crate::index::index_words::PackedWord;
use crate::index::PagefindIndexes;
use crate::index::{
    build_filter_indexes, build_sorts, chunk_words, process_page, trim_chunk_ranges,
};
use crate::output::{self, LanguageMeta};
use crate::utils::full_hash;
use crate::SearchOptions;

pub(crate) mod chunks;
mod state;

#[cfg(test)]
mod tests;

use state::{
    CacheState, ChunkState, FilterState, LanguageState, PageState, SortState, SourceState,
};

/// Past this share of the site changing, a full build is both simpler and faster
/// than editing the index in place, so the incremental path steps aside.
const FULL_REBUILD_CHURN: f64 = 0.5;

/// How far a chunk may outgrow the configured chunk size before it is split.
/// Splitting at the smallest excess would rewrite neighbours constantly; letting a
/// chunk drift up to double keeps splits rare and chunks within the same order of
/// size as a full build's.
const CHUNK_SPLIT_FACTOR: usize = 2;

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

pub(crate) struct IncrementalSummary {
    pub(crate) added: usize,
    pub(crate) updated: usize,
    pub(crate) removed: usize,
    pub(crate) unchanged: usize,
    pub(crate) chunks_rewritten: usize,
}

impl IncrementalSummary {
    pub(crate) fn log(&self, logger: &crate::logging::Logger) {
        logger.info(format!(
            "Total: \n  Indexed {} new page{}\n  Reindexed {} page{}\n  Removed {} page{}\n  \
             Left {} page{} untouched\n  Rewrote {} index chunk{}",
            self.added,
            plural!(self.added),
            self.updated,
            plural!(self.updated),
            self.removed,
            plural!(self.removed),
            self.unchanged,
            plural!(self.unchanged),
            self.chunks_rewritten,
            plural!(self.chunks_rewritten),
        ));
    }
}

/// A file on the site, as this run finds it.
struct FileEntry {
    path: PathBuf,
    /// Path relative to the site directory, with forward slashes.
    relative: String,
    size: u64,
    modified: u64,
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

/// Update the bundle in place from the files that changed.
///
/// Returns `None` when this run can't be done incrementally, leaving the caller to
/// run a full build. Errors carry the same meaning but are worth reporting: they
/// mean something about the cache or the bundle didn't hold up.
pub(crate) async fn try_incremental_build(
    options: &SearchOptions,
) -> Result<Option<IncrementalSummary>> {
    let Some(cache_dir) = options.cache_dir.clone() else {
        return Ok(None);
    };
    let log = &options.logger;

    let mut cache = match CacheState::read(&cache_dir, options) {
        Ok(cache) => cache,
        Err(e) => {
            log.info(format!("Indexing the whole site — {e}."));
            return Ok(None);
        }
    };

    // The cache describes a bundle. If that bundle isn't the one on disk — it was
    // deleted, rebuilt by something else, or half written by a run that died — then
    // editing it from this state would produce a bundle that is neither.
    // Every run that changes anything writes a new metadata file and deletes the one
    // the cache names, so a missing metadata file is the signal that the two parted ways.
    if !options.bundle_output.join("pagefind-entry.json").exists()
        || cache.languages.iter().any(|language| {
            !options
                .bundle_output
                .join(format!("pagefind.{}.pf_meta", language.meta_hash))
                .exists()
        })
    {
        log.info(
            "Indexing the whole site — the search bundle is not the one the index cache describes.",
        );
        return Ok(None);
    }

    log.status("[Checking the site for changes]");
    let files = collect_files(options)?;

    // Everything the previous run knew about, claimed as this run walks the site.
    let mut known: HashMap<String, SourceState> = cache
        .sources
        .drain(..)
        .map(|source| (source.path.clone(), source))
        .collect();

    let mut unchanged: Vec<SourceState> = Vec::new();
    let mut changed: Vec<(FileEntry, SourceState)> = Vec::new();
    let mut added: Vec<FileEntry> = Vec::new();

    for file in files {
        match known.remove(&file.relative) {
            Some(previous) => {
                if previous.size == file.size
                    && previous.modified == file.modified
                    && file.modified != 0
                {
                    unchanged.push(previous);
                } else {
                    changed.push((file, previous));
                }
            }
            None => added.push(file),
        }
    }
    // Whatever is left was indexed once and is no longer on disk.
    let deleted: Vec<SourceState> = known.into_values().collect();

    let total = unchanged.len() + changed.len() + added.len();
    let touched = changed.len() + added.len() + deleted.len();

    if total == 0 {
        log.info("Indexing the whole site — the site directory has no files to index.");
        return Ok(None);
    }
    if touched as f64 / total as f64 > FULL_REBUILD_CHURN {
        log.info(format!(
            "Indexing the whole site — {touched} of {total} files changed, which is more than an incremental run is worth."
        ));
        return Ok(None);
    }

    log.info(format!(
        "{} file{} changed, {} added, {} removed, {} unchanged",
        changed.len(),
        plural!(changed.len()),
        added.len(),
        deleted.len(),
        unchanged.len()
    ));

    // Parse only what changed.
    log.status("[Parsing changed files]");
    let to_parse: Vec<&FileEntry> = added
        .iter()
        .chain(changed.iter().map(|(file, _)| file))
        .collect();
    let parsed: Vec<(String, FossickedData)> = to_parse
        .par_iter()
        .filter_map(|file| {
            let fossicker =
                Fossicker::new_relative_to(file.path.clone(), options.site_source.clone());
            match fossicker.fossick_sync(options) {
                Ok(data) => Some((file.relative.clone(), data)),
                Err(e) => {
                    log.v_warn(format!("Failed to index {}: {e}", file.relative));
                    None
                }
            }
        })
        .collect();

    let stamps: HashMap<&str, &FileEntry> = to_parse
        .iter()
        .map(|file| (file.relative.as_str(), *file))
        .collect();

    let mut fresh_sources: Vec<SourceState> = Vec::with_capacity(parsed.len());
    for (relative, page) in parsed.iter() {
        let file = stamps.get(relative.as_str()).expect("file was just parsed");
        fresh_sources.push(SourceState {
            path: relative.clone(),
            size: file.size,
            modified: file.modified,
            // Filled in below, once the page's language is settled.
            language: None,
            page: None,
            raw_language: page.language.clone(),
            has_custom_body: page.has_custom_body,
            force_inclusion: page.force_inclusion,
            has_words: !page.word_data.is_empty(),
            has_old_bundle_reference: page.has_old_bundle_reference,
            has_default_ui_reference: page.has_default_ui_reference,
        });
    }

    // A site-wide rule changing means pages this run never looked at would be
    // indexed differently, which only a full build can do.
    let any_custom_body = unchanged.iter().any(|source| source.has_custom_body)
        || fresh_sources.iter().any(|source| source.has_custom_body);
    if any_custom_body != cache.any_custom_body {
        log.info(
            "Indexing the whole site — whether the site uses data-pagefind-body changed, \
             which changes what is indexed on every page.",
        );
        return Ok(None);
    }

    let mut all_sources: Vec<SourceState> = Vec::with_capacity(total);
    all_sources.extend(unchanged.iter().cloned());
    all_sources.extend(fresh_sources.iter().cloned());
    let primary = primary_language(&all_sources, any_custom_body);
    if primary != cache.primary_language
        && all_sources
            .iter()
            .any(|source| source.raw_language == "unknown" && source.is_indexed(any_custom_body))
    {
        log.info(format!(
            "Indexing the whole site — the site's main language changed from {} to {primary}, \
             which moves every page that has no language of its own.",
            cache.primary_language
        ));
        return Ok(None);
    }

    // In pre-1.0 compatibility mode a build writes the bundle twice, to two
    // directories, which an incremental run has no state for.
    if options.config_warnings.unconfigured_bundle_output
        && all_sources
            .iter()
            .any(|source| source.has_old_bundle_reference)
    {
        log.info(
            "Indexing the whole site — the site references a /_pagefind/ resource, \
             so the bundle is written twice.",
        );
        return Ok(None);
    }

    // Settle where each parsed page belongs.
    for source in fresh_sources.iter_mut() {
        source.language = source.is_indexed(any_custom_body).then(|| {
            if source.raw_language == "unknown" {
                primary.clone()
            } else {
                source.raw_language.clone()
            }
        });
    }

    let mut edits: HashMap<String, LanguageEdits> = HashMap::new();
    let mut summary = IncrementalSummary {
        added: 0,
        updated: 0,
        removed: 0,
        unchanged: unchanged.len(),
        chunks_rewritten: 0,
    };

    // A file that changed but could not be read this time is no longer indexable,
    // so its page goes the same way as a deleted one — and it is left out of the
    // recorded sources, so the next run tries it again.
    let parsed_paths: HashSet<&str> = fresh_sources
        .iter()
        .map(|source| source.path.as_str())
        .collect();
    let mut gone: Vec<SourceState> = deleted;
    for (file, previous) in changed.iter() {
        if !parsed_paths.contains(file.relative.as_str()) {
            gone.push(previous.clone());
        }
    }

    // Pages that are gone, or that moved out of the language they were in.
    for source in gone.iter() {
        if let (Some(language), Some(page)) = (source.language.as_ref(), source.page) {
            edits
                .entry(language.clone())
                .or_default()
                .removals
                .push(page as usize);
            summary.removed += 1;
        }
    }

    let previously: HashMap<&str, &SourceState> = changed
        .iter()
        .map(|(file, previous)| (file.relative.as_str(), previous))
        .collect();

    let mut parsed_by_source: HashMap<String, FossickedData> = parsed.into_iter().collect();
    for source in fresh_sources.iter_mut() {
        let previous_placement = previously.get(source.path.as_str()).and_then(|previous| {
            previous
                .language
                .as_ref()
                .zip(previous.page)
                .map(|(language, page)| (language.clone(), page as usize))
        });

        let page = parsed_by_source
            .remove(&source.path)
            .expect("every fresh source was parsed");

        match (previous_placement, source.language.clone()) {
            // Reindexed in the language it was already in: it keeps its page number.
            (Some((was, page_number)), Some(now)) if was == now => {
                edits
                    .entry(now)
                    .or_default()
                    .updates
                    .push((page_number, page));
                summary.updated += 1;
            }
            // Moved between languages, or newly indexed, or no longer indexed.
            (previous_placement, now) => {
                if let Some((was, page_number)) = previous_placement {
                    edits.entry(was).or_default().removals.push(page_number);
                    summary.removed += 1;
                }
                if let Some(now) = now {
                    edits.entry(now).or_default().additions.push(page);
                    summary.added += 1;
                }
            }
        }
    }

    if summary.added == 0 && summary.updated == 0 && summary.removed == 0 {
        // Files changed, but none of them was a page in the index. Recording them
        // is all this run has to do, so that they aren't read again next time.
        log.info("No indexed page changed — the search bundle is already up to date.");
        cache.sources = all_sources;
        cache.primary_language = primary;
        cache.any_custom_body = any_custom_body;
        cache.write(&cache_dir)?;
        return Ok(Some(summary));
    }

    log.status("[Updating search indexes]");

    // A language whose pages all disappeared leaves the index entirely.
    let mut written_files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut stale_files: Vec<PathBuf> = Vec::new();
    let edited_languages: HashSet<String> = edits.keys().cloned().collect();

    for (language, edit) in edits {
        let index = cache
            .languages
            .iter()
            .position(|state| state.language == language);
        let mut state = match index {
            Some(index) => cache.languages.remove(index),
            None => LanguageState {
                language: language.clone(),
                pages: Vec::new(),
                chunks: Vec::new(),
                meta_fields: Vec::new(),
                meta_hash: String::new(),
                filter_hashes: Vec::new(),
            },
        };

        let applied = apply_edits(options, &cache_dir, &mut state, edit)?;
        summary.chunks_rewritten += applied.chunks_rewritten;
        written_files.extend(applied.writes);
        stale_files.extend(applied.stale);

        if state.pages.is_empty() {
            stale_files.extend(
                state
                    .chunks
                    .iter()
                    .map(|chunk| chunks::chunk_path(&options.bundle_output, &chunk.hash)),
            );
            state::remove_language_words(&cache_dir, &language);
        } else {
            cache.languages.push(state);
        }
    }

    // Rebuild the parts that describe a language as a whole. These are cheap next to
    // the word index, and rebuilding them keeps them consistent with the pages that
    // remain. A language this run didn't touch still describes itself correctly.
    for state in cache
        .languages
        .iter_mut()
        .filter(|state| edited_languages.contains(&state.language))
    {
        let rebuilt = rebuild_metadata(options, state)?;
        written_files.extend(rebuilt.writes);
        stale_files.extend(rebuilt.stale);
    }

    // Every file written here is named by a hash of its contents, so one that is
    // already in the bundle holds what this run would write anyway.
    written_files.retain(|(path, _)| !path.exists());
    for parent in written_files
        .iter()
        .filter_map(|(path, _)| path.parent())
        .collect::<HashSet<_>>()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    // Compressing is the expensive part of writing a bundle, and each file is
    // independent, so they are compressed together and then written.
    let compressed: Vec<(PathBuf, Vec<u8>)> = written_files
        .into_par_iter()
        .map(|(path, contents)| (path, output::compress_bundle_file(&contents)))
        .collect();
    join_all(
        compressed
            .iter()
            .map(|(path, contents)| output::write_compressed_file(path.clone(), contents)),
    )
    .await;

    join_all(
        cache
            .languages
            .iter()
            .map(|state| output::write_language_wasm(&state.language, &options.bundle_output)),
    )
    .await;

    let language_metas: Vec<LanguageMeta> = cache
        .languages
        .iter()
        .map(|state| LanguageMeta {
            page_count: state.pages.len(),
            language: state.language.clone(),
            hash: state.meta_hash.clone(),
            wasm: output::language_wasm_path(&state.language).map(|_| state.language.clone()),
        })
        .collect();
    output::write_common_to_disk(
        language_metas,
        options.write_playground,
        &options.bundle_output,
        options,
    )
    .await;

    // Only once the bundle is written do the files it replaced become unreachable.
    // A file this run wrote is never one of them, however it was arrived at.
    let written: HashSet<&PathBuf> = compressed.iter().map(|(path, _)| path).collect();
    for path in stale_files.iter().filter(|path| !written.contains(path)) {
        let _ = tokio::fs::remove_file(path).await;
    }

    // Record where every page ended up, for the next run to start from.
    let mut placements: HashMap<&str, (&str, u32)> = HashMap::new();
    for state in cache.languages.iter() {
        for (page_number, page) in state.pages.iter().enumerate() {
            placements.insert(
                page.source.as_str(),
                (state.language.as_str(), page_number as u32),
            );
        }
    }
    for source in all_sources.iter_mut() {
        match placements.get(source.path.as_str()) {
            Some((language, page)) => {
                source.language = Some((*language).to_string());
                source.page = Some(*page);
            }
            None => {
                source.language = None;
                source.page = None;
            }
        }
    }

    cache.sources = all_sources;
    cache.primary_language = primary;
    cache.any_custom_body = any_custom_body;
    cache.write(&cache_dir)?;

    Ok(Some(summary))
}

#[derive(Default)]
struct LanguageEdits {
    removals: Vec<usize>,
    updates: Vec<(usize, FossickedData)>,
    additions: Vec<FossickedData>,
}

struct AppliedEdits {
    writes: Vec<(PathBuf, Vec<u8>)>,
    stale: Vec<PathBuf>,
    chunks_rewritten: usize,
}

/// Apply one language's changes to its pages and word index.
fn apply_edits(
    options: &SearchOptions,
    cache_dir: &Path,
    state: &mut LanguageState,
    edits: LanguageEdits,
) -> Result<AppliedEdits> {
    let language = state.language.clone();
    let mut editor = ChunkEditor::new(options, &state.chunks);

    // Pages being replaced and pages being removed both come out of the word index
    // first; the difference is only whether the page number is then reused or
    // filled in from the end.
    let leaving: Vec<usize> = edits
        .removals
        .iter()
        .copied()
        .chain(edits.updates.iter().map(|(page_number, _)| *page_number))
        .collect();

    // Work out which pages move up to fill the gaps before touching anything, so
    // that every chunk this run needs can be read in one parallel pass.
    let removed: HashSet<usize> = edits.removals.iter().copied().collect();
    let remaining = state.pages.len() - removed.len();
    let mut holes: Vec<usize> = removed
        .iter()
        .copied()
        .filter(|page_number| *page_number < remaining)
        .collect();
    holes.sort_unstable();
    let movers: Vec<usize> = (remaining..state.pages.len())
        .filter(|page_number| !removed.contains(page_number))
        .collect();
    let moves: Vec<(usize, usize)> = movers.into_iter().zip(holes).collect();

    let replaced: HashSet<usize> = leaving.iter().copied().collect();
    // A page whose postings were just taken out has nothing left to renumber.
    let renumbering: Vec<(usize, usize)> = moves
        .iter()
        .copied()
        .filter(|(from, _)| !replaced.contains(from))
        .collect();

    let leaving_words = read_page_words(cache_dir, &language, leaving.iter().copied())?;
    let renumbering_words = read_page_words(
        cache_dir,
        &language,
        renumbering.iter().map(|(from, _)| *from),
    )?;

    editor.preload(
        leaving_words
            .iter()
            .chain(renumbering_words.iter())
            .flat_map(|(_, words)| words.iter()),
    )?;

    for (page_number, words) in leaving_words.iter() {
        editor.remove_page(*page_number, words)?;
    }

    let mut stale: Vec<PathBuf> = Vec::new();
    let mut fragment_hashes: HashMap<String, String> = state
        .pages
        .iter()
        .map(|page| (page.fragment_hash.clone(), page.full_fragment_hash.clone()))
        .collect();

    for page_number in removed.iter() {
        let page = &state.pages[*page_number];
        stale.push(fragment_path(&options.bundle_output, &page.fragment_hash));
        fragment_hashes.remove(&page.fragment_hash);
        state::remove_words(cache_dir, &language, *page_number);
    }

    // Close the gaps left by removed pages, so page numbers stay dense: Pagefind
    // addresses pages by position, and a gap would have to be carried in the
    // metadata as a page that isn't there.
    let renumbering_words: HashMap<usize, Vec<String>> = renumbering_words.into_iter().collect();
    let mut moved: HashMap<usize, usize> = HashMap::new();
    for (from, to) in moves {
        match renumbering_words.get(&from) {
            Some(words) => {
                editor.renumber_page(from, to, words)?;
                state::move_words(cache_dir, &language, from, to)?;
            }
            None => state::remove_words(cache_dir, &language, from),
        }
        state.pages.swap(from, to);
        moved.insert(from, to);
    }
    state.pages.truncate(remaining);

    // Index the new and reindexed pages.
    let mut incoming: Vec<(Option<usize>, FossickedData)> = Vec::new();
    for (page_number, page) in edits.updates {
        // The page may have been moved into a gap while it had no postings.
        let page_number = moved.get(&page_number).copied().unwrap_or(page_number);
        incoming.push((Some(page_number), page));
    }
    for page in edits.additions {
        incoming.push((None, page));
    }

    // Metadata field IDs are only ever appended to, so that the field IDs already
    // written into other chunks keep meaning what they meant.
    let mut new_fields: Vec<String> = Vec::new();
    for (_, page) in incoming.iter() {
        for field in page.fragment.data.meta.keys() {
            if !state.meta_fields.contains(field) && !new_fields.contains(field) {
                new_fields.push(field.clone());
            }
        }
    }
    new_fields.sort();
    state.meta_fields.extend(new_fields);

    let mut next_page_number = state.pages.len();
    let mut placed: Vec<(usize, FossickedData)> = Vec::with_capacity(incoming.len());
    for (page_number, mut page) in incoming {
        let page_number = page_number.unwrap_or_else(|| {
            let page_number = next_page_number;
            next_page_number += 1;
            page_number
        });
        page.fragment.page_number = page_number;
        placed.push((page_number, page));
    }

    let processed: Vec<ProcessedPage> = placed
        .into_par_iter()
        .map(|(page_number, page)| {
            let source = page
                .source_path
                .as_ref()
                .map(|path| relative_path(path))
                .unwrap_or_default();
            let filters = filters_to_state(&page.fragment.data.filters);
            let sorts = sorts_to_state(&page.sort);
            let result = process_page(page, &state.meta_fields, &language);
            let words: Vec<String> = result.word_map.keys().cloned().collect();
            ProcessedPage {
                page_number,
                source,
                filters,
                sorts,
                words,
                result,
            }
        })
        .collect();

    editor.preload(processed.iter().flat_map(|page| page.words.iter()))?;

    let mut writes: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    for page in processed {
        let ProcessedPage {
            page_number,
            source,
            filters,
            sorts,
            words,
            result,
        } = page;

        state::write_words(cache_dir, &language, page_number, &words)?;
        editor.add_page(result.word_map)?;

        // Fragments are named by a hash of their contents, so a page whose content
        // didn't change keeps the file it already has.
        let (fragment_hash, is_new) = assign_fragment_hash(
            &mut fragment_hashes,
            &result.encoded_page.full_hash,
            &language,
        );
        if is_new {
            writes.push((
                fragment_path(&options.bundle_output, &fragment_hash),
                result.encoded_page.encoded_data.into_bytes(),
            ));
        }

        let page_state = PageState {
            source,
            fragment_hash: fragment_hash.clone(),
            full_fragment_hash: result.encoded_page.full_hash.clone(),
            word_count: result.encoded_page.word_count as u32,
            filters,
            sorts,
        };

        if page_number < state.pages.len() {
            let previous = std::mem::replace(&mut state.pages[page_number], page_state);
            if previous.fragment_hash != fragment_hash {
                stale.push(fragment_path(
                    &options.bundle_output,
                    &previous.fragment_hash,
                ));
            }
        } else {
            state.pages.push(page_state);
        }
    }

    let flushed = editor.flush(&language)?;
    state.chunks = flushed.chunks;
    stale.extend(flushed.stale);
    writes.extend(flushed.writes);

    Ok(AppliedEdits {
        writes,
        stale,
        chunks_rewritten: flushed.rewritten,
    })
}

/// Read the word lists of several pages at once.
fn read_page_words(
    cache_dir: &Path,
    language: &str,
    pages: impl Iterator<Item = usize>,
) -> Result<Vec<(usize, Vec<String>)>> {
    pages
        .collect::<Vec<_>>()
        .into_par_iter()
        .map(|page_number| {
            state::read_words(cache_dir, language, page_number).map(|words| (page_number, words))
        })
        .collect()
}

struct ProcessedPage {
    page_number: usize,
    source: String,
    filters: Vec<FilterState>,
    sorts: Vec<SortState>,
    words: Vec<String>,
    result: crate::index::PageProcessingResult,
}

fn fragment_path(bundle_output: &Path, hash: &str) -> PathBuf {
    bundle_output
        .join("fragment")
        .join(format!("{hash}.pf_fragment"))
}

/// Name a fragment file, lengthening the hash until it stops colliding with a
/// different page's. Two pages with the same contents share one file.
fn assign_fragment_hash(
    taken: &mut HashMap<String, String>,
    full_hash: &str,
    language: &str,
) -> (String, bool) {
    let mut length = language.len() + 8;
    while length < full_hash.len() {
        let short = &full_hash[0..=length];
        match taken.get(short) {
            Some(existing) if existing == full_hash => return (short.to_string(), false),
            Some(_) => length += 1,
            None => {
                taken.insert(short.to_string(), full_hash.to_string());
                return (short.to_string(), true);
            }
        }
    }
    taken.insert(full_hash.to_string(), full_hash.to_string());
    (full_hash.to_string(), true)
}

/// A chunk ready to be named and written: what it holds, its bytes, and the hash
/// of those bytes before it is shortened into a filename.
type EncodedChunk = (ChunkState, Vec<u8>, String);

struct FlushedChunks {
    chunks: Vec<ChunkState>,
    writes: Vec<(PathBuf, Vec<u8>)>,
    stale: Vec<PathBuf>,
    rewritten: usize,
}

/// Edits the word index chunks of one language, reading in only the chunks that
/// the pages being changed actually reach.
struct ChunkEditor<'a> {
    options: &'a SearchOptions,
    chunks: Vec<ChunkState>,
    loaded: HashMap<usize, Vec<PackedWord>>,
    dirty: HashSet<usize>,
}

impl<'a> ChunkEditor<'a> {
    fn new(options: &'a SearchOptions, chunks: &[ChunkState]) -> Self {
        Self {
            options,
            chunks: chunks.to_vec(),
            loaded: HashMap::new(),
            dirty: HashSet::new(),
        }
    }

    /// The chunk a word belongs in: the first whose words don't all sort before it,
    /// falling back to the last chunk for a word that sorts past everything indexed.
    fn chunk_for_word(&self, word: &str) -> Option<usize> {
        if self.chunks.is_empty() {
            return None;
        }
        let index = self
            .chunks
            .partition_point(|chunk| chunk.last_word.as_str() < word);
        Some(index.min(self.chunks.len() - 1))
    }

    /// Read in every chunk holding one of these words, together.
    ///
    /// Reading a chunk means decompressing and decoding it, which is most of the
    /// work an incremental run does, so the chunks a run will need are worked out
    /// up front and read in parallel rather than one at a time as they come up.
    fn preload<'w>(&mut self, words: impl Iterator<Item = &'w String>) -> Result<()> {
        let mut wanted: Vec<usize> = words
            .filter_map(|word| self.chunk_for_word(word))
            .filter(|index| !self.loaded.contains_key(index))
            .collect();
        wanted.sort_unstable();
        wanted.dedup();

        let loaded: Vec<(usize, Vec<PackedWord>)> = wanted
            .into_par_iter()
            .map(|index| {
                chunks::read_chunk(&self.options.bundle_output, &self.chunks[index].hash)
                    .map(|words| (index, words))
            })
            .collect::<Result<_>>()?;
        self.loaded.extend(loaded);

        Ok(())
    }

    fn load(&mut self, index: usize) -> Result<&mut Vec<PackedWord>> {
        if !self.loaded.contains_key(&index) {
            let words = chunks::read_chunk(&self.options.bundle_output, &self.chunks[index].hash)?;
            self.loaded.insert(index, words);
        }
        Ok(self.loaded.get_mut(&index).expect("just loaded"))
    }

    fn remove_page(&mut self, page_number: usize, words: &[String]) -> Result<()> {
        for word in words {
            let Some(index) = self.chunk_for_word(word) else {
                continue;
            };
            let chunk = self.load(index)?;
            let Ok(position) = chunk.binary_search_by(|held| held.word.as_str().cmp(word)) else {
                continue;
            };
            chunks::remove_page_from_word(&mut chunk[position], page_number);
            if chunks::word_is_empty(&chunk[position]) {
                chunk.remove(position);
            }
            self.dirty.insert(index);
        }
        Ok(())
    }

    fn renumber_page(&mut self, from: usize, to: usize, words: &[String]) -> Result<()> {
        for word in words {
            let Some(index) = self.chunk_for_word(word) else {
                continue;
            };
            let chunk = self.load(index)?;
            let Ok(position) = chunk.binary_search_by(|held| held.word.as_str().cmp(word)) else {
                continue;
            };
            chunks::renumber_page_in_word(&mut chunk[position], from, to);
            self.dirty.insert(index);
        }
        Ok(())
    }

    fn add_page(&mut self, word_map: hashbrown::HashMap<String, PackedWord>) -> Result<()> {
        let mut words: Vec<PackedWord> = word_map.into_values().collect();
        words.sort_by(|a, b| a.word.cmp(&b.word));

        for word in words {
            match self.chunk_for_word(&word.word) {
                Some(index) => {
                    let chunk = self.load(index)?;
                    match chunk.binary_search_by(|held| held.word.cmp(&word.word)) {
                        Ok(position) => chunks::merge_word(&mut chunk[position], word),
                        Err(position) => chunk.insert(position, word),
                    }
                    self.dirty.insert(index);
                }
                None => {
                    // The first page of a new language: start it a chunk to live in.
                    self.chunks.push(ChunkState {
                        first_word: word.word.clone(),
                        last_word: word.word.clone(),
                        hash: String::new(),
                        size: 0,
                    });
                    let index = self.chunks.len() - 1;
                    self.loaded.insert(index, vec![word]);
                    self.dirty.insert(index);
                }
            }
        }
        Ok(())
    }

    /// Re-encode the chunks that changed, splitting any that outgrew their size.
    fn flush(self, language: &str) -> Result<FlushedChunks> {
        let ChunkEditor {
            options,
            chunks,
            mut loaded,
            dirty,
        } = self;

        let chunk_size = options.index_chunk_size;
        let mut dirty: Vec<usize> = dirty.into_iter().collect();
        dirty.sort_unstable();

        // Split as needed, and encode every piece.
        let pieces: Vec<(usize, Vec<Vec<PackedWord>>)> = dirty
            .iter()
            .map(|index| {
                let words = loaded.remove(index).expect("dirty chunks are loaded");
                let size = chunks::chunk_size(&words);
                let split = if size > chunk_size * CHUNK_SPLIT_FACTOR {
                    chunk_words(words, chunk_size)
                } else if words.is_empty() {
                    Vec::new()
                } else {
                    vec![words]
                };
                (*index, split)
            })
            .collect();

        let encoded: Vec<(usize, Vec<EncodedChunk>)> = pieces
            .into_par_iter()
            .map(|(index, split)| {
                let built = split
                    .into_iter()
                    .map(|words| {
                        let bytes = chunks::encode_chunk(&words);
                        let hash = format!("{}_{}", language, full_hash(&bytes));
                        (
                            ChunkState {
                                first_word: words
                                    .first()
                                    .map(|w| w.word.clone())
                                    .unwrap_or_default(),
                                last_word: words.last().map(|w| w.word.clone()).unwrap_or_default(),
                                hash: String::new(),
                                size: chunks::chunk_size(&words) as u64,
                            },
                            bytes,
                            hash,
                        )
                    })
                    .collect();
                (index, built)
            })
            .collect();

        // Name each rewritten chunk, keeping clear of the names already in use.
        let mut taken: HashSet<String> = chunks
            .iter()
            .enumerate()
            .filter(|(index, _)| !dirty.contains(index))
            .map(|(_, chunk)| chunk.hash.clone())
            .collect();

        let mut replacements: HashMap<usize, Vec<(ChunkState, Vec<u8>)>> = HashMap::new();
        let mut writes = Vec::new();
        let mut rewritten = 0;
        for (index, built) in encoded {
            let mut named = Vec::with_capacity(built.len());
            for (mut chunk, bytes, hash) in built {
                let mut length = language.len() + 8;
                let short = loop {
                    if length >= hash.len() {
                        break hash.clone();
                    }
                    let short = hash[0..=length].to_string();
                    if !taken.contains(&short) {
                        break short;
                    }
                    length += 1;
                };
                taken.insert(short.clone());
                chunk.hash = short;
                writes.push((
                    chunks::chunk_path(&options.bundle_output, &chunk.hash),
                    bytes,
                ));
                rewritten += 1;
                named.push((chunk, Vec::new()));
            }
            replacements.insert(index, named);
        }

        // Rebuild the chunk list in word order, with each rewritten chunk replaced
        // by whatever it was split into.
        let mut rebuilt: Vec<ChunkState> = Vec::with_capacity(chunks.len());
        let mut stale: Vec<PathBuf> = Vec::new();
        for (index, chunk) in chunks.into_iter().enumerate() {
            match replacements.remove(&index) {
                Some(pieces) => {
                    let still_used = pieces.iter().any(|(piece, _)| piece.hash == chunk.hash);
                    if !chunk.hash.is_empty() && !still_used {
                        stale.push(chunks::chunk_path(&options.bundle_output, &chunk.hash));
                    }
                    rebuilt.extend(pieces.into_iter().map(|(piece, _)| piece));
                }
                None => rebuilt.push(chunk),
            }
        }

        Ok(FlushedChunks {
            chunks: rebuilt,
            writes,
            stale,
            rewritten,
        })
    }
}

struct RebuiltMetadata {
    writes: Vec<(PathBuf, Vec<u8>)>,
    stale: Vec<PathBuf>,
}

/// Rebuild everything that describes a language as a whole: its filters, its sort
/// orders, and the metadata file tying the bundle together.
fn rebuild_metadata(options: &SearchOptions, state: &mut LanguageState) -> Result<RebuiltMetadata> {
    let language = state.language.clone();

    let mut filter_map: HashMap<String, HashMap<String, Vec<usize>>> = HashMap::new();
    for (page_number, page) in state.pages.iter().enumerate() {
        for filter in page.filters.iter() {
            for value in filter.values.iter() {
                filter_map
                    .entry(filter.filter.clone())
                    .or_default()
                    .entry(value.clone())
                    .or_default()
                    .push(page_number);
            }
        }
    }
    let filter_map: hashbrown::HashMap<String, hashbrown::HashMap<String, Vec<usize>>> = filter_map
        .into_iter()
        .map(|(filter, values)| (filter, values.into_iter().collect()))
        .collect();
    let (filter_indexes, filters) = build_filter_indexes(filter_map, &language);

    let page_sorts: Vec<(usize, BTreeMap<String, String>)> = state
        .pages
        .iter()
        .enumerate()
        .map(|(page_number, page)| {
            (
                page_number,
                page.sorts
                    .iter()
                    .map(|sort| (sort.sort.clone(), sort.value.clone()))
                    .collect(),
            )
        })
        .collect();
    let page_sorts: Vec<(usize, &BTreeMap<String, String>)> = page_sorts
        .iter()
        .map(|(page_number, sorts)| (*page_number, sorts))
        .collect();
    let sorts = build_sorts(&page_sorts, options);

    let mut index_chunks: Vec<MetaChunk> = state
        .chunks
        .iter()
        .map(|chunk| MetaChunk {
            from: chunk.first_word.clone(),
            to: chunk.last_word.clone(),
            hash: chunk.hash.clone(),
        })
        .collect();
    trim_chunk_ranges(&mut index_chunks);

    let filter_hashes: Vec<String> = filters.iter().map(|filter| filter.hash.clone()).collect();

    let meta = MetaIndex {
        version: options.version.into(),
        pages: state
            .pages
            .iter()
            .map(|page| MetaPage {
                hash: page.fragment_hash.clone(),
                word_count: page.word_count,
            })
            .collect(),
        index_chunks,
        filters,
        sorts,
        meta_fields: state.meta_fields.clone(),
    };

    let mut encoded: Vec<u8> = Vec::new();
    let _ = minicbor::encode::<MetaIndex, &mut Vec<u8>>(meta, encoded.as_mut());
    let meta_hash = format!(
        "{}_{}",
        language,
        &full_hash(&encoded)[0..=(language.len() + 7)]
    );

    let mut writes = vec![(
        options
            .bundle_output
            .join(format!("pagefind.{meta_hash}.pf_meta")),
        encoded,
    )];
    let mut stale = Vec::new();

    for (hash, contents) in filter_indexes {
        writes.push((filter_path(&options.bundle_output, &hash), contents));
    }
    for hash in state.filter_hashes.iter() {
        if !filter_hashes.contains(hash) {
            stale.push(filter_path(&options.bundle_output, hash));
        }
    }
    if !state.meta_hash.is_empty() && state.meta_hash != meta_hash {
        stale.push(
            options
                .bundle_output
                .join(format!("pagefind.{}.pf_meta", state.meta_hash)),
        );
    }

    state.meta_hash = meta_hash;
    state.filter_hashes = filter_hashes;

    Ok(RebuiltMetadata { writes, stale })
}

fn filter_path(bundle_output: &Path, hash: &str) -> PathBuf {
    bundle_output
        .join("filter")
        .join(format!("{hash}.pf_filter"))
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

fn collect_files(options: &SearchOptions) -> Result<Vec<FileEntry>> {
    let Ok(glob) = Glob::new(&options.glob) else {
        bail!(
            "Error: Provided glob \"{}\" did not parse as a valid glob.",
            options.glob
        );
    };

    Ok(glob
        .walk(&options.site_source)
        .filter_map(Result::ok)
        .map(|entry| entry.into_path())
        .map(|path| {
            let relative = path
                .strip_prefix(&options.site_source)
                .unwrap_or(&path)
                .to_path_buf();
            let (size, modified) = file_stamp(&path);
            FileEntry {
                path,
                relative: relative_path(&relative),
                size,
                modified,
            }
        })
        .collect())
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
