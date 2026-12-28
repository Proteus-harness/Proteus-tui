//! Clips at a Unicode scalar boundary within a UTF-16 budget; the cut may fall inside a grapheme.

/// The last `limit` UTF-16 code units of `text`, without the low surrogate whose pair the limit cut off.
pub fn tail(text: &str, limit: usize) -> &str {
    // Every scalar occupies at least as many bytes in UTF-8 as code units in UTF-16.
    // A growing output buffer that still fits needs no scan of its previous contents.
    if text.len() <= limit {
        return text;
    }
    if limit >= 512 {
        return tail_blockwise(text, limit);
    }
    tail_scalar(text, text, limit)
}

#[inline]
fn tail_scalar<'a>(text: &'a str, prefix: &str, limit: usize) -> &'a str {
    let mut units = 0;
    for (index, character) in prefix.char_indices().rev() {
        units += character.len_utf16();
        if units > limit {
            return &text[index + character.len_utf8()..];
        }
    }
    text
}

#[inline(never)]
fn tail_blockwise(text: &str, mut limit: usize) -> &str {
    const BLOCK: usize = 64;
    let mut end = text.len();
    let (_, blocks) = text.as_bytes().as_rchunks::<BLOCK>();
    for block in blocks.iter().rev() {
        // The leading byte accounts for all of its scalar's UTF-16 units.
        // Continuation bytes contribute zero, even across block boundaries.
        let units =
            block.iter().fold(0u8, |units, &byte| units + u8::from(byte & 0xc0 != 0x80) + u8::from(byte >= 0xf0));
        let Some(left) = limit.checked_sub(usize::from(units)) else { break };
        limit = left;
        end -= BLOCK;
        if limit == 0 {
            break;
        }
    }
    // If the last accepted block began inside a scalar, the lead is still
    // uncounted. Leave that entire scalar for the original reverse walk.
    tail_scalar(text, &text[..text.ceil_char_boundary(end)], limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blockwise_tail_never_keeps_half_of_a_split_surrogate_pair() {
        for border in 60..=66 {
            let suffix = "x".repeat(640 + border);
            let input = format!("{}😀{suffix}", "a".repeat(128));
            let units = suffix.len();
            assert_eq!(tail(&input, units), suffix);
            assert_eq!(tail(&input, units + 1), suffix);
            assert_eq!(tail(&input, units + 2), format!("😀{suffix}"));
            assert_eq!(tail(&input, units + 3), format!("a😀{suffix}"));
        }
    }

    #[test]
    fn tail_is_the_longest_suffix_within_the_utf16_budget() {
        for a in ["", "x", "é", "€", "😀"] {
            for b in ["", "ab", "\u{301}", "😀", "😀😀"] {
                let text = format!("{a}{b}{a}");
                for limit in 0..=text.encode_utf16().count() + 1 {
                    let suffix = tail(&text, limit);
                    let units = suffix.encode_utf16().count();
                    let prefix = text.strip_suffix(suffix).unwrap();
                    assert!(units <= limit);
                    assert!(prefix.chars().next_back().is_none_or(|c| units + c.len_utf16() > limit));
                }
            }
        }
    }
}
