//! The files a build read, recorded for the next run.
//!
//! A full build reads every page of a site and writes a whole bundle, which is the
//! right thing for a site that is built from scratch anyway. A site that is rebuilt
//! continuously — a live wiki, a docs site behind a CMS — instead changes a handful
//! of pages per build, and pays for the whole site every time.
//!
//! With a cache directory configured, a build writes down the files it read and
//! what they looked like, which is what a later run compares against to work out
//! what it has to read again.
//!
//! Everything here lives in the cache directory, never in the search bundle. The
//! cache is only ever an optimisation, and deleting it costs one full build.

use std::path::Path;

use anyhow::{bail, Result};
use path_slash::PathExt as _;

use crate::fossick::FossickedData;
use crate::SearchOptions;

mod state;

#[cfg(test)]
mod tests;

use state::{CacheState, SourceState};

/// Record what a full build read, so the next run can tell what changed.
///
/// Errors are the caller's to log and otherwise ignore: a cache that couldn't be
/// written only means the next run does the same full build again.
pub(crate) fn save_full_build(
    options: &SearchOptions,
    fossicked_pages: &[FossickedData],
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

    let mut cache = CacheState::new(options);
    for page in fossicked_pages {
        let Some(source) = page.source_path.as_ref() else {
            continue;
        };
        let (size, modified) = file_stamp(&options.site_source.join(source));
        cache.sources.push(SourceState {
            path: relative_path(source),
            size,
            modified,
        });
    }

    cache.write(cache_dir)?;

    Ok(())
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
