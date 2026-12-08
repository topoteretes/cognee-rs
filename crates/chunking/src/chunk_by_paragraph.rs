//! Paragraph-level text chunker.
//!
//! Batches sentences into paragraph-sized chunks, respecting a maximum token
//! count. Supports both batch mode (accumulate across paragraphs) and
//! non-batch mode (yield at each paragraph boundary).

use cognee_utils::NAMESPACE_OID;
use uuid::Uuid;

use crate::chunk_by_sentence::chunk_by_sentence;
use crate::cut_type::CutType;
use crate::token_counter::{RecountBudget, TokenCountMode, TokenCounter};

/// A paragraph-level chunk with metadata. Borrows text from the input.
#[derive(Debug, Clone)]
pub struct ParagraphChunk<'a> {
    /// The accumulated text, borrowed from the input.
    pub text: &'a str,
    /// Token count of the chunk.
    pub chunk_size: usize,
    /// Deterministic ID: uuid5(NAMESPACE_OID, text).
    pub chunk_id: Uuid,
    /// Paragraph IDs from the sentences that compose this chunk.
    pub paragraph_ids: Vec<Uuid>,
    /// Sequential chunk index.
    pub chunk_index: usize,
    /// How the chunk boundary was determined.
    pub cut_type: CutType,
}

/// Chunks text by paragraph, optionally batching across paragraph boundaries.
///
/// - `data`: input text
/// - `max_chunk_size`: maximum token count per chunk
/// - `batch_paragraphs`: if true, accumulates sentences across paragraph
///   boundaries until overflow. If false, yields at each paragraph boundary.
/// - `counter`: token counter implementation
/// - `mode`: how sizes are measured — see [`TokenCountMode`].
///
/// Under [`TokenCountMode::Span`] the accumulation decision still sums the
/// per-sentence sizes, which over-states the concatenated span by the merges
/// lost at each sentence boundary (~1 token per sentence). That error is in the
/// safe direction — it fills chunks slightly under the limit rather than over —
/// so it is left to drive the decision, while the `chunk_size` each chunk
/// *reports* is counted from the emitted slice and is exact. `chunk_by_row`
/// has always worked this way.
#[allow(
    clippy::expect_used,
    reason = "chunk_start invariants are upheld by the accumulation logic above each emit branch"
)]
pub fn chunk_by_paragraph<'a, C: TokenCounter>(
    data: &'a str,
    max_chunk_size: usize,
    batch_paragraphs: bool,
    counter: &C,
    mode: TokenCountMode,
) -> Vec<ParagraphChunk<'a>> {
    let sentences = chunk_by_sentence(data, Some(max_chunk_size), counter, mode);
    // Size of an emitted slice, in whichever unit `mode` reports.
    let emitted_size = |text: &str, accumulated: usize| match mode {
        TokenCountMode::PerWord => accumulated,
        TokenCountMode::Span => counter.count_tokens(text),
    };
    let mut result = Vec::new();
    let mut chunk_index: usize = 0;
    let mut paragraph_ids: Vec<Uuid> = Vec::new();
    let mut last_cut_type = CutType::SentenceCut;
    let mut current_chunk_size: usize = 0;
    // Track the byte range of the current chunk in `data`.
    let mut chunk_start: Option<usize> = None;
    let mut chunk_end: usize = 0;
    // Overflow re-count budget for the current chunk; reset whenever a chunk
    // is emitted. See [`crate::token_counter::RECOUNT_BUDGET_FACTOR`].
    let mut recount_budget = RecountBudget::default();

    for sentence in &sentences {
        let sent_start = sentence.text.as_ptr() as usize - data.as_ptr() as usize;
        let sent_end = sent_start + sentence.text.len();

        // What the accumulator would read once this sentence is taken in.
        let mut next_size = current_chunk_size + sentence.size;

        // Same two-tier check as `chunk_by_sentence`: summed per-sentence sizes
        // over-state the span they compose by the merge lost at each boundary
        // (~1 token per sentence, ~9% of the budget on short prose sentences),
        // so under `Span` confirm a suspected overflow against the real span
        // before cutting, and re-baseline the accumulator on a false alarm.
        //
        // The re-counts for one chunk are capped at `RECOUNT_BUDGET_FACTOR`
        // times its span (Rust-only hardening, see the constant). Once the
        // budget is spent the suspicion is taken as real and the chunk is cut
        // on the summed-size rule alone — the rule Python applies
        // (topoteretes/cognee@351fc3274 cognee/tasks/chunks/chunk_by_paragraph.py:41),
        // though summed from the last exact re-baseline rather than from the
        // chunk start, so the cut is not byte-identical to `PerWord`. The chunk
        // still never exceeds `max_chunk_size`.
        let mut overflows = current_chunk_size > 0 && next_size > max_chunk_size;
        if overflows
            && mode == TokenCountMode::Span
            && let Some(start) = chunk_start
            && recount_budget.try_spend(sent_end - start)
        {
            let exact_with_sentence = counter.count_tokens(&data[start..sent_end]);
            if exact_with_sentence <= max_chunk_size {
                overflows = false;
                next_size = exact_with_sentence;
            }
        }

        // Overflow: yield current chunk and start fresh
        if overflows {
            let text = &data[chunk_start.expect("chunk_start is Some because current_chunk_size > 0 only after a sentence was accumulated")..chunk_end];
            result.push(ParagraphChunk {
                text,
                chunk_size: emitted_size(text, current_chunk_size),
                chunk_id: Uuid::new_v5(&NAMESPACE_OID, text.as_bytes()),
                paragraph_ids: std::mem::take(&mut paragraph_ids),
                chunk_index,
                cut_type: last_cut_type.clone(),
            });
            // `current_chunk_size` is not reset here: the accumulator update
            // below is unconditional and keys off `overflows`.
            chunk_start = None;
            recount_budget.reset();
            chunk_index += 1;
        }

        paragraph_ids.push(sentence.paragraph_id);
        if chunk_start.is_none() {
            chunk_start = Some(sent_start);
        }
        chunk_end = sent_end;
        // `next_size` was computed against the pre-cut accumulator, so it only
        // applies when no cut happened; a fresh chunk holds this sentence alone.
        current_chunk_size = if overflows { sentence.size } else { next_size };

        // Non-batch mode: yield at paragraph boundaries
        if !batch_paragraphs
            && matches!(
                sentence.cut_type,
                CutType::ParagraphEnd | CutType::SentenceCut
            )
        {
            let text = &data[chunk_start.expect(
                "chunk_start is Some because it was set above before this emit branch is reached",
            )..chunk_end];
            result.push(ParagraphChunk {
                text,
                chunk_size: emitted_size(text, current_chunk_size),
                chunk_id: Uuid::new_v5(&NAMESPACE_OID, text.as_bytes()),
                paragraph_ids: std::mem::take(&mut paragraph_ids),
                chunk_index,
                cut_type: sentence.cut_type.clone(),
            });
            current_chunk_size = 0;
            chunk_start = None;
            recount_budget.reset();
            chunk_index += 1;
        }

        last_cut_type = sentence.cut_type.clone();
    }

    // Yield remaining text
    if let Some(start) = chunk_start {
        let final_cut_type = if last_cut_type == CutType::Word {
            CutType::SentenceCut
        } else {
            last_cut_type
        };
        let text = &data[start..chunk_end];
        result.push(ParagraphChunk {
            chunk_id: Uuid::new_v5(&NAMESPACE_OID, text.as_bytes()),
            text,
            chunk_size: emitted_size(text, current_chunk_size),
            paragraph_ids,
            chunk_index,
            cut_type: final_cut_type,
        });
    }

    result
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use crate::token_counter::WordCounter;

    #[test]
    fn empty_input() {
        let chunks = chunk_by_paragraph("", 10, true, &WordCounter, TokenCountMode::Span);
        assert!(chunks.is_empty());
    }

    #[test]
    fn single_short_paragraph() {
        let chunks = chunk_by_paragraph(
            "Hello world.",
            100,
            true,
            &WordCounter,
            TokenCountMode::Span,
        );
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "Hello world.");
        assert_eq!(chunks[0].chunk_size, 2);
        assert_eq!(chunks[0].chunk_index, 0);
    }

    #[test]
    fn batch_mode_accumulates() {
        let text = "First sentence. Second sentence. Third sentence.";
        let chunks = chunk_by_paragraph(text, 100, true, &WordCounter, TokenCountMode::Span);
        // Should accumulate all into one chunk
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].chunk_size, 6);
    }

    #[test]
    fn batch_mode_overflow() {
        let text = "One two. Three four. Five six.";
        // Max 3 words: first sentence fits (2), second would overflow (2+2=4>3)
        let chunks = chunk_by_paragraph(text, 3, true, &WordCounter, TokenCountMode::Span);
        assert!(chunks.len() >= 2);
        assert_eq!(chunks[0].chunk_index, 0);
        assert_eq!(chunks[1].chunk_index, 1);
    }

    #[test]
    fn non_batch_mode_yields_at_paragraph() {
        let text = "First paragraph.\nSecond paragraph.";
        let chunks = chunk_by_paragraph(text, 100, false, &WordCounter, TokenCountMode::Span);
        // Should yield at each paragraph boundary
        assert!(chunks.len() >= 2);
    }

    #[test]
    fn sequential_chunk_indices() {
        let text = "A. B. C. D. E.";
        let chunks = chunk_by_paragraph(text, 2, true, &WordCounter, TokenCountMode::Span);
        for (i, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.chunk_index, i);
        }
    }

    #[test]
    fn deterministic_ids() {
        let text = "Hello world. Foo bar.";
        let chunks1 = chunk_by_paragraph(text, 100, true, &WordCounter, TokenCountMode::Span);
        let chunks2 = chunk_by_paragraph(text, 100, true, &WordCounter, TokenCountMode::Span);
        assert_eq!(chunks1[0].chunk_id, chunks2[0].chunk_id);
    }

    #[test]
    fn ground_truth_whole_text() {
        use crate::cut_type::CutType;

        let input = "The quick brown fox jumps over the lazy dog. It was a sunny day.\n\
                     The rain in Spain falls mainly on the plain. A stitch in time saves nine. An apple a day keeps the doctor away.\n\
                     To be or not to be that is the question. All that glitters is not gold. Actions speak louder than words. The pen is mightier than the sword. Knowledge is power above all else.";
        let counter = WordCounter;
        let chunks = chunk_by_paragraph(input, 12, true, &counter, TokenCountMode::Span);

        // With max_chunk_size=12 and batch_paragraphs=true, the text is split
        // into multiple chunks by overflow. Each chunk respects the 12-word limit.
        assert!(
            chunks.len() >= 2,
            "expected at least 2 chunks, got {}",
            chunks.len()
        );

        // All chunk sizes should be within the limit
        for (i, chunk) in chunks.iter().enumerate() {
            assert!(
                chunk.chunk_size <= 12,
                "chunk {i} has size {} > 12",
                chunk.chunk_size
            );
        }

        // Last chunk — text ends with sentence-ending punctuation "."
        let last = chunks.last().unwrap();
        assert_eq!(last.cut_type, CutType::SentenceEnd);

        // Verify indices are sequential
        for (i, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.chunk_index, i, "chunk_index mismatch at {i}");
        }
    }

    #[test]
    fn ground_truth_cut_text() {
        use crate::cut_type::CutType;

        let input = "The quick brown fox jumps over the lazy dog. It was a sunny day.\n\
                     The rain in Spain falls mainly on the plain. A stitch in time saves nine. An apple a day keeps the doctor away.\n\
                     To be or not to be that is the question. All that glitters is not gold. Actions speak louder than words. The pen is mightier than the sword. Knowledge is power above all else";
        let counter = WordCounter;
        let chunks = chunk_by_paragraph(input, 12, true, &counter, TokenCountMode::Span);

        assert!(chunks.len() >= 2, "expected at least 2 chunks");

        // Last chunk should be SentenceCut (no trailing punctuation)
        let last = chunks.last().unwrap();
        assert_eq!(
            last.cut_type,
            CutType::SentenceCut,
            "last chunk should be SentenceCut when text doesn't end with punctuation"
        );
    }

    /// `WordCounter` wrapper that tallies every byte handed to the counter, so
    /// the recount work is asserted as a work count rather than wall-clock.
    struct ByteTally {
        bytes: std::cell::Cell<usize>,
    }

    impl TokenCounter for ByteTally {
        fn count_tokens(&self, text: &str) -> usize {
            self.bytes.set(self.bytes.get() + text.len());
            WordCounter.count_tokens(text)
        }
    }

    /// Runs `chunk_by_paragraph` under `Span` and checks the result is a
    /// lossless partition with every chunk within the limit. Returns the bytes
    /// counted and the number of chunks.
    fn tally_span_chunking(input: &str, max: usize, batch: bool) -> (usize, usize) {
        let counter = ByteTally {
            bytes: std::cell::Cell::new(0),
        };
        let chunks = chunk_by_paragraph(input, max, batch, &counter, TokenCountMode::Span);
        let rejoined: String = chunks.iter().map(|c| c.text).collect();
        assert_eq!(rejoined, input, "chunks must reproduce the input");
        for chunk in &chunks {
            assert!(
                chunk.chunk_size <= max,
                "chunk over limit: {}",
                chunk.chunk_size
            );
        }
        (counter.bytes.get(), chunks.len())
    }

    // SDK-1997: on whitespace-poor text `WordCounter` counts every sentence as
    // 1 but also the whole span as 1, so batch mode's Span re-count used to
    // fire every `max` sentences over an ever-growing span — quadratic work
    // (~100x the input length here). The per-chunk recount budget bounds it.
    #[test]
    fn span_recount_is_linear_on_whitespace_poor_ascii() {
        let input = "a.".repeat(200_000);
        let (bytes, _) = tally_span_chunking(&input, 1_000, true);
        assert!(
            bytes <= 32 * input.len(),
            "counted {bytes} bytes for a {}-byte input (> 32x)",
            input.len()
        );
    }

    #[test]
    fn span_recount_is_linear_on_cjk() {
        let input = "中文。".repeat(100_000);
        let (bytes, _) = tally_span_chunking(&input, 1_000, true);
        assert!(
            bytes <= 32 * input.len(),
            "counted {bytes} bytes for a {}-byte input (> 32x)",
            input.len()
        );
    }

    // Non-batch mode only emits at `ParagraphEnd` / `SentenceCut`; plain
    // `SentenceEnd` sentences keep accumulating, so it hit the same quadratic
    // re-count on this input before the fix (~100x the input length).
    #[test]
    fn span_recount_non_batch_stays_linear() {
        let input = "a.".repeat(200_000);
        let (bytes, _) = tally_span_chunking(&input, 1_000, false);
        assert!(bytes <= 32 * input.len());
    }

    /// Sub-additive counter shaped like a BPE tokenizer on prose: one token per
    /// word plus one per counted piece, so summed per-sentence sizes over-state
    /// the span by ~1 token per sentence and the Span re-count genuinely
    /// refutes false alarms.
    struct WordsPlusOne;

    impl TokenCounter for WordsPlusOne {
        fn count_tokens(&self, text: &str) -> usize {
            match text.split_whitespace().count() {
                0 => 0,
                words => words + 1,
            }
        }
    }

    // Ordinary prose under false alarms is unaffected by the budget. Each
    // 9-word sentence counts 10 but `k` of them count `9k + 1`, so the summed
    // rule alone would cut after 100 sentences (reporting 901), while the
    // re-counts refute the alarms at sentences 101 and 111 and confirm at 112:
    // every full chunk holds 111 sentences and reports exactly 1000. A budget
    // tight enough to cut those refutations short (e.g. a factor of 1) cuts at
    // 110 sentences and fails this.
    #[test]
    fn span_recount_budget_keeps_false_alarm_refutations() {
        let sentence = "The quick brown fox jumps over the lazy dog. ";
        let input = sentence.repeat(1_000);
        let chunks = chunk_by_paragraph(&input, 1_000, true, &WordsPlusOne, TokenCountMode::Span);
        let rejoined: String = chunks.iter().map(|c| c.text).collect();
        assert_eq!(rejoined, input);
        let full = &chunks[..chunks.len() - 1];
        assert!(!full.is_empty());
        for chunk in full {
            assert_eq!(chunk.text.len(), 111 * sentence.len());
            assert_eq!(chunk.chunk_size, 1_000);
        }
    }

    /// Counter that saturates at `cap` (as an HF tokenizer with truncation
    /// does), tallying every byte it is handed.
    struct SaturatingTally {
        cap: usize,
        bytes: std::cell::Cell<usize>,
    }

    impl TokenCounter for SaturatingTally {
        fn count_tokens(&self, text: &str) -> usize {
            self.bytes.set(self.bytes.get() + text.len());
            text.split_whitespace().count().min(self.cap)
        }
    }

    // A counter saturating at the limit never confirms an overflow, so before
    // the sentence-level budget `chunk_by_sentence` (which runs first, inside
    // `chunk_by_paragraph`) re-counted the growing span on every word.
    #[test]
    fn span_recount_is_linear_with_a_saturating_counter() {
        let input = "a ".repeat(20_000);
        let counter = SaturatingTally {
            cap: 1_000,
            bytes: std::cell::Cell::new(0),
        };
        let chunks = chunk_by_paragraph(&input, 1_000, true, &counter, TokenCountMode::Span);
        let rejoined: String = chunks.iter().map(|c| c.text).collect();
        assert_eq!(rejoined, input);
        let bytes = counter.bytes.get();
        assert!(
            bytes <= 32 * input.len(),
            "counted {bytes} bytes for a {}-byte input (> 32x)",
            input.len()
        );
    }
}
