//! Tests for the state a build records.

use std::path::PathBuf;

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
