use minicbor::Encode;

/// The word index chunks in `pagefind/index/`

/// A single word index chunk: `pagefind/index/*.pf_index`
#[derive(Encode)]
pub struct WordIndex {
    #[n(0)]
    pub words: Vec<PackedWord>,
}

/// A single word as an inverse index of all locations on the site
#[derive(Encode, Clone, Debug)]
pub struct PackedWord {
    #[n(0)]
    pub word: String,
    #[n(1)]
    pub pages: Vec<PackedPage>,
    #[n(2)]
    pub additional_variants: Vec<PackedVariant>,
}

/// A variant of a word with different diacritics (e.g., "café" vs "cafe")
#[derive(Encode, Clone, Debug)]
pub struct PackedVariant {
    #[n(0)]
    pub form: String,
    #[n(1)]
    pub pages: Vec<PackedPage>,
}

/// A set of locations on a given page
#[derive(Encode, Clone, Debug)]
pub struct PackedPage {
    #[n(0)]
    pub page_number: usize, // Won't exceed u32 but saves us some into()s
    #[n(1)]
    pub locs: Vec<i32>,
    #[n(2)]
    pub meta_locs: Vec<i32>,
}

/// How much of a chunk's budget a word takes up.
///
/// Chunks are sized by how many locations they hold rather than by their encoded
/// size, so this is the one place that accounting lives.
pub fn word_size(word: &PackedWord) -> usize {
    word.pages
        .iter()
        .map(|p| p.locs.len() + p.meta_locs.len() + 1)
        .sum()
}

/// Delta encode a chunk's page numbers and serialise it, ready to be written.
///
/// Takes the words by value: the delta encoding is applied in place, so a chunk is
/// never copied on its way out.
pub fn encode_chunk(mut words: Vec<PackedWord>) -> Vec<u8> {
    for word in words.iter_mut() {
        delta_pages(&mut word.pages);
        for variant in word.additional_variants.iter_mut() {
            delta_pages(&mut variant.pages);
        }
    }

    let mut encoded: Vec<u8> = Vec::new();
    let _ = minicbor::encode::<WordIndex, &mut Vec<u8>>(WordIndex { words }, encoded.as_mut());
    encoded
}

fn delta_pages(pages: &mut [PackedPage]) {
    let mut last_page: usize = 0;
    for page in pages.iter_mut() {
        let delta = page.page_number - last_page;
        last_page = page.page_number;
        page.page_number = delta;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_size_counts_every_location_and_the_page_itself() {
        let word = PackedWord {
            word: "apple".into(),
            pages: vec![
                PackedPage {
                    page_number: 0,
                    locs: vec![1, 2, 3],
                    meta_locs: vec![],
                },
                PackedPage {
                    page_number: 4,
                    locs: vec![1],
                    meta_locs: vec![-1, 0],
                },
            ],
            additional_variants: vec![],
        };
        assert_eq!(word_size(&word), 4 + 4);
    }
}
