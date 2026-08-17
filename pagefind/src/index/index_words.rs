use minicbor::{Decode, Encode};

/// The word index chunks in `pagefind/index/`

/// A single word index chunk: `pagefind/index/*.pf_index`
///
/// These types are decodable as well as encodable so that a chunk written by an
/// earlier run can be read back and edited, rather than rebuilt from the pages it
/// was built from.
#[derive(Encode, Decode)]
pub struct WordIndex {
    #[n(0)]
    pub words: Vec<PackedWord>,
}

/// A single word as an inverse index of all locations on the site
#[derive(Encode, Decode, Clone, Debug)]
pub struct PackedWord {
    #[n(0)]
    pub word: String,
    #[n(1)]
    pub pages: Vec<PackedPage>,
    #[n(2)]
    pub additional_variants: Vec<PackedVariant>,
}

/// A variant of a word with different diacritics (e.g., "café" vs "cafe")
#[derive(Encode, Decode, Clone, Debug)]
pub struct PackedVariant {
    #[n(0)]
    pub form: String,
    #[n(1)]
    pub pages: Vec<PackedPage>,
}

/// A set of locations on a given page
#[derive(Encode, Decode, Clone, Debug)]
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

pub fn chunk_size(words: &[PackedWord]) -> usize {
    words.iter().map(word_size).sum()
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

/// Read a chunk back, undoing the delta encoding so the words carry real page
/// numbers again.
pub fn decode_chunk(bytes: &[u8]) -> Result<Vec<PackedWord>, minicbor::decode::Error> {
    let mut index: WordIndex = minicbor::decode(bytes)?;

    for word in index.words.iter_mut() {
        undelta_pages(&mut word.pages);
        for variant in word.additional_variants.iter_mut() {
            undelta_pages(&mut variant.pages);
        }
    }

    Ok(index.words)
}

fn delta_pages(pages: &mut [PackedPage]) {
    let mut last_page: usize = 0;
    for page in pages.iter_mut() {
        let delta = page.page_number - last_page;
        last_page = page.page_number;
        page.page_number = delta;
    }
}

fn undelta_pages(pages: &mut [PackedPage]) {
    let mut last_page = 0;
    for page in pages.iter_mut() {
        last_page += page.page_number;
        page.page_number = last_page;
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

    #[test]
    fn a_chunk_round_trips() {
        let words = vec![
            PackedWord {
                word: "apple".into(),
                pages: vec![
                    PackedPage {
                        page_number: 0,
                        locs: vec![-25, 4, 9],
                        meta_locs: vec![],
                    },
                    PackedPage {
                        page_number: 90,
                        locs: vec![3],
                        meta_locs: vec![-1, 0],
                    },
                ],
                additional_variants: vec![PackedVariant {
                    form: "Apple".into(),
                    pages: vec![PackedPage {
                        page_number: 12,
                        locs: vec![7],
                        meta_locs: vec![],
                    }],
                }],
            },
            PackedWord {
                word: "banana".into(),
                pages: vec![PackedPage {
                    page_number: 3,
                    locs: vec![1],
                    meta_locs: vec![],
                }],
                additional_variants: vec![],
            },
        ];

        let decoded = decode_chunk(&encode_chunk(words.clone())).unwrap();

        assert_eq!(decoded.len(), words.len());
        for (decoded, original) in decoded.iter().zip(words.iter()) {
            assert_eq!(decoded.word, original.word);
            assert_eq!(
                decoded
                    .pages
                    .iter()
                    .map(|p| p.page_number)
                    .collect::<Vec<_>>(),
                original
                    .pages
                    .iter()
                    .map(|p| p.page_number)
                    .collect::<Vec<_>>()
            );
            assert_eq!(decoded.pages[0].locs, original.pages[0].locs);
            for (decoded, original) in decoded
                .additional_variants
                .iter()
                .zip(original.additional_variants.iter())
            {
                assert_eq!(decoded.form, original.form);
                assert_eq!(
                    decoded
                        .pages
                        .iter()
                        .map(|p| p.page_number)
                        .collect::<Vec<_>>(),
                    original
                        .pages
                        .iter()
                        .map(|p| p.page_number)
                        .collect::<Vec<_>>()
                );
            }
        }
    }
}
