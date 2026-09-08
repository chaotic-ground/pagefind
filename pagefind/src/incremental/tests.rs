//! Tests for incremental indexing.
//!
//! The bar these hold the incremental path to is that its bundle answers every
//! search the same way a full build's does. Comparing the files themselves would
//! be both too strict and too weak: page numbers and chunk boundaries legitimately
//! differ between the two, while matching bytes would say nothing about what a
//! search finds. So each bundle is read back into what it means — for every word,
//! which pages hold it and where — and those are compared.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;

use crate::index::index_filter::FilterIndex;
use crate::index::index_metadata::MetaIndex;
use crate::options::PagefindInboundConfig;
use crate::{SearchOptions, SearchState};

use super::state::{self, CacheState};
use super::{chunks, try_incremental_build};

/// Where a word appears in a page's metadata, by field name.
///
/// The encoded form addresses fields by position in the index-wide list of field
/// names, and an incremental run appends new names to that list rather than
/// re-sorting it — which would change the meaning of every field ID already
/// written. So the positions are resolved to names before comparing.
type MetaLocations = Vec<(String, Vec<u32>)>;

fn meta_locations(locs: &[i32], meta_fields: &[String]) -> MetaLocations {
    let mut resolved: MetaLocations = Vec::new();
    let mut position = 0;
    for loc in locs {
        if *loc < 0 {
            let field = meta_fields
                .get((-loc - 1) as usize)
                .cloned()
                .unwrap_or_else(|| format!("<unknown field {loc}>"));
            resolved.push((field, Vec::new()));
            position = 0;
        } else {
            position += loc;
            resolved
                .last_mut()
                .expect("a field marker comes before any position")
                .1
                .push(position as u32);
        }
    }
    resolved
}

/// Where a word appears on one page: its locations in the content, and in the
/// page's metadata.
type WordOnPage = (Vec<i32>, MetaLocations);

/// A bundle as a set of answers, independent of how it happens to be laid out.
#[derive(Debug, PartialEq, Eq)]
struct BundleContents {
    /// language -> word -> page url -> where the word appears on that page
    words: BTreeMap<String, BTreeMap<String, BTreeMap<String, WordOnPage>>>,
    /// language -> the urls of every indexed page
    pages: BTreeMap<String, Vec<String>>,
    /// language -> filter -> value -> page urls
    filters: BTreeMap<String, BTreeMap<String, BTreeMap<String, Vec<String>>>>,
    /// language -> sort key -> page urls, in sorted order
    sorts: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    /// language -> metadata field names, as a set
    meta_fields: BTreeMap<String, Vec<String>>,
}

fn ungzip(path: &Path) -> Vec<u8> {
    let compressed = std::fs::read(path).unwrap_or_else(|e| panic!("reading {path:?}: {e}"));
    let mut decoder = GzDecoder::new(&compressed[..]);
    let mut bytes = Vec::new();
    decoder
        .read_to_end(&mut bytes)
        .unwrap_or_else(|e| panic!("decompressing {path:?}: {e}"));
    assert!(
        bytes.starts_with(b"pagefind_dcd"),
        "{path:?} lost its magic"
    );
    bytes.split_off("pagefind_dcd".len())
}

fn read_bundle(outdir: &Path) -> BundleContents {
    let entry: serde_json::Value =
        serde_json::from_slice(&std::fs::read(outdir.join("pagefind-entry.json")).unwrap())
            .unwrap();

    let mut contents = BundleContents {
        words: BTreeMap::new(),
        pages: BTreeMap::new(),
        filters: BTreeMap::new(),
        sorts: BTreeMap::new(),
        meta_fields: BTreeMap::new(),
    };

    for (language, meta) in entry["languages"].as_object().unwrap() {
        let hash = meta["hash"].as_str().unwrap();
        let meta_bytes = ungzip(&outdir.join(format!("pagefind.{hash}.pf_meta")));
        let meta: MetaIndex = minicbor::decode(&meta_bytes).unwrap();

        // Page numbers are positions, and the same page can sit at a different
        // position in two builds, so everything is keyed by URL instead.
        let urls: Vec<String> = meta
            .pages
            .iter()
            .map(|page| {
                let fragment = ungzip(
                    &outdir
                        .join("fragment")
                        .join(format!("{}.pf_fragment", page.hash)),
                );
                let fragment: serde_json::Value = serde_json::from_slice(&fragment).unwrap();
                fragment["url"].as_str().unwrap().to_string()
            })
            .collect();

        assert_eq!(
            meta.pages.len(),
            entry["languages"][language]["page_count"].as_u64().unwrap() as usize,
            "the page count in the entry file should match the metadata"
        );

        let mut words: BTreeMap<String, BTreeMap<String, WordOnPage>> = BTreeMap::new();
        for chunk in meta.index_chunks.iter() {
            for word in chunks::read_chunk(outdir, &chunk.hash).unwrap() {
                let entries = words.entry(word.word.clone()).or_default();
                for page in word.pages.iter() {
                    entries.insert(
                        urls[page.page_number].clone(),
                        (
                            page.locs.clone(),
                            meta_locations(&page.meta_locs, &meta.meta_fields),
                        ),
                    );
                }
                for variant in word.additional_variants.iter() {
                    let entries = words.entry(variant.form.clone()).or_default();
                    for page in variant.pages.iter() {
                        entries.insert(
                            urls[page.page_number].clone(),
                            (
                                page.locs.clone(),
                                meta_locations(&page.meta_locs, &meta.meta_fields),
                            ),
                        );
                    }
                }
            }
        }

        let mut filters: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
        for filter in meta.filters.iter() {
            let bytes = ungzip(
                &outdir
                    .join("filter")
                    .join(format!("{}.pf_filter", filter.hash)),
            );
            let index: FilterIndex = minicbor::decode(&bytes).unwrap();
            let values = filters.entry(index.filter.clone()).or_default();
            for value in index.values.iter() {
                let mut pages: Vec<String> =
                    value.pages.iter().map(|page| urls[*page].clone()).collect();
                pages.sort();
                values.insert(value.value.clone(), pages);
            }
        }

        let sorts = meta
            .sorts
            .iter()
            .map(|sort| {
                (
                    sort.sort.clone(),
                    sort.pages.iter().map(|page| urls[*page].clone()).collect(),
                )
            })
            .collect();

        let mut meta_fields = meta.meta_fields.clone();
        meta_fields.sort();

        contents.words.insert(language.clone(), words);
        let mut sorted_urls = urls.clone();
        sorted_urls.sort();
        contents.pages.insert(language.clone(), sorted_urls);
        contents.filters.insert(language.clone(), filters);
        contents.sorts.insert(language.clone(), sorts);
        contents.meta_fields.insert(language.clone(), meta_fields);
    }

    contents
}

struct TestSite {
    root: PathBuf,
}

impl TestSite {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "pagefind-incremental-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("site")).unwrap();
        Self { root }
    }

    fn site(&self) -> PathBuf {
        self.root.join("site")
    }

    fn write(&self, path: &str, body: &str) {
        self.write_html(
            path,
            &format!(
                "<!DOCTYPE html><html lang=\"en\"><head><title>{path}</title></head>\
                 <body><h1>{path}</h1><p>{body}</p></body></html>"
            ),
        );
    }

    fn write_page(&self, path: &str, language: &str, body: &str) {
        self.write_html(
            path,
            &format!(
                "<!DOCTYPE html><html lang=\"{language}\"><head><title>{path}</title></head>\
                 <body><h1>{path}</h1><p>{body}</p></body></html>"
            ),
        );
    }

    fn write_html(&self, path: &str, html: &str) {
        let full = self.site().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, html).unwrap();
        // Modification times can land in the same tick as the previous write on
        // coarse-grained filesystems, which would hide the change from the next run.
        bump_mtime(&self.site().join(path));
    }

    fn remove(&self, path: &str) {
        std::fs::remove_file(self.site().join(path)).unwrap();
    }

    fn options(&self, outdir: &str, cached: bool) -> SearchOptions {
        let mut config: PagefindInboundConfig =
            serde_json::from_str("{}").expect("All fields have serde defaults");
        config.site = self.site().to_string_lossy().to_string();
        config.output_path = Some(self.root.join(outdir).to_string_lossy().to_string());
        config.silent = true;
        if cached {
            config.cache_dir = Some(self.root.join("cache").to_string_lossy().to_string());
        }
        SearchOptions::load(config).unwrap()
    }
}

impl Drop for TestSite {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Nudge a file's modification time forward, so a change is never missed because
/// two writes shared a timestamp.
fn bump_mtime(path: &Path) {
    let metadata = std::fs::metadata(path).unwrap();
    let modified = metadata.modified().unwrap() + std::time::Duration::from_secs(2);
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(modified).unwrap();
}

fn read_cache(options: &SearchOptions) -> CacheState {
    let path = state::state_path(options.cache_dir.as_ref().unwrap());
    minicbor::decode(&std::fs::read(path).unwrap()).unwrap()
}

async fn full_build(options: &SearchOptions) {
    let mut state = SearchState::new(options.clone());
    state
        .fossick_many(options.site_source.clone(), options.glob.clone())
        .unwrap();
    state.build_indexes().await.unwrap();
    state.write_files(None).await;
    if options.cache_dir.is_some() {
        state.save_incremental_cache().unwrap();
    }
}

/// Build the site into `cached` incrementally, and into `reference` from scratch,
/// then require the two to answer the same.
async fn assert_matches_full_build(site: &TestSite) {
    let cached = site.options("cached", true);
    let summary = try_incremental_build(&cached)
        .await
        .expect("the incremental build should not fail")
        .expect("the build should have been done incrementally");

    let reference = site.options("reference", false);
    let _ = std::fs::remove_dir_all(&reference.bundle_output);
    full_build(&reference).await;

    let incremental = read_bundle(&cached.bundle_output);
    let full = read_bundle(&reference.bundle_output);

    for (language, words) in full.words.iter() {
        let incremental_words = incremental
            .words
            .get(language)
            .unwrap_or_else(|| panic!("the incremental bundle is missing the {language} index"));
        for (word, pages) in words.iter() {
            assert_eq!(
                incremental_words.get(word),
                Some(pages),
                "the pages indexed for {word:?} should match a full build's \
                 (added {}, updated {})",
                summary.added,
                summary.updated
            );
        }
    }

    assert_eq!(incremental, full, "the bundles should be equivalent");
}

#[tokio::test]
async fn a_word_that_sorts_outside_every_chunk() {
    let site = TestSite::new("out-of-range");
    for i in 0..6 {
        site.write(&format!("page-{i}.html"), &format!("middle mumble {i}"));
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    // Words before and after everything already indexed, which have to extend the
    // first and last chunks rather than land between two.
    site.write("page-0.html", "aardvark zymurgy middle");

    assert_matches_full_build(&site).await;
}

#[tokio::test]
async fn filters_sorts_and_metadata_are_rebuilt() {
    let site = TestSite::new("filters");
    for i in 0..8 {
        site.write_html(
            &format!("page-{i}.html"),
            &format!(
                "<!DOCTYPE html><html lang=\"en\"><head><title>Page {i}</title>\
                 <meta data-pagefind-meta=\"rank[content]\" content=\"{i}\"></head>\
                 <body><h1>Page {i}</h1>\
                 <p data-pagefind-filter=\"colour:{}\" data-pagefind-sort=\"weight:{i}\">\
                 filtered content {i}</p></body></html>",
                if i % 2 == 0 { "red" } else { "blue" }
            ),
        );
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    site.write_html(
        "page-3.html",
        "<!DOCTYPE html><html lang=\"en\"><head><title>Page 3</title>\
         <meta data-pagefind-meta=\"rank[content]\" content=\"30\"></head>\
         <body><h1>Page 3</h1>\
         <p data-pagefind-filter=\"colour:green\" data-pagefind-sort=\"weight:30\">\
         filtered content 3</p></body></html>",
    );

    assert_matches_full_build(&site).await;
}

#[tokio::test]
async fn a_new_metadata_field_is_added_to_the_index() {
    let site = TestSite::new("meta-fields");
    for i in 0..6 {
        site.write(&format!("page-{i}.html"), &format!("content {i}"));
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    // A field name no page carried before, which has to be appended to the
    // index-wide list without disturbing the field IDs already written.
    site.write_html(
        "page-2.html",
        "<!DOCTYPE html><html lang=\"en\"><head><title>Page 2</title>\
         <meta data-pagefind-meta=\"author[content]\" content=\"Ada Lovelace\"></head>\
         <body><h1>Page 2</h1><p>content 2</p></body></html>",
    );

    assert_matches_full_build(&site).await;
}

#[tokio::test]
async fn an_untouched_site_rewrites_nothing() {
    let site = TestSite::new("untouched");
    for i in 0..6 {
        site.write(&format!("page-{i}.html"), &format!("content {i}"));
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    let before = bundle_listing(&cached.bundle_output);
    let summary = try_incremental_build(&cached).await.unwrap().unwrap();
    assert_eq!(summary.added + summary.updated, 0);
    assert_eq!(
        before,
        bundle_listing(&cached.bundle_output),
        "a run with nothing to do should leave the bundle alone"
    );
}

#[tokio::test]
async fn a_changed_option_falls_back_to_a_full_build() {
    let site = TestSite::new("options");
    for i in 0..6 {
        site.write(&format!("page-{i}.html"), &format!("content {i}"));
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    let mut changed = site.options("cached", true);
    changed.keep_index_url = true;
    assert!(
        try_incremental_build(&changed).await.unwrap().is_none(),
        "changing an option that alters what is indexed should force a full build"
    );
}

#[tokio::test]
async fn a_mostly_rewritten_site_falls_back_to_a_full_build() {
    let site = TestSite::new("churn");
    for i in 0..6 {
        site.write(&format!("page-{i}.html"), &format!("content {i}"));
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    for i in 0..5 {
        site.write(&format!("page-{i}.html"), &format!("rewritten {i}"));
    }

    assert!(
        try_incremental_build(&cached).await.unwrap().is_none(),
        "a site that mostly changed should be indexed in full"
    );
}

#[tokio::test]
async fn a_missing_cache_falls_back_to_a_full_build() {
    let site = TestSite::new("no-cache");
    site.write("page-0.html", "content");

    let cached = site.options("cached", true);
    assert!(
        try_incremental_build(&cached).await.unwrap().is_none(),
        "the first run has no cache to build on"
    );
}

/// Every file in the bundle, with its size, for comparing two runs' output.
fn bundle_listing(outdir: &Path) -> BTreeMap<String, u64> {
    fn walk(dir: &Path, prefix: &str, listing: &mut BTreeMap<String, u64>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.filter_map(Result::ok) {
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                walk(&entry.path(), &format!("{name}/"), listing);
            } else {
                listing.insert(name, metadata.len());
            }
        }
    }

    let mut listing = BTreeMap::new();
    walk(outdir, "", &mut listing);
    listing
}

#[tokio::test]
async fn chunks_split_as_they_grow() {
    let site = TestSite::new("splitting");
    for i in 0..30 {
        site.write(&format!("page-{i}.html"), &format!("alpha beta gamma {i}"));
    }

    let mut cached = site.options("cached", true);
    // Small enough that the pages added below push chunks past their size and
    // force them to split.
    cached.index_chunk_size = 20;
    full_build(&cached).await;
    let chunks_before = std::fs::read_dir(cached.bundle_output.join("index"))
        .unwrap()
        .count();

    for i in 30..40 {
        site.write(
            &format!("page-{i}.html"),
            &format!("alpha beta gamma delta epsilon {i} more words to grow the chunks"),
        );
    }

    let summary = try_incremental_build(&cached).await.unwrap().unwrap();
    assert_eq!(summary.added, 10);

    let reference = site.options("reference", false);
    let mut reference = reference;
    reference.index_chunk_size = 20;
    let _ = std::fs::remove_dir_all(&reference.bundle_output);
    full_build(&reference).await;

    assert_eq!(
        read_bundle(&cached.bundle_output),
        read_bundle(&reference.bundle_output),
        "a split index should answer the same as a freshly built one"
    );
    assert!(
        chunks_before > 1,
        "the test should start with an index in several chunks"
    );
}

#[tokio::test]
async fn superseded_files_are_cleaned_up() {
    let site = TestSite::new("cleanup");
    for i in 0..6 {
        site.write(&format!("page-{i}.html"), &format!("content {i}"));
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    site.write("page-2.html", "entirely different content");
    try_incremental_build(&cached).await.unwrap().unwrap();

    let fragments = std::fs::read_dir(cached.bundle_output.join("fragment"))
        .unwrap()
        .count();
    assert_eq!(
        fragments, 6,
        "the fragment a rewritten page replaced should be gone"
    );

    let metas = std::fs::read_dir(&cached.bundle_output)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".pf_meta"))
        .count();
    assert_eq!(metas, 1, "the superseded metadata file should be gone");
}

#[tokio::test]
async fn a_bundle_that_no_longer_matches_the_cache_is_rebuilt() {
    let site = TestSite::new("bundle-gone");
    for i in 0..6 {
        site.write(&format!("page-{i}.html"), &format!("content {i}"));
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    // The bundle is what an incremental run edits, so a cache describing a bundle
    // that isn't there can't be built on.
    std::fs::remove_dir_all(&cached.bundle_output).unwrap();
    site.write("page-2.html", "content two, rewritten");

    assert!(
        try_incremental_build(&cached).await.unwrap().is_none(),
        "a missing bundle should be built from scratch"
    );
}

#[tokio::test]
async fn a_build_records_every_file_it_read() {
    let site = TestSite::new("records-sources");
    for i in 0..6 {
        site.write_page(&format!("page-{i}.html"), "en", &format!("content {i}"));
    }
    // A file that is read but contributes no page is still worth recording, or every
    // run would treat it as new and read it again.
    site.write_html(
        "empty.html",
        "<!DOCTYPE html><html lang=\"en\"><head></head><body></body></html>",
    );

    let options = site.options("bundle", true);
    full_build(&options).await;

    let cache = read_cache(&options);
    let mut paths: Vec<&str> = cache
        .sources
        .iter()
        .map(|source| source.path.as_str())
        .collect();
    paths.sort();
    assert_eq!(
        paths,
        vec![
            "empty.html",
            "page-0.html",
            "page-1.html",
            "page-2.html",
            "page-3.html",
            "page-4.html",
            "page-5.html"
        ]
    );

    for source in cache.sources.iter() {
        assert!(source.size > 0, "{} has no recorded size", source.path);
        assert!(
            source.modified > 0,
            "{} has no recorded modification time",
            source.path
        );
    }

    let empty = cache
        .sources
        .iter()
        .find(|source| source.path == "empty.html")
        .unwrap();
    assert!(
        empty.language.is_none() && empty.page.is_none(),
        "a file with nothing to index should be recorded as unindexed"
    );
}

#[tokio::test]
async fn a_build_records_where_every_page_ended_up() {
    let site = TestSite::new("records-pages");
    for i in 0..6 {
        site.write_page(
            &format!("page-{i}.html"),
            if i < 4 { "en" } else { "fr" },
            &format!("content {i}"),
        );
    }

    let options = site.options("bundle", true);
    full_build(&options).await;

    let cache = read_cache(&options);
    let mut languages: Vec<&str> = cache
        .languages
        .iter()
        .map(|language| language.language.as_str())
        .collect();
    languages.sort();
    assert_eq!(languages, vec!["en", "fr"]);

    for language in cache.languages.iter() {
        for (page_number, page) in language.pages.iter().enumerate() {
            // Every page's source points back at a file that was recorded, and at the
            // page number that file's record claims.
            let source = cache
                .sources
                .iter()
                .find(|source| source.path == page.source)
                .unwrap_or_else(|| panic!("{} has no recorded source", page.source));
            assert_eq!(source.language.as_deref(), Some(language.language.as_str()));
            assert_eq!(source.page, Some(page_number as u32));

            // And the words it contributed are on disk, ready to be read back.
            let words = state::words_path(
                options.cache_dir.as_ref().unwrap(),
                &language.language,
                page_number,
            );
            assert!(words.is_file(), "{} has no word list", page.source);
        }
    }
}

#[tokio::test]
async fn a_build_records_the_files_it_wrote() {
    let site = TestSite::new("records-bundle");
    for i in 0..6 {
        site.write_page(&format!("page-{i}.html"), "en", &format!("content {i}"));
    }

    let options = site.options("bundle", true);
    full_build(&options).await;

    let cache = read_cache(&options);
    for language in cache.languages.iter() {
        assert!(
            options
                .bundle_output
                .join(format!("pagefind.{}.pf_meta", language.meta_hash))
                .is_file(),
            "the recorded metadata file should be the one in the bundle"
        );

        assert!(!language.chunks.is_empty());
        for chunk in language.chunks.iter() {
            assert!(
                options
                    .bundle_output
                    .join("index")
                    .join(format!("{}.pf_index", chunk.hash))
                    .is_file(),
                "the recorded index chunks should be the ones in the bundle"
            );
            assert!(chunk.first_word <= chunk.last_word);
            assert!(chunk.size > 0);
        }

        for page in language.pages.iter() {
            assert!(
                options
                    .bundle_output
                    .join("fragment")
                    .join(format!("{}.pf_fragment", page.fragment_hash))
                    .is_file(),
                "the recorded fragments should be the ones in the bundle"
            );
            assert!(page.full_fragment_hash.starts_with(&page.fragment_hash));
        }
    }
}

#[tokio::test]
async fn a_build_records_the_language_pages_without_one_were_folded_into() {
    let site = TestSite::new("records-language");
    for i in 0..5 {
        site.write_page(&format!("page-{i}.html"), "de", &format!("content {i}"));
    }
    // No lang attribute at all, so this page is indexed as part of the site's main
    // language — which the next run has to fold it into the same way.
    site.write_html(
        "no-language.html",
        "<!DOCTYPE html><html><head><title>No language</title></head>\
         <body><h1>No language</h1><p>content</p></body></html>",
    );

    let options = site.options("bundle", true);
    full_build(&options).await;

    let cache = read_cache(&options);
    assert_eq!(cache.primary_language, "de");
    let folded = cache
        .sources
        .iter()
        .find(|source| source.path == "no-language.html")
        .unwrap();
    assert_eq!(folded.raw_language, "unknown");
    assert_eq!(folded.language.as_deref(), Some("de"));
}

#[tokio::test]
async fn updates_added_changed_and_deleted_pages() {
    let site = TestSite::new("mixed");
    for i in 0..12 {
        site.write(
            &format!("page-{i}.html"),
            &format!("shared words page {i} unique{i}"),
        );
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    site.write("page-3.html", "shared words page three rewritten entirely");
    site.write("page-12.html", "shared words page twelve is brand new");
    site.remove("page-7.html");

    assert_matches_full_build(&site).await;
}

#[tokio::test]
async fn removing_the_last_page_of_the_index() {
    let site = TestSite::new("remove-last");
    for i in 0..6 {
        site.write(&format!("page-{i}.html"), &format!("content number {i}"));
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    site.remove("page-5.html");

    assert_matches_full_build(&site).await;
}

#[tokio::test]
async fn pages_moving_between_languages() {
    let site = TestSite::new("languages");
    for i in 0..8 {
        site.write_html(
            &format!("page-{i}.html"),
            &format!(
                "<!DOCTYPE html><html lang=\"{}\"><head><title>Page {i}</title></head>\
                 <body><h1>Page {i}</h1><p>parlons content {i}</p></body></html>",
                if i < 6 { "en" } else { "fr" }
            ),
        );
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    // One page changes language, and the last page of the French index leaves it
    // entirely — which has to take the page out of one index and put it in another.
    site.write_html(
        "page-6.html",
        "<!DOCTYPE html><html lang=\"en\"><head><title>Page 6</title></head>\
         <body><h1>Page 6</h1><p>parlons content 6</p></body></html>",
    );

    assert_matches_full_build(&site).await;
}

#[tokio::test]
async fn a_language_leaving_the_index_entirely() {
    let site = TestSite::new("language-removed");
    for i in 0..8 {
        site.write_html(
            &format!("page-{i}.html"),
            &format!(
                "<!DOCTYPE html><html lang=\"{}\"><head><title>Page {i}</title></head>\
                 <body><h1>Page {i}</h1><p>content {i}</p></body></html>",
                if i < 7 { "en" } else { "de" }
            ),
        );
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    site.remove("page-7.html");

    assert_matches_full_build(&site).await;

    let entry: serde_json::Value = serde_json::from_slice(
        &std::fs::read(cached.bundle_output.join("pagefind-entry.json")).unwrap(),
    )
    .unwrap();
    assert!(
        entry["languages"]["de"].is_null(),
        "a language with no pages left should leave the bundle"
    );
}

#[tokio::test]
async fn many_runs_in_a_row_stay_correct() {
    let site = TestSite::new("repeated");
    for i in 0..40 {
        site.write(
            &format!("page-{i}.html"),
            &format!("content {i} common words"),
        );
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    // Each round edits, adds and removes, so the state has to survive being carried
    // forward — page numbers reused, chunks split, files replaced — many times over.
    for round in 0..10 {
        site.write(
            &format!("page-{}.html", round * 3),
            &format!("rewritten in round {round} with words unique-to-round-{round}"),
        );
        site.write(
            &format!("added-{round}.html"),
            &format!("added in round {round} common words"),
        );
        site.remove(&format!("page-{}.html", 39 - round));

        let summary = try_incremental_build(&cached)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("round {round} should have been incremental"));
        assert_eq!(summary.removed, 1, "round {round}");
    }

    assert_matches_full_build(&site).await;
}

#[tokio::test]
async fn a_page_that_can_no_longer_be_read_leaves_the_index() {
    let site = TestSite::new("unreadable");
    for i in 0..8 {
        site.write(&format!("page-{i}.html"), &format!("content {i}"));
    }

    let cached = site.options("cached", true);
    full_build(&cached).await;

    // Replacing the file with a directory makes reading it fail, standing in for
    // any file that was indexed once and can't be read now. Left in the index it
    // would come back as a second copy of the page on the following run.
    let path = site.site().join("page-4.html");
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();

    let summary = try_incremental_build(&cached).await.unwrap().unwrap();
    assert_eq!(
        summary.removed, 1,
        "the unreadable page should leave the index"
    );

    let bundle = read_bundle(&cached.bundle_output);
    assert!(
        !bundle.pages["en"].iter().any(|url| url.contains("page-4")),
        "the unreadable page should not still be searchable"
    );

    // And the run after it should not find a second copy of the page either.
    std::fs::remove_dir(&path).unwrap();
    site.write("page-4.html", "content 4 again");
    let summary = try_incremental_build(&cached).await.unwrap().unwrap();
    assert_eq!(summary.added, 1);

    let bundle = read_bundle(&cached.bundle_output);
    let copies = bundle.pages["en"]
        .iter()
        .filter(|url| url.contains("page-4"))
        .count();
    assert_eq!(copies, 1, "the page should be in the index exactly once");
}

#[tokio::test]
async fn a_bundle_describes_itself_consistently() {
    let site = TestSite::new("bundle-consistency");
    for i in 0..40 {
        site.write(
            &format!("page-{i}.html"),
            &format!("alpha beta gamma delta page {i} unique{i}"),
        );
    }

    let options = site.options("bundle", true);
    full_build(&options).await;

    let outdir = &options.bundle_output;
    let entry: serde_json::Value =
        serde_json::from_slice(&std::fs::read(outdir.join("pagefind-entry.json")).unwrap())
            .unwrap();

    for (language, language_meta) in entry["languages"].as_object().unwrap() {
        let hash = language_meta["hash"].as_str().unwrap();
        let meta: MetaIndex =
            minicbor::decode(&ungzip(&outdir.join(format!("pagefind.{hash}.pf_meta")))).unwrap();

        assert_eq!(
            meta.pages.len(),
            language_meta["page_count"].as_u64().unwrap() as usize,
            "[{language}] the entry file and the metadata should agree on the page count"
        );

        for page in meta.pages.iter() {
            let fragment = ungzip(
                &outdir
                    .join("fragment")
                    .join(format!("{}.pf_fragment", page.hash)),
            );
            let fragment: serde_json::Value = serde_json::from_slice(&fragment).unwrap();
            assert!(fragment["url"].as_str().is_some());
            assert_eq!(
                fragment["word_count"].as_u64().unwrap() as u32,
                page.word_count,
                "[{language}] a page's word count should match its fragment"
            );
        }

        assert!(!meta.index_chunks.is_empty());
        for chunk in meta.index_chunks.iter() {
            let words = chunks::read_chunk(outdir, &chunk.hash).unwrap();
            assert!(!words.is_empty(), "[{language}] an index chunk is empty");

            for word in words.iter() {
                // The search client fetches a chunk when the term it is looking for
                // falls in the chunk's published range, so every word in the chunk
                // has to fall in that range too.
                assert!(
                    word.word.as_str() >= chunk.from.as_str()
                        && word.word.as_str() <= chunk.to.as_str(),
                    "[{language}] {:?} is held in the chunk published as {:?}..{:?}",
                    word.word,
                    chunk.from,
                    chunk.to
                );

                // Page numbers come back as read: `decode_chunk` has already
                // undone the delta encoding they are stored with.
                let mut last_page = None;
                for page in word.pages.iter() {
                    assert!(
                        page.page_number < meta.pages.len(),
                        "[{language}] {:?} points at page {}, of {}",
                        word.word,
                        page.page_number,
                        meta.pages.len()
                    );
                    assert!(
                        last_page < Some(page.page_number),
                        "[{language}] {:?} lists its pages out of order",
                        word.word
                    );
                    last_page = Some(page.page_number);
                }
            }
        }
    }
}
