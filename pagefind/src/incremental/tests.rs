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
