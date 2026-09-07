//! The state a build records for the next run to pick up.
//!
//! Everything here lives in the cache directory, never in the search bundle:
//! the bundle stays exactly what it was, and deleting the cache only costs the
//! next run a full rebuild.

use std::path::{Path, PathBuf};

use anyhow::Result;
use minicbor::{Decode, Encode};

use crate::{utils::full_hash, SearchOptions};

/// Bumped whenever the layout of the files in the cache directory changes.
/// A cache written by a different version is discarded rather than migrated.
pub(crate) const CACHE_FORMAT_VERSION: u32 = 1;

const STATE_FILE: &str = "pagefind-index-state.bin";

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
}

/// One file on the site, as the build found it.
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
    /// Modification time in nanoseconds, or 0 where the filesystem didn't report one.
    #[n(2)]
    pub(crate) modified: u64,
}

pub(crate) fn state_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(STATE_FILE)
}

impl CacheState {
    pub(crate) fn new(options: &SearchOptions) -> Self {
        Self {
            format_version: CACHE_FORMAT_VERSION,
            pagefind_version: options.version.to_string(),
            fingerprint: fingerprint(options),
            sources: Vec::new(),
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
