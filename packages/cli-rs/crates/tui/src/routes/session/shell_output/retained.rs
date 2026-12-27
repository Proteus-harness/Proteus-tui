use opencode_util::text_boundary;

/// Output retention and request limit, in UTF-16 code units.
pub(super) const LIMIT: usize = 1024 * 1024;
const UTF8_LIMIT: usize = LIMIT * 3;
/// At most this much discarded prefix can be left in front of the live view.
const HEADROOM: usize = 64 * 1024;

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
        let units = chunk.encode_utf16().take(LIMIT + 1).count();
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

        self.units += units;
        let clipped = self.units > LIMIT;
        if clipped {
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

#[cfg(test)]
mod tests {
    use super::*;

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
