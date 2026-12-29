use super::{LineBuffer, finish_utf8_stream, stream_utf8_chunks};
use nu_engine::command_prelude::*;
use nu_protocol::{ByteStream, PipelineMetadata};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone)]
pub struct StrStats;

impl Command for StrStats {
    fn name(&self) -> &str {
        "str stats"
    }

    fn signature(&self) -> Signature {
        Signature::build("str stats")
            .category(Category::Strings)
            .input_output_types(vec![(Type::String, Type::record())])
    }

    fn description(&self) -> &str {
        "Gather word count statistics on the text."
    }

    fn search_terms(&self) -> Vec<&str> {
        vec!["count", "word", "character", "unicode", "wc"]
    }

    fn is_const(&self) -> bool {
        true
    }

    fn run(
        &self,
        engine_state: &EngineState,
        _stack: &mut Stack,
        call: &Call,
        input: PipelineData,
    ) -> Result<PipelineData, ShellError> {
        stats(engine_state, call, input)
    }

    fn run_const(
        &self,
        working_set: &StateWorkingSet,
        _stack: &mut Stack,
        call: &Call,
        input: PipelineData,
    ) -> Result<PipelineData, ShellError> {
        stats(working_set.permanent(), call, input)
    }

    fn examples(&self) -> Vec<Example<'_>> {
        vec![
            Example {
                description: "Count the number of words in a string.",
                example: r#""There are seven words in this sentence" | str stats"#,
                result: Some(Value::test_record(record! {
                        "lines" =>     Value::test_int(1),
                        "words" =>     Value::test_int(7),
                        "bytes" =>     Value::test_int(38),
                        "chars" =>     Value::test_int(38),
                        "graphemes" => Value::test_int(38),
                        "unicode-width" => Value::test_int(38),
                })),
            },
            Example {
                description: "Counts unicode characters.",
                example: "'今天天气真好' | str stats",
                result: Some(Value::test_record(record! {
                        "lines" =>     Value::test_int(1),
                        "words" =>     Value::test_int(6),
                        "bytes" =>     Value::test_int(18),
                        "chars" =>     Value::test_int(6),
                        "graphemes" => Value::test_int(6),
                        "unicode-width" => Value::test_int(12),
                })),
            },
            Example {
                description: "Counts Unicode characters correctly in a string.",
                example: r#""Amélie Amelie" | str stats"#,
                result: Some(Value::test_record(record! {
                        "lines" =>     Value::test_int(1),
                        "words" =>     Value::test_int(2),
                        "bytes" =>     Value::test_int(15),
                        "chars" =>     Value::test_int(14),
                        "graphemes" => Value::test_int(13),
                        "unicode-width" => Value::test_int(13),
                })),
            },
        ]
    }
}

fn stats(
    engine_state: &EngineState,
    call: &Call,
    input: PipelineData,
) -> Result<PipelineData, ShellError> {
    let span = call.head;
    // This doesn't match explicit nulls
    if let PipelineData::Empty = input {
        return Err(ShellError::PipelineEmpty { dst_span: span });
    }
    if let PipelineData::ByteStream(stream, metadata) = input {
        return stream_stats(stream, metadata, span);
    }
    input.map(
        move |v| {
            let value_span = v.span();
            let type_ = v.get_type();
            // First, obtain the span. If this fails, propagate the error that results.
            if let Value::Error { error, .. } = v {
                return Value::error(*error, span);
            }
            // Now, check if it's a string.
            match v.coerce_into_string() {
                Ok(s) => counter(&s, span),
                Err(_) => Value::error(
                    ShellError::OnlySupportsThisInputType {
                        exp_input_type: "string".into(),
                        wrong_type: type_.to_string(),
                        dst_span: span,
                        src_span: value_span,
                    },
                    span,
                ),
            }
        },
        engine_state.signals(),
    )
}

fn count_line_endings(s: &str) -> (u64, bool) {
    let mut endings = 0u64;
    let mut prev_was_cr = false;
    let mut ended_with_line_ending = false;
    for ch in s.chars() {
        match ch {
            '\r' => {
                endings += 1;
                prev_was_cr = true;
                ended_with_line_ending = true;
            }
            '\n' => {
                if !prev_was_cr {
                    endings += 1;
                }
                prev_was_cr = false;
                ended_with_line_ending = true;
            }
            '\u{0085}' | '\u{000C}' | '\u{2028}' | '\u{2029}' => {
                endings += 1;
                prev_was_cr = false;
                ended_with_line_ending = true;
            }
            _ => {
                prev_was_cr = false;
                ended_with_line_ending = false;
            }
        }
    }
    (endings, ended_with_line_ending)
}

/// Returns the byte index of the first non-ASCII byte (`>= 0x80`), if any.
fn first_non_ascii(bytes: &[u8]) -> Option<usize> {
    const NON_ASCII_MASK: u128 = 0x8080_8080_8080_8080_8080_8080_8080_8080;
    let (chunks, tail) = bytes.as_chunks::<16>();
    for (ci, chunk) in chunks.iter().enumerate() {
        if (u128::from_ne_bytes(*chunk) & NON_ASCII_MASK) != 0 {
            let base = ci * 16;
            for (j, &b) in chunk.iter().enumerate() {
                if b >= 0x80 {
                    return Some(base + j);
                }
            }
        }
    }
    let base = chunks.len() * 16;
    tail.iter().position(|&b| b >= 0x80).map(|j| base + j)
}

fn counter(contents: &str, span: Span) -> Value {
    let mut acc = StatsAccumulator::new();
    acc.push_piece(contents);
    acc.finish(span)
}

/// Line-buffered streaming accumulator for all six `str stats` counters.
///
/// Each piece passed to `push_piece` comes from [`LineBuffer`], so every non-final
/// piece ends with `\n`, which terminates `\r\n`, grapheme clusters, Unicode words,
/// and `unicode-width` state.
#[derive(Default)]
struct StatsAccumulator {
    line_endings: u64,
    ended_with_line_ending: bool,
    is_empty: bool,
    words: u64,
    bytes: u64,
    chars: u64,
    graphemes: u64,
    unicode_width: u64,
}

impl StatsAccumulator {
    fn new() -> Self {
        Self {
            is_empty: true,
            ..Self::default()
        }
    }

    fn push_piece(&mut self, piece: &str) {
        if piece.is_empty() {
            return;
        }
        self.is_empty = false;

        let bytes = piece.as_bytes();
        let Some(mut non_ascii_pos) = first_non_ascii(bytes) else {
            self.push_ascii(bytes);
            return;
        };

        // Isolate non-ASCII lines at `\n` boundaries. Splitting immediately after `\n`
        // preserves `\r\n` pairs, UAX #29 grapheme/word boundaries, and `unicode-width`
        // state, matching `LineBuffer`'s invariant. Adjacent non-ASCII lines are merged
        // into one Unicode slice so pure non-ASCII inputs incur a single fallback pass.
        let mut pos = 0usize;
        loop {
            let line_start =
                memchr::memrchr(b'\n', &bytes[pos..non_ascii_pos]).map_or(pos, |i| pos + i + 1);
            if line_start > pos {
                self.push_ascii(&bytes[pos..line_start]);
            }

            let mut uni_end = memchr::memchr(b'\n', &bytes[non_ascii_pos..])
                .map_or(bytes.len(), |rel| non_ascii_pos + rel + 1);
            let mut next_non_ascii = None;
            while uni_end < bytes.len() {
                match first_non_ascii(&bytes[uni_end..]) {
                    None => break,
                    Some(rel) => {
                        let abs = uni_end + rel;
                        if memchr::memchr(b'\n', &bytes[uni_end..abs]).is_none() {
                            uni_end = memchr::memchr(b'\n', &bytes[abs..])
                                .map_or(bytes.len(), |r| abs + r + 1);
                        } else {
                            next_non_ascii = Some(abs);
                            break;
                        }
                    }
                }
            }

            self.push_piece_unicode(&piece[line_start..uni_end]);
            pos = uni_end;

            match next_non_ascii {
                Some(next_pos) => non_ascii_pos = next_pos,
                None => {
                    if pos < bytes.len() {
                        self.push_ascii(&bytes[pos..]);
                    }
                    break;
                }
            }
        }
    }

    fn push_piece_unicode(&mut self, piece: &str) {
        let (endings, ended_nl) = count_line_endings(piece);
        self.line_endings += endings;
        self.ended_with_line_ending = ended_nl;
        self.words += piece.unicode_words().count() as u64;
        self.bytes += piece.len() as u64;
        self.chars += piece.chars().count() as u64;
        self.graphemes += piece.graphemes(true).count() as u64;
        self.unicode_width += UnicodeWidthStr::width(piece) as u64;
    }

    /// Single-pass ASCII fast path matching `count_line_endings`, `unicode_words`,
    /// `chars`, `graphemes(true)`, and `UnicodeWidthStr::width` exactly.
    ///
    /// For any ASCII slice (`b < 0x80` for all `b`):
    /// - `bytes == chars == len`.
    /// - `graphemes == len - crlf` (UAX #29 only joins `\r\n` within ASCII).
    /// - `unicode_width == len - crlf` (`unicode-width` assigns width 1 to every
    ///   ASCII byte including controls, except `\r` immediately preceding `\n`,
    ///   which has width 0).
    /// - `line_endings == count('\n') + count('\r') + count('\x0C') - crlf`.
    /// - `words` counts UAX #29 ASCII word runs: maximal runs of `[A-Za-z0-9_]`
    ///   bridged by `['.:]` between two ASCII letters or `[.,;']` between two
    ///   ASCII digits, excluding runs composed solely of `_`.
    ///
    /// Processes 16-byte chunks in batches of up to 255 chunks so `u8` lane
    /// accumulators cannot overflow and auto-vectorize cleanly in safe Rust.
    fn push_ascii(&mut self, bytes: &[u8]) {
        let len = bytes.len();
        if len == 0 {
            return;
        }

        let mut prev_cr: u8 = 0;
        let mut prev_alpha: u8 = 0;
        let mut prev_digit: u8 = 0;
        let mut prev_in_core: u8 = 0;
        let mut prev_under_only = false;

        let mut endings: u64 = 0;
        let mut crlf: u64 = 0;
        let mut core_runs: u64 = 0;
        let mut pure_unders: u64 = 0;

        let (chunks, tail) = bytes.as_chunks::<16>();
        let mut ci = 0usize;
        while ci < chunks.len() {
            let mut acc_crlf = [0u8; 16];
            let mut acc_end = [0u8; 16];
            let mut acc_runs = [0u8; 16];
            let batch_end = ci.saturating_add(255).min(chunks.len());

            while ci < batch_end {
                let block = &chunks[ci];
                let mut lf = [0u8; 16];
                let mut cr = [0u8; 16];
                let mut ff = [0u8; 16];
                let mut alpha = [0u8; 16];
                let mut digit = [0u8; 16];
                let mut under = [0u8; 16];
                let mut ainfix = [0u8; 16];
                let mut dinfix = [0u8; 16];

                for i in 0..16 {
                    let b = block[i];
                    lf[i] = u8::from(b == b'\n');
                    cr[i] = u8::from(b == b'\r');
                    ff[i] = u8::from(b == 0x0C);
                    alpha[i] = u8::from((b | 0x20).wrapping_sub(b'a') < 26);
                    digit[i] = u8::from(b.wrapping_sub(b'0') < 10);
                    under[i] = u8::from(b == b'_');
                    let dot_or_apos = (b == b'.') | (b == b'\'');
                    ainfix[i] = u8::from(dot_or_apos | (b == b':'));
                    dinfix[i] = u8::from(dot_or_apos | (b == b',') | (b == b';'));
                }

                let nxt = chunks
                    .get(ci + 1)
                    .map_or_else(|| tail.first().copied().unwrap_or(0), |next| next[0]);
                let nxt_alpha = u8::from((nxt | 0x20).wrapping_sub(b'a') < 26);
                let nxt_digit = u8::from(nxt.wrapping_sub(b'0') < 10);

                let mut cr_prev = [0u8; 16];
                cr_prev[0] = prev_cr;
                cr_prev[1..].copy_from_slice(&cr[..15]);
                let mut alpha_prev = [0u8; 16];
                alpha_prev[0] = prev_alpha;
                alpha_prev[1..].copy_from_slice(&alpha[..15]);
                let mut digit_prev = [0u8; 16];
                digit_prev[0] = prev_digit;
                digit_prev[1..].copy_from_slice(&digit[..15]);
                prev_cr = cr[15];
                prev_alpha = alpha[15];
                prev_digit = digit[15];

                let mut alpha_next = [0u8; 16];
                alpha_next[..15].copy_from_slice(&alpha[1..]);
                alpha_next[15] = nxt_alpha;
                let mut digit_next = [0u8; 16];
                digit_next[..15].copy_from_slice(&digit[1..]);
                digit_next[15] = nxt_digit;

                let mut in_core = [0u8; 16];
                let mut any_under = 0u8;
                for i in 0..16 {
                    let cm = lf[i] & cr_prev[i];
                    acc_crlf[i] += cm;
                    acc_end[i] += (lf[i] | cr[i] | ff[i]) ^ cm;
                    let active_infix = (ainfix[i] & alpha_prev[i] & alpha_next[i])
                        | (dinfix[i] & digit_prev[i] & digit_next[i]);
                    in_core[i] = alpha[i] | digit[i] | under[i] | active_infix;
                    any_under |= under[i];
                }

                let mut in_core_prev = [0u8; 16];
                in_core_prev[0] = prev_in_core;
                in_core_prev[1..].copy_from_slice(&in_core[..15]);
                prev_in_core = in_core[15];

                let mut core_starts = [0u8; 16];
                for i in 0..16 {
                    let cs = in_core[i] & (1 ^ in_core_prev[i]);
                    core_starts[i] = cs;
                    acc_runs[i] += cs;
                }

                if any_under != 0 || prev_under_only {
                    let mut under_only = prev_under_only;
                    for i in 0..16 {
                        if under[i] != 0 {
                            if core_starts[i] != 0 {
                                under_only = true;
                            }
                        } else if under_only {
                            if (alpha[i] | digit[i]) == 0 {
                                pure_unders += 1;
                            }
                            under_only = false;
                        }
                    }
                    prev_under_only = under_only;
                }

                ci += 1;
            }

            for i in 0..16 {
                crlf += u64::from(acc_crlf[i]);
                endings += u64::from(acc_end[i]);
                core_runs += u64::from(acc_runs[i]);
            }
        }

        for (i, &b) in tail.iter().enumerate() {
            let is_lf = b == b'\n';
            let is_cr = b == b'\r';
            let is_ff = b == 0x0C;
            if is_lf && prev_cr != 0 {
                crlf += 1;
            } else if is_lf || is_cr || is_ff {
                endings += 1;
            }
            prev_cr = u8::from(is_cr);

            let is_a = b.is_ascii_alphabetic();
            let is_d = b.is_ascii_digit();
            let is_u = b == b'_';
            let nxt = tail.get(i + 1).copied().unwrap_or(0);
            let is_inf = match b {
                b'.' | b'\'' => {
                    (prev_alpha != 0 && nxt.is_ascii_alphabetic())
                        || (prev_digit != 0 && nxt.is_ascii_digit())
                }
                b':' => prev_alpha != 0 && nxt.is_ascii_alphabetic(),
                b',' | b';' => prev_digit != 0 && nxt.is_ascii_digit(),
                _ => false,
            };
            let ic = is_a || is_d || is_u || is_inf;
            let cs = ic && prev_in_core == 0;
            if cs {
                core_runs += 1;
            }
            if is_u {
                if cs {
                    prev_under_only = true;
                }
            } else if prev_under_only {
                if !(is_a || is_d) {
                    pure_unders += 1;
                }
                prev_under_only = false;
            }
            prev_alpha = u8::from(is_a);
            prev_digit = u8::from(is_d);
            prev_in_core = u8::from(ic);
        }

        if prev_under_only {
            pure_unders += 1;
        }

        let len_u64 = len as u64;
        self.line_endings += endings;
        self.ended_with_line_ending = matches!(bytes.last(), Some(b'\n' | b'\r' | 0x0C));
        self.words += core_runs - pure_unders;
        self.bytes += len_u64;
        self.chars += len_u64;
        self.graphemes += len_u64 - crlf;
        self.unicode_width += len_u64 - crlf;
    }

    fn finish(self, span: Span) -> Value {
        let lines = if self.is_empty {
            0
        } else if self.ended_with_line_ending {
            self.line_endings
        } else {
            self.line_endings + 1
        };
        let record = record! {
            "lines" => Value::int(lines as i64, span),
            "words" => Value::int(self.words as i64, span),
            "bytes" => Value::int(self.bytes as i64, span),
            "chars" => Value::int(self.chars as i64, span),
            "graphemes" => Value::int(self.graphemes as i64, span),
            "unicode-width" => Value::int(self.unicode_width as i64, span),
        };
        Value::record(record, span)
    }
}

fn stream_stats(
    stream: ByteStream,
    metadata: Option<PipelineMetadata>,
    span: Span,
) -> Result<PipelineData, ShellError> {
    let stream_span = stream.span();
    let mut acc = StatsAccumulator::new();
    let mut buf = LineBuffer::default();

    // `allow_binary = true` matches legacy `Value::Binary::coerce_into_string`, which
    // UTF-8 decodes binary streams without trimming trailing newlines.
    let outcome = stream_utf8_chunks(stream, true, |chunk| {
        buf.push(chunk, |lines| acc.push_piece(lines));
    })?;

    finish_utf8_stream(outcome, span, stream_span, metadata, || {
        buf.finish(|rest| acc.push_piece(rest));
        acc.finish(span)
    })
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::strings::str_::ChunkedReader;
    use nu_protocol::{ByteStreamType, DataSource, Signals};
    use std::io;

    #[test]
    fn test_examples() -> nu_test_support::Result {
        nu_test_support::test().examples(StrStats)
    }

    #[test]
    fn test_one_newline() {
        assert_eq!(
            counter("\n", Span::test_data()),
            Value::test_record(record! {
                "lines" => Value::test_int(1),
                "words" => Value::test_int(0),
                "bytes" => Value::test_int(1),
                "chars" => Value::test_int(1),
                "graphemes" => Value::test_int(1),
                "unicode-width" => Value::test_int(1),
            })
        );
    }

    #[test]
    fn test_count_counts_lines() {
        const NEL: &str = "\u{0085}";
        const FF: &str = "\u{000C}";
        const LS: &str = "\u{2028}";
        const PS: &str = "\u{2029}";

        let mut s = String::from("foo\r\nbar\n\nbaz");
        s += NEL;
        s += "quux";
        s += FF;
        s += LS;
        s += "xi";
        s += PS;
        s += "\n";

        assert_eq!(
            counter(&s, Span::test_data()),
            Value::test_record(record! {
                "lines" => Value::test_int(8),
                "words" => Value::test_int(5),
                "bytes" => Value::test_int(29),
                "chars" => Value::test_int(24),
                "graphemes" => Value::test_int(23),
                "unicode-width" => Value::test_int(23),
            })
        );
    }

    #[test]
    fn test_count_counts_words() {
        let s = "Μπορῶ νὰ φάω σπασμένα γυαλιὰ χωρὶς νὰ πάθω τίποτα.";
        assert_eq!(
            counter(s, Span::test_data()),
            Value::test_record(record! {
                "lines" => Value::test_int(1),
                "words" => Value::test_int(9),
                "bytes" => Value::test_int(s.len() as i64),
                "chars" => Value::test_int(50),
                "graphemes" => Value::test_int(50),
                "unicode-width" => Value::test_int(50),
            })
        );
    }

    #[test]
    fn test_count_counts_codepoints() {
        let one = "é";
        let two = "e\u{0301}";
        let rec1 = counter(one, Span::test_data()).into_record().unwrap();
        let rec2 = counter(two, Span::test_data()).into_record().unwrap();
        assert_eq!(rec1.get("chars").unwrap().as_int().unwrap(), 1);
        assert_eq!(rec2.get("chars").unwrap().as_int().unwrap(), 2);
    }

    #[test]
    fn streaming_stats_matches_counter_across_chunk_sizes() {
        let samples = [
            "",
            "\n",
            "\r",
            "\r\n",
            "\r\r\n",
            "\n\r\n",
            "hello world",
            "foo\r\nbar\n\nbaz\u{0085}quux\u{000C}\u{2028}xi\u{2029}\n",
            "don't 3.14 1,000 1;2 foo:bar foo_bar a-b c/d \"quoted\" (paren) {a:1,b:2}",
            "Ame\u{0301}lie Amelie a\u{0301}\u{0302} \u{0345}  \u{0345} zero\u{200B}width",
            "👨‍👩‍👧‍👦 🇯🇵🇺🇸🇯 👋🏽 1\u{FE0F}\u{20E3} #\u{FE0F}\u{20E3} *\u{FE0F}\u{20E3} 🏳️\u{200D}🌈",
            "لا لآ لٟٞأ א\u{200D}ל ខ្ញុំ \u{17D2}\u{034F}\u{1780}\nꓹꓼ ⵏ⵿ⴾ 今天天气真好 हिन्दी",
            "Μπορῶ νὰ φάω σπασμένα γυαλιὰ χωρὶς νὰ πάθω τίποτα.",
            "a\r\nb\r\nc\rd\ne\u{0085}f\u{000C}g\u{2028}h\u{2029}i",
        ];

        let span = Span::test_data();
        for sample in samples {
            let expected = counter(sample, span);
            for chunk_size in [1, 2, 3, 7, 13, 64] {
                let reader = ChunkedReader {
                    data: sample.as_bytes().to_vec(),
                    pos: 0,
                    chunk_size,
                };
                let stream =
                    ByteStream::read(reader, span, Signals::empty(), ByteStreamType::String);
                let out = stream_stats(stream, None, span).unwrap();
                assert_eq!(
                    out.into_value(span).unwrap(),
                    expected,
                    "mismatch for sample {sample:?} with chunk_size={chunk_size}"
                );
            }
        }
    }

    #[test]
    fn randomized_differential_streaming_stats() {
        let alphabet: &[&str] = &[
            "a", "b", "0", "9", "#", "'", "\"", ":", ".", ",", "_", " ", "\r", "\n", "!", "א", "ב",
            "ל", "ل", "ا", "\u{0301}", "\u{034F}", "\u{200C}", "\u{200D}", "\u{FE0E}", "\u{FE0F}",
            "\u{20E3}", "\u{1780}", "\u{17D2}", "🇺", "🇯", "👨", "👩", "ア", "中",
        ];

        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        let span = Span::test_data();
        for case_idx in 0..120 {
            let len = 1 + (next_u64() as usize % 80);
            let mut s = String::new();
            for _ in 0..len {
                s.push_str(alphabet[next_u64() as usize % alphabet.len()]);
            }
            let expected = counter(&s, span);

            for chunk_size in [1, 2, 3, 7, 19] {
                let reader = ChunkedReader {
                    data: s.as_bytes().to_vec(),
                    pos: 0,
                    chunk_size,
                };
                let stream =
                    ByteStream::read(reader, span, Signals::empty(), ByteStreamType::String);
                let out = stream_stats(stream, None, span).unwrap();
                assert_eq!(
                    out.into_value(span).unwrap(),
                    expected,
                    "fuzz case {case_idx} mismatch (chunk_size={chunk_size}, s={s:?})"
                );
            }
        }
    }

    #[test]
    fn stream_stats_decodes_binary_and_preserves_metadata_and_diagnostics() {
        let src_span = Span::new(10, 20);
        let call_span = Span::new(30, 40);
        let md = Some(PipelineMetadata {
            data_source: DataSource::FilePath("data.bin".into()),
            content_type: Some("application/octet-stream".into()),
            ..Default::default()
        });

        // Valid UTF-8 Binary stream succeeds and preserves metadata.
        let bin_valid = ByteStream::read(
            io::Cursor::new(b"hello world\r\n".to_vec()),
            src_span,
            Signals::empty(),
            ByteStreamType::Binary,
        );
        let out = stream_stats(bin_valid, md.clone(), call_span).unwrap();
        assert_eq!(out.metadata_ref(), md.as_ref());
        let rec = out.into_value(call_span).unwrap().into_record().unwrap();
        assert_eq!(rec.get("bytes").unwrap().as_int().unwrap(), 13);
        assert_eq!(rec.get("words").unwrap().as_int().unwrap(), 2);
        assert_eq!(rec.get("lines").unwrap().as_int().unwrap(), 1);

        // Malformed UTF-8 Binary and Unknown streams return Value::Error(OnlySupportsThisInputType { wrong_type: "binary" }) with metadata.
        let bad = vec![b'a', 0xE0, 0x80, 0xAF];
        for stream_type in [ByteStreamType::Binary, ByteStreamType::Unknown] {
            let stream = ByteStream::read(
                io::Cursor::new(bad.clone()),
                src_span,
                Signals::empty(),
                stream_type,
            );
            let out = stream_stats(stream, md.clone(), call_span).unwrap();
            assert_eq!(out.metadata_ref(), md.as_ref());
            match out {
                PipelineData::Value(Value::Error { error, .. }, _) => {
                    assert!(matches!(
                        *error,
                        ShellError::OnlySupportsThisInputType {
                            ref exp_input_type,
                            ref wrong_type,
                            dst_span,
                            src_span: s,
                        } if exp_input_type == "string"
                            && wrong_type == "binary"
                            && dst_span == call_span
                            && s == src_span
                    ));
                }
                other => panic!("expected Value::Error, got {other:?}"),
            }
        }

        // Malformed UTF-8 tagged String stream returns direct Err(NonUtf8Custom) with exact std message.
        let expected_msg = String::from_utf8(bad.clone()).unwrap_err().to_string();
        let str_bad = ByteStream::read(
            io::Cursor::new(bad),
            src_span,
            Signals::empty(),
            ByteStreamType::String,
        );
        let err = stream_stats(str_bad, md, call_span).unwrap_err();
        assert!(matches!(
            err,
            ShellError::NonUtf8Custom { span, ref msg } if span == src_span && msg == &expected_msg
        ));
    }

    #[cfg(feature = "os")]
    #[test]
    fn stream_stats_child_binary_keeps_crlf_and_child_exit_precedes_errors() {
        use nu_protocol::{ByteStreamSource, process::ChildProcess};
        use nu_system::ExitStatus;
        use std::io::Write;
        use std::sync::mpsc;

        let make_child_stream = |payload: &[u8], exit_code: i32, ty: ByteStreamType| {
            let (reader, mut writer) = os_pipe::pipe().unwrap();
            writer.write_all(payload).unwrap();
            drop(writer);
            let (tx, rx) = mpsc::channel();
            tx.send(Ok(ExitStatus::Exited(exit_code))).unwrap();
            let child = ChildProcess::from_raw(Some(reader), None, Some(rx), Span::test_data());
            ByteStream::new(
                ByteStreamSource::Child(Box::new(child)),
                Span::test_data(),
                Signals::empty(),
                ty,
            )
        };

        // Binary-tagged child keeps trailing CRLF (never trimmed).
        let bin_crlf = make_child_stream(b"hello world\r\n", 0, ByteStreamType::Binary);
        let out = stream_stats(bin_crlf, None, Span::test_data()).unwrap();
        let rec = out
            .into_value(Span::test_data())
            .unwrap()
            .into_record()
            .unwrap();
        assert_eq!(rec.get("bytes").unwrap().as_int().unwrap(), 13);
        assert_eq!(rec.get("lines").unwrap().as_int().unwrap(), 1);
        assert_eq!(rec.get("words").unwrap().as_int().unwrap(), 2);

        // String/Unknown child trims one trailing CRLF.
        let unk_crlf = make_child_stream(b"hello world\r\n", 0, ByteStreamType::Unknown);
        let out = stream_stats(unk_crlf, None, Span::test_data()).unwrap();
        let rec = out
            .into_value(Span::test_data())
            .unwrap()
            .into_record()
            .unwrap();
        assert_eq!(rec.get("bytes").unwrap().as_int().unwrap(), 11);

        // Failing child (exit 7) with invalid UTF-8 reports NonZeroExitCode for all stream types.
        for ty in [
            ByteStreamType::Binary,
            ByteStreamType::String,
            ByteStreamType::Unknown,
        ] {
            let bad_child = make_child_stream(b"\xFFtrailing", 7, ty);
            let err = stream_stats(bad_child, None, Span::test_data()).unwrap_err();
            assert!(matches!(
                err,
                ShellError::NonZeroExitCode { exit_code, .. } if exit_code.get() == 7
            ));
        }
    }

    fn unicode_reference_counter(contents: &str, span: Span) -> Value {
        let mut acc = StatsAccumulator::new();
        if !contents.is_empty() {
            acc.is_empty = false;
            acc.push_piece_unicode(contents);
        }
        acc.finish(span)
    }

    #[test]
    fn ascii_fast_path_matches_unicode_reference_1b_and_2b() {
        let span = Span::test_data();
        assert_eq!(counter("", span), unicode_reference_counter("", span));
        for a in 0u8..=127 {
            let single = [a];
            let s = std::str::from_utf8(&single).unwrap();
            assert_eq!(
                counter(s, span),
                unicode_reference_counter(s, span),
                "1-byte ASCII mismatch for byte {a:#04x}"
            );
            for b in 0u8..=127 {
                let pair = [a, b];
                let s = std::str::from_utf8(&pair).unwrap();
                assert_eq!(
                    counter(s, span),
                    unicode_reference_counter(s, span),
                    "2-byte ASCII mismatch for bytes ({a:#04x}, {b:#04x})"
                );
            }
        }
    }

    #[test]
    fn ascii_fast_path_matches_unicode_reference_across_boundaries_and_batches() {
        let span = Span::test_data();
        let patterns = [
            "___",
            "___a",
            "a___",
            "a___b",
            "don't",
            "1,000.5;2'3",
            "09aZ/:@[`{ ",
            "a\r\nb\r\r\nc\x0Cd\n",
            "foo:bar.baz'qux_123,456",
        ];
        for len in 0..=96 {
            for pat in patterns {
                let s: String = pat.chars().cycle().take(len).collect();
                assert_eq!(
                    counter(&s, span),
                    unicode_reference_counter(&s, span),
                    "boundary mismatch for pattern {pat:?} len {len}"
                );
            }
        }

        // Exercise the 255-chunk (4,080-byte) batch flush boundary with CRLF, FF,
        // underscores, and infixes straddling the 4,080-byte seam.
        let mut long_input = String::with_capacity(5000);
        while long_input.len() < 4078 {
            long_input.push_str("don't 1,234.5;6 ___ foo_bar\r\n\x0C");
        }
        long_input.truncate(4079);
        long_input.push_str("\r\n___a___ 12.34:foo'bar\r\n___");
        assert_eq!(
            counter(&long_input, span),
            unicode_reference_counter(&long_input, span),
            "batch flush boundary mismatch"
        );

        // Saturate every lane of `acc_end` past 255 chunks (256 * 16 = 4,096 bytes)
        // to ensure batch flushing prevents `u8` lane overflow.
        let dense_newlines = "\n".repeat(4200);
        assert_eq!(
            counter(&dense_newlines, span),
            unicode_reference_counter(&dense_newlines, span),
            "dense newline batch overflow mismatch"
        );
    }

    #[test]
    fn mixed_ascii_and_unicode_matches_unicode_reference() {
        let span = Span::test_data();
        let tokens = [
            "hello",
            "world",
            "don't",
            "3.14",
            "1,000;2",
            "foo:bar",
            "___",
            "___x",
            "x___",
            " ",
            "\n",
            "\r\n",
            "\r",
            "\x0C",
            "é",
            "今天",
            "Μπορῶ",
            "Ame\u{0301}lie",
            "🇯🇵",
            "\u{0085}",
            "\u{2028}",
            "\u{2029}",
        ];
        let mut seed: u64 = 0x517C_C1B7_2722_0A95;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for case_idx in 0..400 {
            let n = (next_u64() as usize) % 90;
            let mut s = String::new();
            for _ in 0..n {
                s.push_str(tokens[(next_u64() as usize) % tokens.len()]);
            }
            assert_eq!(
                counter(&s, span),
                unicode_reference_counter(&s, span),
                "mixed ASCII/Unicode mismatch in case {case_idx}: {s:?}"
            );
        }

        // Verify `first_non_ascii` detects a non-ASCII byte at every lane and tail offset.
        let mut buf = [0x7Fu8; 35];
        assert_eq!(first_non_ascii(&buf), None);
        for pos in 0..buf.len() {
            buf[pos] = 0x80;
            assert_eq!(first_non_ascii(&buf), Some(pos));
            buf[pos] = 0x7F;
        }
    }
}
