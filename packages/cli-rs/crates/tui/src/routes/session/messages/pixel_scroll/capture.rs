//! Copy the last presented viewport on the UI thread, before starting a new frame.
use super::raster::Cell;
use opentui::{
    App,
    native::Session,
    style::{Color, Intent},
    sys,
    term::TerminalPalette,
};

const MAX_FRAME: u32 = 512 * 1024;
const MAX_VIEW: u32 = 128 * 1024;
const MAX_TEXT: u32 = 8 * 1024 * 1024;

struct Lease<'a> {
    session: &'a Session,
    snapshot: sys::ot_buffer_lease_snapshot,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        // SAFETY: this guard owns one successful acquisition and borrows its session
        // (including the context) until after the last read from the planes.
        let _ = unsafe { sys::ot_buffer_lease_release(self.session.context().as_raw(), &self.snapshot.lease) };
    }
}

fn pointer<T>(address: u64) -> Option<*const T> {
    let ptr = std::ptr::with_exposed_provenance::<T>(usize::try_from(address).ok()?);
    (!ptr.is_null() && ptr.is_aligned()).then_some(ptr)
}

// The RGB bytes in default and indexed colors are only fallback snapshots.
// Prefer the palette OpenTUI already holds; never issue terminal queries here.
fn rgb(raw: [u16; 4], palette: &TerminalPalette, foreground: bool) -> [u8; 3] {
    let color = Color::from_raw(raw);
    let resolved = match color.intent() {
        Intent::Default if foreground => palette.foreground,
        Intent::Default => palette.background,
        Intent::Indexed(slot) => palette.colors.get(usize::from(slot)).copied().flatten(),
        Intent::Rgb if !foreground && color.a == 0 => palette.background,
        Intent::Rgb => None,
    }
    .unwrap_or(color);
    [resolved.r, resolved.g, resolved.b]
}

// The palette is fixed for one captured frame. Keep only each plane's latest resolved color.
fn cached_rgb(
    raw: [u16; 4],
    palette: &TerminalPalette,
    foreground: bool,
    cache: &mut Option<([u16; 4], [u8; 3])>,
) -> [u8; 3] {
    if let Some((previous, value)) = *cache && previous == raw {
        return value;
    }
    let value = rgb(raw, palette, foreground);
    *cache = Some((raw, value));
    value
}

pub(super) fn capture(app: &App, rect: (u32, u32, u32, u32)) -> Option<Vec<Vec<Cell>>> {
    let (x, y, width, height) = rect;
    if width == 0 || height == 0 || height > 4096 || width.checked_mul(height)? > MAX_VIEW {
        return None;
    }
    let session = app.session();
    let palette = app.palette().unwrap_or_default();
    let mut snapshot = sys::ot_buffer_lease_snapshot::default();
    // SAFETY: the native handle belongs to this live, thread-bound session.
    // The output is an initialized ABI record. No rendering occurs during the lease.
    let status = unsafe {
        sys::ot_session_acquire_buffer_lease(
            session.context().as_raw(),
            &session.handle(),
            sys::OT_SESSION_BUFFER_CURRENT,
            &mut snapshot,
        )
    };
    if status != sys::OT_OK {
        return None;
    }
    let lease = Lease { session, snapshot };
    let s = &lease.snapshot;
    let total = s.width.checked_mul(s.height)?;
    let right = x.checked_add(width)?;
    let bottom = y.checked_add(height)?;
    if total > MAX_FRAME || right > s.width || bottom > s.height {
        return None;
    }
    let count = total as usize;
    // SAFETY: the live lease pins all four row-major planes for count cells,
    // bounded above even on 32-bit hosts. Each color is four native u16 words.
    // Only shared reads occur. No borrowed data escapes this function.
    let (chars, fg, bg, attrs) = unsafe {
        (
            std::slice::from_raw_parts(pointer::<u32>(s.char_ptr)?, count),
            std::slice::from_raw_parts(pointer::<[u16; 4]>(s.fg_ptr)?, count),
            std::slice::from_raw_parts(pointer::<[u16; 4]>(s.bg_ptr)?, count),
            std::slice::from_raw_parts(pointer::<u32>(s.attributes_ptr)?, count),
        )
    };
    let mut resolved = None;
    let mut foreground_cache = None;
    let mut background_cache = None;
    let mut rows = Vec::with_capacity(height as usize);
    for row in y..bottom {
        let start = (row * s.width + x) as usize;
        let end = start + width as usize;
        let chars = chars.get(start..end)?;
        let foreground = fg.get(start..end)?;
        let background = bg.get(start..end)?;
        let attrs = attrs.get(start..end)?;
        let mut line = Vec::with_capacity(chars.len());
        for (col, ((&character, &foreground), (&background, &attributes))) in chars
            .iter()
            .zip(foreground)
            .zip(background.iter().zip(attrs))
            .enumerate()
        {
            // Use the actual cell footprint. A terminal may give the same
            // character one or two columns depending on presentation.
            let kind = character & sys::OT_CELL_CHAR_KIND_MASK;
            let wide = kind != sys::OT_CELL_CHAR_CONTINUATION
                && chars.get(col + 1).is_some_and(|next| {
                    next & sys::OT_CELL_CHAR_KIND_MASK == sys::OT_CELL_CHAR_CONTINUATION
                });
            let (mut ch, mut mark) = match kind {
                0 => (char::from_u32(character)?, None),
                sys::OT_CELL_CHAR_GRAPHEME => {
                    if resolved.is_none() {
                        resolved = Some(Resolved::read(&lease, total)?);
                    }
                    resolved.as_mut()?.glyph(start + col)?
                }
                // A crop may start on the second cell. Keep the background.
                sys::OT_CELL_CHAR_CONTINUATION => (' ', None),
                _ => return None, // Inline image.
            };
            if ch.is_control() {
                ch = ' ';
                mark = None;
            }
            let (mut fg, mut bg) = (
                cached_rgb(foreground, &palette, true, &mut foreground_cache),
                cached_rgb(background, &palette, false, &mut background_cache),
            );
            if attributes & sys::OT_ATTR_INVERSE != 0 {
                std::mem::swap(&mut fg, &mut bg);
            }
            if attributes & sys::OT_ATTR_HIDDEN != 0 {
                ch = ' ';
                mark = None;
                fg = bg;
            }
            let style = (attributes
                & (sys::OT_ATTR_BOLD
                    | sys::OT_ATTR_DIM
                    | sys::OT_ATTR_ITALIC
                    | sys::OT_ATTR_UNDERLINE
                    | sys::OT_ATTR_STRIKETHROUGH)) as u8;
            line.push(Cell { ch, mark, wide, fg, bg, style });
        }
        rows.push(line);
    }
    Some(rows)
}

// The ABI only resolves the complete frame. Do this at most once, and only
// when the requested crop actually contains a pooled character.
struct Resolved {
    bytes: Vec<u8>,
    lengths: Vec<u8>,
    index: usize,
    offset: usize,
}

impl Resolved {
    fn read(lease: &Lease<'_>, total: u32) -> Option<Self> {
        let context = lease.session.context().as_raw();
        let handle = &lease.snapshot.lease;
        let mut size = 0;
        // SAFETY: this read uses the pinned lease and a writable size output.
        let status = unsafe { sys::ot_buffer_lease_get_real_char_size(context, handle, 0, &mut size) };
        if status != sys::OT_OK || size == 0 || size > MAX_TEXT {
            return None;
        }
        let mut bytes = vec![0; size as usize];
        let mut lengths = vec![0; total as usize];
        let mut written = 0;
        // SAFETY: buffers are distinct and hold exactly the supplied capacities.
        // Both calls omit line breaks and leave the leased planes untouched.
        let status = unsafe {
            sys::ot_buffer_lease_write_resolved_chars(
                context,
                handle,
                bytes.as_mut_ptr(),
                size,
                0,
                lengths.as_mut_ptr(),
                total,
                &mut written,
            )
        };
        if status != sys::OT_OK || written > size {
            return None;
        }
        bytes.truncate(written as usize);
        Some(Self { bytes, lengths, index: 0, offset: 0 })
    }

    // Each skipped cell is visited at most once. Its contents do not matter.
    fn glyph(&mut self, index: usize) -> Option<(char, Option<char>)> {
        for &length in self.lengths.get(self.index..index)? {
            self.offset += usize::from(length);
        }
        self.index = index;
        let end = self.offset + usize::from(*self.lengths.get(index)?);
        let mut chars = std::str::from_utf8(self.bytes.get(self.offset..end)?).ok()?.chars();
        // During motion keep a base and common combining accent. Joined
        // emoji retain the original footprint. Kitty shapes the resting text.
        let ch = chars.next().unwrap_or(' ');
        let mark = chars.next().filter(|c| matches!(*c, '\u{0300}'..='\u{036f}'));
        Some((ch, mark))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pooled_text_keeps_columns_after_accents_and_joined_emoji() {
        let clusters = ["xx", "е\u{301}", "🚀", "", "👩‍💻", "", "終", "", "a"];
        let mut text = Resolved {
            bytes: clusters.concat().into_bytes(),
            lengths: clusters.map(|s| s.len() as u8).to_vec(),
            index: 0,
            offset: 0,
        };
        assert_eq!(text.glyph(1), Some(('е', Some('\u{301}'))));
        assert_eq!(text.glyph(2), Some(('🚀', None)));
        assert_eq!(text.glyph(4), Some(('👩', None)));
        assert_eq!(text.glyph(6), Some(('終', None)));
        assert_eq!(text.glyph(8), Some(('a', None)));
        assert!(text.glyph(9).is_none());
    }

    #[test]
    fn terminal_palette_overrides_only_nonliteral_colors() {
        let palette = TerminalPalette {
            foreground: Some(Color::rgb(20, 40, 60)),
            background: Some(Color::rgb(1, 2, 3)),
            colors: vec![Some(Color::rgb(4, 5, 6))],
            ..Default::default()
        };
        assert_eq!(rgb(Color::DEFAULT_FOREGROUND.to_raw(), &palette, true), [20, 40, 60]);
        assert_eq!(rgb(Color::DEFAULT_BACKGROUND.to_raw(), &palette, false), [1, 2, 3]);
        assert_eq!(rgb(Color::TRANSPARENT.to_raw(), &palette, false), [1, 2, 3]);
        assert_eq!(rgb(Color::indexed(0).to_raw(), &palette, true), [4, 5, 6]);
        assert_eq!(rgb(Color::rgb(0, 0, 0).to_raw(), &palette, false), [0, 0, 0]);
        assert_eq!(rgb(Color::default_with(7, 8, 9).to_raw(), &TerminalPalette::default(), true), [7, 8, 9]);
    }
}
