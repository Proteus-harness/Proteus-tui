use opencode_util::text_boundary;

/// Output retention and request limit, in UTF-16 code units.
pub(super) const LIMIT: usize = 1024 * 1024;
const UTF8_LIMIT: usize = LIMIT * 3;
/// At most this much discarded prefix can be left in front of the live view.
const HEADROOM: usize = 64 * 1024;
const ASCII_BLOCK: usize = 256;

#[derive(Default)]
pub(super) struct Tail {
    buffer: String,
    first: usize,
    units: usize,
    #[cfg(test)]
    moved_bytes: usize,
}

impl Tail {
    pub(super) fn as_str(&self) -> &str {
        &self.buffer[self.first..]
    }

    #[cfg(test)]
    pub(super) fn units(&self) -> usize {
        self.units
    }

    pub(super) fn clear(&mut self) {
        self.buffer.clear();
        self.first = 0;
        self.units = 0;
    }

    /// Append a stripped page and say whether doing so dropped any visible text.
    pub(super) fn push(&mut self, chunk: String) -> bool {
        let units = page_units(&chunk);
        if units >= LIMIT {
            let clipped = units > LIMIT || !self.as_str().is_empty();
            self.first = 0;
            if units > LIMIT {
                self.buffer = text_boundary::tail(&chunk, LIMIT).to_owned();
                self.units = self.buffer.encode_utf16().count();
            } else {
                self.buffer = chunk;
                // Stripping ANSI can leave a much larger allocation than the visible page.
                self.buffer.shrink_to(UTF8_LIMIT);
                self.units = LIMIT;
            }
            return clipped;
        }

        // The first bounded page already owns the output we would otherwise copy.
        // Keep existing reusable storage, and do not adopt a large ANSI-stripping reserve.
        if self.buffer.capacity() == 0
            && chunk.len() >= HEADROOM
            && chunk.capacity() <= UTF8_LIMIT
            && chunk.capacity() - chunk.len() <= HEADROOM
        {
            self.buffer = chunk;
            self.units = units;
            return false;
        }

        self.units += units;
        let clipped = self.units > LIMIT;
        if clipped {
            let excess = self.units - LIMIT;
            if excess >= ASCII_BLOCK {
                // The new page is smaller than the limit, so this many old units are present.
                // A verified ASCII byte is exactly one UTF-16 unit and ends on a scalar boundary.
                let cut = discard_ascii_prefix(&self.buffer.as_bytes()[self.first..self.first + excess]);
                self.first += cut;
                self.units -= cut;
            }
            if self.units > LIMIT {
                // Drop whole scalars even when the cut would bisect a surrogate pair. Advancing the view is cheap;
                // shifting a megabyte of retained shell output for every small poll is not.
                for ch in self.buffer[self.first..].chars() {
                    self.first += ch.len_utf8();
                    self.units -= ch.len_utf16();
                    if self.units <= LIMIT {
                        break;
                    }
                }
            }
        }
        if self.first >= HEADROOM {
            #[cfg(test)]
            {
                self.moved_bytes += self.as_str().len();
            }
            self.buffer.drain(..self.first);
            self.first = 0;
        }

        let needed = self.buffer.len() + chunk.len();
        let capacity = self.buffer.capacity();
        if needed > capacity {
            let target = if clipped || self.first != 0 {
                // Keep room for a batch of small polls without doubling an already saturated buffer.
                needed - self.first + HEADROOM
            } else {
                needed.max((capacity * 2).min(UTF8_LIMIT))
            };
            self.buffer.reserve_exact(target - self.buffer.len());
        }
        self.buffer.push_str(&chunk);
        clipped
    }
}

/// Stop at the first uncertain block. The scalar fallback need not revisit the proved prefix.
#[inline(never)]
fn discard_ascii_prefix(bytes: &[u8]) -> usize {
    let (blocks, rest) = bytes.as_chunks::<ASCII_BLOCK>();
    let mut prefix = 0;
    for block in blocks {
        if !block.is_ascii() {
            return prefix;
        }
        prefix += ASCII_BLOCK;
    }
    if rest.is_ascii() { bytes.len() } else { prefix }
}

/// Each UTF-8 leading byte contributes a UTF-16 unit, and a four-byte
/// lead contributes one more. Count large pages in byte groups without
/// decoding scalars. Stop oversized pages at the first group over budget.
fn page_units(text: &str) -> usize {
    const GROUP: usize = 64;
    if text.len() < 2 * GROUP {
        return text.encode_utf16().take(LIMIT + 1).count();
    }
    let bytes = text.as_bytes();
    let mut prefix = 0;
    if bytes.len() >= 2 * ASCII_BLOCK {
        // Only inspect enough ASCII to prove saturation. Restart the Unicode
        // counter on the first uncertain block, not at the original page start.
        let limit = bytes.len().min(LIMIT + 1);
        prefix = discard_ascii_prefix(&bytes[..limit]);
        if prefix == limit {
            return prefix;
        }
    }
    let (groups, rest) = bytes[prefix..].as_chunks::<GROUP>();
    let count = |bytes: &[u8]| {
        // A single byte contributes at most two; a group always fits in u8.
        usize::from(
            bytes.iter().fold(0u8, |units, &byte| units + u8::from(byte & 0xc0 != 0x80) + u8::from(byte >= 0xf0)),
        )
    };
    // Within the byte budget, the UTF-16 count cannot exceed the byte count.
    if text.len() <= LIMIT {
        return prefix + groups.iter().map(|group| count(group)).sum::<usize>() + count(rest);
    }
    let mut units = prefix;
    for group in groups {
        units += count(group);
        if units > LIMIT {
            return LIMIT + 1;
        }
    }
    (units + count(rest)).min(LIMIT + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_wide_page_can_donate_its_allocation() {
        let chunk = "文".repeat(LIMIT / 2);
        let pointer = chunk.as_ptr();
        let mut tail = Tail::default();
        assert!(!tail.push(chunk));
        assert_eq!(tail.as_str().as_ptr(), pointer);
        assert_eq!(tail.units(), LIMIT / 2);
        assert!(!tail.push("more".into()));
        assert_eq!(tail.units(), LIMIT / 2 + 4);
        assert!(tail.as_str().ends_with("more"));
    }

    #[test]
    fn byte_groups_keep_the_exact_utf16_page_count() {
        for padding in [0, 1, 62, 63, 64, 65, 126, 127, 128, 129, 511, 512, 513] {
            for fragment in ["a", "é", "文", "🧪", "e\u{0301}", "🧪\u{200d}🧑", "é\n"] {
                let page = format!("{}{fragment}{}", "x".repeat(padding), fragment.repeat(37));
                assert_eq!(page_units(&page), page.encode_utf16().count());
            }
        }
        assert_eq!(page_units(&"x".repeat(LIMIT)), LIMIT);
        assert_eq!(page_units(&"🧪".repeat(LIMIT)), LIMIT + 1);
        let within_budget = "文".repeat(LIMIT / 2);
        assert!(within_budget.len() > LIMIT);
        assert_eq!(page_units(&within_budget), LIMIT / 2);
        let just_over = format!("{}a", "x".repeat(LIMIT));
        assert_eq!(page_units(&just_over), LIMIT + 1);
    }

    #[test]
    fn page_count_skips_only_complete_ascii_before_a_mixed_suffix() {
        for at in [251, 255, 256, 257, 510, 511, 512, 513, 767, 768, 1023] {
            for suffix in ["é", "京", "⛵", "🧪", "\r\n🧭"] {
                let page = format!("{}{suffix}{}", "x".repeat(at), "y".repeat(1100));
                assert_eq!(page_units(&page), page.encode_utf16().count());
            }
        }
        for at in [LIMIT - 3, LIMIT - 1, LIMIT, LIMIT + 1] {
            let page = format!("{}🧪", "x".repeat(at));
            assert_eq!(page_units(&page), page.encode_utf16().take(LIMIT + 1).count());
        }
    }

    #[test]
    fn block_trim_keeps_exact_scalar_boundaries_on_mixed_pages() {
        for (preceding, character) in [(254, "é"), (255, "🧭"), (256, "€"), (511, "🧭"), (512, "é")] {
            for cut in preceding - 1..=preceding + 4 {
                let mut old = "p".repeat(preceding);
                old.push_str(character);
                old.push_str(&"o".repeat(LIMIT - preceding - character.encode_utf16().count()));
                let page = "x".repeat(cut);
                let mut combined = old.clone();
                combined.push_str(&page);
                let mut tail = Tail::default();
                assert!(!tail.push(old));
                assert!(tail.push(page));
                let expect = text_boundary::tail(&combined, LIMIT);
                assert_eq!(tail.as_str().as_bytes(), expect.as_bytes());
                assert_eq!(tail.units(), expect.encode_utf16().count());
            }
        }
    }

    #[test]
    fn small_polls_do_not_shift_the_retained_log_every_time() {
        let mut tail = Tail::default();
        assert!(!tail.push("x".repeat(LIMIT)));
        let mut expected = String::new();
        const PAGE: usize = 2048;
        for i in 0..LIMIT / PAGE {
            let chunk = char::from(b'a' + (i % 26) as u8).to_string().repeat(PAGE);
            expected.push_str(&chunk);
            assert!(tail.push(chunk));
            assert_eq!(tail.units(), LIMIT);
            assert_eq!(tail.as_str().len(), LIMIT);
            assert!(tail.buffer.capacity() <= LIMIT + HEADROOM);
        }
        assert_eq!(tail.as_str(), expected);
        let old = (LIMIT / PAGE) * (LIMIT - PAGE);
        assert_eq!(tail.moved_bytes, (LIMIT / HEADROOM) * (LIMIT - PAGE));
        assert!(tail.moved_bytes < old / 16);
        eprintln!("retained bytes shifted: {old} -> {}", tail.moved_bytes);
    }

    #[test]
    fn stale_prefix_never_changes_unicode_tail_or_clear() {
        let mut tail = Tail::default();
        let mut reference = "😀€é\n".repeat(LIMIT / 5);
        let expected = text_boundary::tail(&reference, LIMIT).to_owned();
        tail.push(std::mem::take(&mut reference));
        reference = expected;
        let pages = ["€é\n".repeat(593), "😀x\n".repeat(287), "🧭".repeat(991), "ß".repeat(161)];
        for chunk in pages.iter().cycle().take(96) {
            let joined = format!("{reference}{chunk}");
            reference = text_boundary::tail(&joined, LIMIT).to_owned();
            assert_eq!(tail.push(chunk.clone()), reference.len() < joined.len());
            assert_eq!(tail.as_str(), reference);
            assert_eq!(tail.units(), reference.encode_utf16().count());
            assert!(tail.first < HEADROOM);
            assert!(tail.buffer.capacity() <= UTF8_LIMIT + HEADROOM);
        }
        assert!(tail.moved_bytes > 0);
        tail.clear();
        assert!(!tail.push("fresh🌊".into()));
        assert_eq!(tail.as_str(), "fresh🌊");
        assert_eq!(tail.units(), 7);
    }
}
