//! Tests for the state a build records.

use std::path::PathBuf;

use crate::index::index_metadata::MetaIndex;
use crate::options::PagefindInboundConfig;
use crate::{SearchOptions, SearchState};

use super::state::{self, CacheState};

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

    fn write(&self, path: &str, html: &str) {
        let full = self.site().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, html).unwrap();
    }

    fn write_html(&self, path: &str, html: &str) {
        self.write(path, html);
    }

    fn write_page(&self, path: &str, body: &str) {
        self.write(
            path,
            &format!(
                "<!DOCTYPE html><html lang=\"en\"><head><title>{path}</title></head>\
                 <body><h1>{path}</h1><p>{body}</p></body></html>"
            ),
        );
    }

    fn options(&self) -> SearchOptions {
        let mut config: PagefindInboundConfig =
            serde_json::from_str("{}").expect("All fields have serde defaults");
        config.site = self.site().to_string_lossy().to_string();
        config.output_path = Some(self.root.join("bundle").to_string_lossy().to_string());
        config.cache_dir = Some(self.root.join("cache").to_string_lossy().to_string());
        config.silent = true;
        SearchOptions::load(config).unwrap()
    }
}

impl Drop for TestSite {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn full_build(options: &SearchOptions) {
    let mut state = SearchState::new(options.clone());
    state
        .fossick_many(options.site_source.clone(), options.glob.clone())
        .unwrap();
    state.build_indexes().await.unwrap();
    state.write_files(None).await;
    state.save_incremental_cache().unwrap();
}

fn read_cache(options: &SearchOptions) -> CacheState {
    let path = state::state_path(options.cache_dir.as_ref().unwrap());
    minicbor::decode(&std::fs::read(path).unwrap()).unwrap()
}

#[tokio::test]
async fn a_build_records_every_file_it_read() {
    let site = TestSite::new("records-sources");
    for i in 0..6 {
        site.write_page(&format!("page-{i}.html"), &format!("content {i}"));
    }
    // A file that is read but contributes no page is still worth recording, or every
    // run would treat it as new and read it again.
    site.write(
        "empty.html",
        "<!DOCTYPE html><html lang=\"en\"><head></head><body></body></html>",
    );

    let options = site.options();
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
}

#[tokio::test]
async fn a_cache_is_only_reusable_by_the_build_that_would_write_it() {
    let site = TestSite::new("fingerprint");
    site.write_page("page.html", "content");

    let options = site.options();
    full_build(&options).await;
    let fingerprint = read_cache(&options).fingerprint;

    // Anything that changes what gets indexed has to make the cache unusable, or a
    // later run would mix two sets of indexing rules into one bundle.
    let mut changed = site.options();
    changed.keep_index_url = true;
    full_build(&changed).await;
    assert_ne!(fingerprint, read_cache(&changed).fingerprint);

    // Where nothing that matters changed, the cache stays usable.
    let mut same = site.options();
    same.write_playground = true;
    full_build(&same).await;
    assert_eq!(fingerprint, read_cache(&same).fingerprint);
}

#[tokio::test]
async fn a_build_records_where_every_page_ended_up() {
    let site = TestSite::new("records-pages");
    for i in 0..6 {
        site.write_html(
            &format!("page-{i}.html"),
            &format!(
                "<!DOCTYPE html><html lang=\"{}\"><head><title>Page {i}</title></head>\
                 <body><h1>Page {i}</h1><p>content {i}</p></body></html>",
                if i < 4 { "en" } else { "fr" }
            ),
        );
    }

    let options = site.options();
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
        site.write_page(&format!("page-{i}.html"), &format!("content {i}"));
    }

    let options = site.options();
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
        site.write_html(
            &format!("page-{i}.html"),
            &format!(
                "<!DOCTYPE html><html lang=\"de\"><head><title>Page {i}</title></head>\
                 <body><h1>Page {i}</h1><p>content {i}</p></body></html>"
            ),
        );
    }
    // No lang attribute at all, so this page is indexed as part of the site's main
    // language — which the next run has to fold it into the same way.
    site.write(
        "no-language.html",
        "<!DOCTYPE html><html><head><title>No language</title></head>\
         <body><h1>No language</h1><p>content</p></body></html>",
    );

    let options = site.options();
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

/// Read a bundle back out of the directory it was written to.
///
/// Everything a bundle says about itself is written by hand: hashes name files,
/// page numbers are positions, and chunk ranges say which words a chunk holds.
/// Reading it back is the only way to check those line up with each other, and it
/// is what a run that edits an existing bundle will have to do for real.
mod bundle {
    use std::io::Read;
    use std::path::Path;

    use flate2::read::GzDecoder;

    use crate::index::index_words::{decode_chunk, PackedWord};

    const MAGIC: &[u8] = b"pagefind_dcd";

    pub(super) fn ungzip(path: &Path) -> Vec<u8> {
        let compressed = std::fs::read(path).unwrap_or_else(|e| panic!("reading {path:?}: {e}"));
        let mut decoder = GzDecoder::new(&compressed[..]);
        let mut bytes = Vec::new();
        decoder
            .read_to_end(&mut bytes)
            .unwrap_or_else(|e| panic!("decompressing {path:?}: {e}"));
        assert!(bytes.starts_with(MAGIC), "{path:?} lost its magic");
        bytes.split_off(MAGIC.len())
    }

    pub(super) fn read_chunk(outdir: &Path, hash: &str) -> Vec<PackedWord> {
        let path = outdir.join("index").join(format!("{hash}.pf_index"));
        decode_chunk(&ungzip(&path)).unwrap_or_else(|e| panic!("decoding {path:?}: {e}"))
    }
}

#[tokio::test]
async fn a_bundle_describes_itself_consistently() {
    let site = TestSite::new("bundle-consistency");
    for i in 0..40 {
        site.write_page(
            &format!("page-{i}.html"),
            &format!("alpha beta gamma delta page {i} unique{i}"),
        );
    }

    let options = site.options();
    full_build(&options).await;

    let outdir = &options.bundle_output;
    let entry: serde_json::Value =
        serde_json::from_slice(&std::fs::read(outdir.join("pagefind-entry.json")).unwrap())
            .unwrap();

    for (language, language_meta) in entry["languages"].as_object().unwrap() {
        let hash = language_meta["hash"].as_str().unwrap();
        let meta: MetaIndex = minicbor::decode(&bundle::ungzip(
            &outdir.join(format!("pagefind.{hash}.pf_meta")),
        ))
        .unwrap();

        assert_eq!(
            meta.pages.len(),
            language_meta["page_count"].as_u64().unwrap() as usize,
            "[{language}] the entry file and the metadata should agree on the page count"
        );

        for page in meta.pages.iter() {
            let fragment = bundle::ungzip(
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
            let words = bundle::read_chunk(outdir, &chunk.hash);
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
