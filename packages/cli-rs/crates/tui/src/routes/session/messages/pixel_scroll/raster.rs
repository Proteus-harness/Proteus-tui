//! RGB24 cells for one terminal row. Use one Raster per grid geometry.
use freetype::{Face, Library, bitmap::PixelMode, face::LoadFlag};
use opentui::sys;
use std::{
    borrow::Cow,
    cell::OnceCell,
    collections::{HashMap, VecDeque},
    path::PathBuf,
    process::Command,
    sync::OnceLock,
};
use zeno::{Command as PathCommand, Mask, PathBuilder};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Cell {
    pub ch: char,
    pub mark: Option<char>,
    pub wide: bool,
    pub style: u8,
    pub fg: [u8; 3],
    pub bg: [u8; 3],
}

const TILE_BUDGET: usize = 1024 * 1024;
const ROW_BUDGET: usize = 4 * 1024 * 1024;

pub(crate) struct Raster {
    fonts: [Option<Face>; 4],
    fallback: OnceCell<Vec<Face>>,
    size: isize,
    baseline: i32,
    width: usize,
    height: usize,
    tiles: HashMap<Cell, Box<[u8]>>,
    fifo: VecDeque<Cell>,
    tile_bytes: usize,
    rows: VecDeque<(Box<[Cell]>, Box<[u8]>)>,
    row_bytes: usize,
}

impl Raster {
    pub fn new(width: usize, height: usize) -> Option<Self> {
        if !(1..=256).contains(&width) || !(1..=256).contains(&height) {
            return None;
        }
        let library = Library::init().ok()?;
        let files = font_files();
        let mut fonts = files.each_ref().map(|spec| {
            let (path, index) = spec.as_ref()?;
            library.new_face(path, *index).ok()
        });
        let normal = fonts[0].as_ref()?;
        if !normal.is_fixed_width() {
            return None;
        }
        let (size, baseline) = fit(normal, width as i32, height as i32)?;
        for font in &mut fonts[1..] {
            if let Some(face) = font
                && face.set_char_size(0, size, 96, 96).is_err()
            {
                *font = None;
            }
        }
        Some(Self {
            fonts,
            fallback: OnceCell::new(),
            size,
            baseline,
            width,
            height,
            tiles: HashMap::new(),
            fifo: VecDeque::new(),
            tile_bytes: 0,
            rows: VecDeque::new(),
            row_bytes: 0,
        })
    }

    /// Borrows a cached row for the strip upload; only uncached rows need owned bytes.
    pub fn row(&mut self, cells: &[Cell]) -> Option<Cow<'_, [u8]>> {
        if cells.is_empty() {
            return Some(Cow::Borrowed(&[]));
        }
        let line = self.width * 3;
        let stride = cells.len().checked_mul(line)?;
        let len = stride.checked_mul(self.height)?;
        if len > 16 * 1024 * 1024 {
            return None;
        }
        // A scrolling viewport revisits the same lines with a different crop.
        // Compare complete cells, including colours. No hash can alias a row.
        if let Some(index) = cached_row(&self.rows, cells) {
            return Some(Cow::Borrowed(&self.rows[index].1));
        }
        let padding = trailing_padding_start(cells);
        let mut rgb = vec![0; len];
        let mut i = 0;
        while i < padding {
            let mut cell = cells[i];
            if cell.ch == ' ' && let Some(end) = padding_run(cells, i, padding) {
                let bg = cells[i].bg;
                let key = Cell { ch: ' ', mark: None, wide: false, style: 0, fg: bg, bg };
                self.with_tile(key, |tile| {
                    fill_padding_run(&mut rgb[i * line..], tile, stride, line, (end - i) * line);
                })?;
                i = end;
                continue;
            }
            cell.wide &= i + 1 < cells.len();
            let span = if cell.wide { 2 } else { 1 };
            let decorated = u32::from(cell.style) & (sys::OT_ATTR_UNDERLINE | sys::OT_ATTR_STRIKETHROUGH) != 0;
            let key = if (!decorated && (cell.ch.is_whitespace() || cell.ch.is_control())) || cell.fg == cell.bg {
                Cell { ch: ' ', mark: None, style: 0, fg: cell.bg, ..cell }
            } else {
                cell
            };
            let bytes = span * line;
            self.with_tile(key, |tile| {
                for (source, target) in tile.chunks_exact(bytes).zip(rgb[i * line..].chunks_mut(stride)) {
                    target[..bytes].copy_from_slice(source);
                }
            })?;
            i += span;
        }
        if i < cells.len() {
            let bg = cells[i].bg;
            let key = Cell { ch: ' ', mark: None, wide: false, style: 0, fg: bg, bg };
            self.with_tile(key, |tile| {
                fill_padding_run(&mut rgb[i * line..], tile, stride, line, (cells.len() - i) * line);
            })?;
        }
        let cost = rgb.len() + std::mem::size_of_val(cells);
        if cost <= ROW_BUDGET {
            while self.row_bytes + cost > ROW_BUDGET || self.rows.len() >= 64 {
                let (old, data) = self.rows.pop_front()?;
                self.row_bytes -= data.len() + std::mem::size_of_val(old.as_ref());
            }
            self.row_bytes += cost;
            self.rows.push_back((cells.into(), rgb.into_boxed_slice()));
            return Some(Cow::Borrowed(&self.rows.back()?.1));
        }
        Some(Cow::Owned(rgb))
    }


    #[inline(always)]
    fn with_tile(&mut self, key: Cell, blit: impl FnOnce(&[u8])) -> Option<()> {
        let tile = if let Some(tile) = self.tiles.get(&key) {
            tile
        } else {
            let data = self.tile(key)?;
            while self.tiles.len() >= 512 || self.tile_bytes + data.len() > TILE_BUDGET {
                self.tile_bytes -= self.tiles.remove(&self.fifo.pop_front()?)?.len();
            }
            self.tile_bytes += data.len();
            self.fifo.push_back(key);
            self.tiles.entry(key).or_insert(data)
        };
        blit(tile);
        Some(())
    }

    fn tile(&self, cell: Cell) -> Option<Box<[u8]>> {
        let width = if cell.wide { self.width * 2 } else { self.width };
        let pixels = width * self.height;
        let style = u32::from(cell.style);
        if matches!(cell.ch, ' ' | '\u{2800}') && style == 0 {
            return Some(cell.bg.repeat(pixels).into_boxed_slice());
        }
        let mut alpha = vec![0; pixels];
        if matches!(cell.ch, '\u{2801}'..='\u{28ff}') {
            let mut path = Vec::new();
            braille(&mut path, cell.ch as u8, width, self.height);
            Mask::new(&path).size(width as u32, self.height as u32).render_into(&mut alpha, None);
        } else if !cell.ch.is_whitespace() && cell.ch != '\u{2800}' {
            let index = usize::from(style & sys::OT_ATTR_BOLD != 0) + 2 * usize::from(style & sys::OT_ATTR_ITALIC != 0);
            let normal = self.fonts[0].as_ref()?;
            let face = self.fonts[index].as_ref().unwrap_or(normal);
            let metrics = Tile { width, height: self.height, baseline: self.baseline };
            let mut paint = |ch, centered| {
                metrics.draw(&mut alpha, face, ch, centered)
                    || (index != 0 && metrics.draw(&mut alpha, normal, ch, centered))
                    || self.fallbacks().iter().any(|font| metrics.draw(&mut alpha, font, ch, centered))
            };
            if !paint(cell.ch, cell.wide) {
                // One missing glyph must not disable the whole viewport.
                paint(char::REPLACEMENT_CHARACTER, true);
            } else if let Some(mark) = cell.mark {
                paint(mark, true);
            }
        }
        for (flag, y) in
            [(sys::OT_ATTR_UNDERLINE, self.baseline + 1), (sys::OT_ATTR_STRIKETHROUGH, self.baseline * 2 / 3)]
        {
            if style & flag != 0 && (0..self.height as i32).contains(&y) {
                let at = y as usize * width;
                alpha[at..at + width].fill(255);
            }
        }
        Some(Linear::get().pixels(&alpha, cell.fg, cell.bg, style & sys::OT_ATTR_DIM != 0))
    }

    fn fallbacks(&self) -> &[Face] {
        self.fallback.get_or_init(|| {
            let Ok(library) = Library::init() else { return Vec::new() };
            fallback_files()
                .iter()
                .flatten()
                .filter_map(|(path, index)| {
                    let face = library.new_face(path, *index).ok()?;
                    face.set_char_size(0, self.size, 96, 96).ok()?;
                    Some(face)
                })
                .collect()
        })
    }
}

// A row usually revisits a similar line: keep the recent-row fast path,
// then reject rows with a different last visible cell before comparing every cell.
fn cached_row(rows: &VecDeque<(Box<[Cell]>, Box<[u8]>)>, cells: &[Cell]) -> Option<usize> {
    if rows.len() < 8 || cells.len() < 64 {
        return rows.iter().rposition(|(row, _)| row.as_ref() == cells);
    }
    let mut first = true;
    let mut probe = None;
    rows.iter().rposition(|(row, _)| {
        // Keep the hottest newest-row hit on the original comparison path.
        if std::mem::take(&mut first) {
            return row.as_ref() == cells;
        }
        // Early differences never need a visible-tail probe.
        if row.first() != cells.first() {
            return false;
        }
        let at = *probe.get_or_insert_with(|| {
            cells
                .iter()
                .rposition(|cell| cell.ch != ' ' || cell.wide || cell.style != 0)
                .unwrap_or(cells.len() - 1)
        });
        row.get(at) == Some(&cells[at])
            && row.get(cells.len() / 2) == Some(&cells[cells.len() / 2])
            && row.as_ref() == cells
    })
}

// Interior indentation and gaps use the same tile as trailing padding. A distant
// witness rejects short runs before inspecting the whole candidate prefix.
fn padding_run(cells: &[Cell], start: usize, limit: usize) -> Option<usize> {
    let bg = cells[start].bg;
    let plain = |cell: &Cell| cell.ch == ' ' && !cell.wide && cell.style == 0 && cell.bg == bg;
    if limit - start < 8 || !plain(&cells[start]) || !plain(&cells[start + 7]) {
        return None;
    }
    if !cells[start + 1..start + 7].iter().all(plain) {
        return None;
    }
    Some(start + 8 + cells[start + 8..limit].iter().take_while(|cell| plain(cell)).count())
}

/// Find the common padding run without changing which wide or decorated cells own pixels.
fn trailing_padding_start(cells: &[Cell]) -> usize {
    let Some(last) = cells.last() else { return 0 };
    let trailing = cells
        .iter()
        .rev()
        .take_while(|cell| cell.ch == ' ' && !cell.wide && cell.style == 0 && cell.bg == last.bg)
        .count();
    if trailing >= 8 { cells.len() - trailing } else { cells.len() }
}

#[inline(never)]
fn fill_padding_run(rgb: &mut [u8], tile: &[u8], stride: usize, line: usize, width: usize) {
    for (source, target) in tile.chunks_exact(line).zip(rgb.chunks_mut(stride)) {
        let target = &mut target[..width];
        target[..line].copy_from_slice(source);
        let mut filled = line;
        while filled < width {
            let next = filled.min(width - filled);
            target.copy_within(..next, filled);
            filled += next;
        }
    }
}

struct Tile {
    width: usize,
    height: usize,
    baseline: i32,
}

impl Tile {
    fn draw(&self, alpha: &mut [u8], face: &Face, ch: char, centered: bool) -> bool {
        let Some(glyph) = face.get_char_index(ch as usize) else { return false };
        if face.load_glyph(glyph, FLAGS).is_err() {
            return false;
        }
        let slot = face.glyph();
        let bitmap = slot.bitmap();
        if !matches!(bitmap.pixel_mode(), Ok(PixelMode::Gray)) || bitmap.pitch() <= 0 || bitmap.rows() <= 0 {
            return false;
        }
        let width = self.width.min(bitmap.width().max(0) as usize);
        let left = if centered {
            ((self.width - width) / 2) as i32
        } else {
            slot.bitmap_left().min((self.width - width) as i32)
        };
        // Clip the horizontal bitmap bounds once. Each packed scanline can then blend as two equal slices.
        let pitch = bitmap.pitch() as usize;
        let skip = left.saturating_neg().max(0) as usize;
        let x = left.max(0) as usize;
        let len = width.min(pitch).saturating_sub(skip).min(self.width.saturating_sub(x));
        if len == 0 {
            return false;
        }
        let mut ink = 0;
        for (row, pixels) in bitmap.buffer().chunks_exact(pitch).enumerate() {
            let y = self.baseline - slot.bitmap_top() + row as i32;
            if !(0..self.height as i32).contains(&y) {
                continue;
            }
            let at = y as usize * self.width + x;
            for (target, &a) in alpha[at..at + len].iter_mut().zip(&pixels[skip..skip + len]) {
                *target = (*target).max(a);
                ink |= a;
            }
        }
        ink != 0
    }
}

// Match a terminal's antialiased text in linear light. Interpolating the
// encoded bytes loses the dim edges of glyphs whenever an overlay appears.
struct Linear {
    light: [u16; 256],
    encoded: Vec<u8>,
}

impl Linear {
    fn get() -> &'static Self {
        static COLORS: OnceLock<Linear> = OnceLock::new();
        COLORS.get_or_init(|| {
            let light = std::array::from_fn(|v| {
                let x = v as f64 / 255.;
                let y = if x <= 0.04045 { x / 12.92 } else { ((x + 0.055) / 1.055).powf(2.4) };
                (y * 65535.).round() as u16
            });
            let encoded = (0..=65535)
                .map(|v| {
                    let x = f64::from(v) / 65535.;
                    let y = if x <= 0.0031308 { 12.92 * x } else { 1.055 * x.powf(1. / 2.4) - 0.055 };
                    (y * 255.).round() as u8
                })
                .collect();
            Self { light, encoded }
        })
    }
    fn pixels(&self, mask: &[u8], fg: [u8; 3], bg: [u8; 3], dim: bool) -> Box<[u8]> {
        // In a tile the linear foreground and background are fixed.
        // Factor b*255 + (f-b)*alpha + 127 once per channel. Its sum
        // stays within 0..=65535*255+127, including negative deltas.
        let channels: [(i32, i32); 3] = std::array::from_fn(|i| {
            let f = i32::from(self.light[fg[i] as usize]);
            let b = i32::from(self.light[bg[i] as usize]);
            (b * 255 + 127, f - b)
        });
        // The exact RGB size is known. Write each pixel into its final slot.
        let mut data = vec![0; mask.len() * 3];
        for (&amount, target) in mask.iter().zip(data.chunks_exact_mut(3)) {
            // round(2 * alpha / 5) has no half-integer ties for an integer alpha.
            // This integer form is identical to the float rounding for every u8.
            let amount = if dim { ((u16::from(amount) * 2 + 2) / 5) as u8 } else { amount };
            // Transparent and opaque pixels need no per-channel blend. Write each RGB pixel as one group.
            let rgb = match amount {
                0 => bg,
                255 => fg,
                _ => std::array::from_fn(|i| {
                    if fg[i] == bg[i] {
                        bg[i]
                    } else {
                        let (base, delta) = channels[i];
                        let index = (base + delta * i32::from(amount)) as u32 / 255;
                        self.encoded[index as usize]
                    }
                }),
            };
            target.copy_from_slice(&rgb);
        }
        data.into_boxed_slice()
    }

    #[cfg(test)]
    fn blend(&self, fg: u8, bg: u8, a: u8) -> u8 {
        if a == 0 || fg == bg {
            return bg;
        }
        if a == 255 {
            return fg;
        }
        let f = u32::from(self.light[fg as usize]);
        let b = u32::from(self.light[bg as usize]);
        self.encoded[((f * u32::from(a) + b * u32::from(255 - a) + 127) / 255) as usize]
    }
}

const FLAGS: LoadFlag = LoadFlag::TARGET_LIGHT.union(LoadFlag::RENDER);

// A terminal reports cell dimensions, not point size. Prefer whole point
// sizes and use the ascender of the matching face for the text baseline.
fn fit(face: &Face, width: i32, height: i32) -> Option<(isize, i32)> {
    let estimate = (width * 5 / 4).clamp(4, 72) as isize;
    for fraction in [0, 32, 16, 48] {
        for point in (estimate - 5).max(3)..=(estimate + 5).min(72) {
            let size = point * 64 + fraction;
            face.set_char_size(0, size, 96, 96).ok()?;
            face.load_char('M' as usize, LoadFlag::TARGET_LIGHT).ok()?;
            if (face.glyph().advance().x / 64) as i32 != width {
                continue;
            }
            let metrics = face.size_metrics()?;
            let baseline = (metrics.ascender / 64) as i32;
            face.load_char('_' as usize, FLAGS).ok()?;
            let underline = baseline + face.glyph().bitmap().rows() - face.glyph().bitmap_top();
            let scaled = (f64::from(face.height()) * metrics.y_scale as f64 / 4194304.).ceil() as i32;
            if scaled.max(underline) == height {
                return Some((size, baseline));
            }
        }
    }
    None
}

// The spinner uses Unicode Braille. Many monospace fonts omit that block.
fn braille(path: &mut Vec<PathCommand>, bits: u8, width: usize, height: usize) {
    let (dx, dy) = (width as f32 / 2., height as f32 / 4.);
    for (i, bit) in [1u8, 8, 2, 16, 4, 32, 64, 128].into_iter().enumerate() {
        if bits & bit != 0 {
            let center = ((i % 2) as f32 * dx + dx * 0.5, (i / 2) as f32 * dy + dy * 0.5);
            path.add_circle(center, dx.min(dy) * 0.32);
        }
    }
}

type FontFile = Option<(PathBuf, isize)>;
static FILES: OnceLock<[FontFile; 4]> = OnceLock::new();

pub(super) fn warm() {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        let _ = std::thread::Builder::new().name("tui-font".into()).spawn(|| {
            font_files();
            Linear::get();
            fallback_files();
        });
    });
}

fn font_files() -> &'static [FontFile; 4] {
    FILES.get_or_init(|| {
        ["", ":bold", ":italic", ":bold:italic"].map(|style| match_font(&format!("DejaVu Sans Mono{style}")))
    })
}

fn fallback_files() -> &'static [FontFile; 3] {
    static FILES: OnceLock<[FontFile; 3]> = OnceLock::new();
    FILES.get_or_init(|| ["DejaVu Sans", "Symbola:charset=1f680", "Droid Sans Fallback:charset=754c"].map(match_font))
}

fn match_font(pattern: &str) -> FontFile {
    let output = Command::new("fc-match").args(["-f", "%{file}\\n%{index}", pattern]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let (file, index) = std::str::from_utf8(&output.stdout).ok()?.split_once('\n')?;
    let path = PathBuf::from(file);
    let info = path.metadata().ok()?;
    (info.is_file() && info.len() <= 16 * 1024 * 1024).then(|| (path, index.parse().unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_or_missing_glyph_preserves_the_following_columns() {
        let Some(mut raster) = Raster::new(10, 21) else { return };
        let plain = Cell { ch: 'A', mark: None, wide: false, style: 0, fg: [220; 3], bg: [0; 3] };
        let accent = Cell { ch: 'е', mark: Some('\u{301}'), ..plain };
        let reference = raster.row(&[plain, accent]).unwrap().into_owned();
        let row_bytes = 10 * 3;
        for ch in ['漢', '🚀', '\u{10ffff}'] {
            let wide = Cell { ch, wide: true, ..plain };
            let cells = [wide, Cell { bg: [254; 3], ..plain }, plain, accent];
            let data = raster.row(&cells).unwrap().into_owned();
            assert_eq!(data.len(), 4 * row_bytes * 21);
            assert_eq!(data, raster.row(&cells).unwrap().as_ref());
            assert!(data.chunks_exact(4 * row_bytes).any(|row| row[..2 * row_bytes].iter().any(|&v| v > 0)));
            for (line, expected) in data.chunks_exact(4 * row_bytes).zip(reference.chunks_exact(2 * row_bytes)) {
                assert_eq!(&line[2 * row_bytes..], expected);
                assert!(!line[..2 * row_bytes].contains(&254));
            }
            assert_eq!(raster.row(&[wide]).unwrap().len(), row_bytes * 21);
            assert!(raster.tile_bytes <= TILE_BUDGET);
        }
    }

    #[test]
    fn cached_row_witness_keeps_the_last_exact_match() {
        let blank = Cell { ch: ' ', mark: None, wide: false, style: 0, fg: [7, 8, 9], bg: [4, 8, 12] };
        for width in [0, 1, 24, 63, 64, 120, 256] {
            for count in [0, 1, 7, 8, 48, 64] {
                let mut rows = VecDeque::new();
                let mut queries = Vec::new();
                for i in 0..count {
                    let mut row = vec![blank; width];
                    for (j, cell) in row.iter_mut().enumerate() {
                        if j % 7 == 0 {
                            cell.ch = 'a';
                        }
                        if j == i % width.max(1) {
                            cell.fg = [i as u8, 2, 3];
                            cell.mark = Some('́');
                        }
                    }
                    queries.push(row.clone());
                    rows.push_back((row.into_boxed_slice(), Box::from([])));
                }
                if let Some(first) = queries.first() {
                    rows.push_back((first.clone().into_boxed_slice(), Box::from([])));
                }
                queries.push(vec![blank; width]);
                queries.push(vec![blank; width + 1]);
                for mut query in queries {
                    let old = |query: &[Cell]| rows.iter().rposition(|(row, _)| row.as_ref() == query);
                    assert_eq!(cached_row(&rows, &query), old(&query));
                    if let Some(cell) = query.last_mut() {
                        cell.wide = true;
                    }
                    assert_eq!(cached_row(&rows, &query), old(&query));
                }
            }
        }
    }

    #[test]
    fn interior_padding_keeps_wide_cells_and_background_boundaries() {
        let mut raster = Raster {
            fonts: [None, None, None, None],
            fallback: OnceCell::new(),
            size: 0,
            baseline: 0,
            width: 8,
            height: 16,
            tiles: HashMap::new(),
            fifo: VecDeque::new(),
            tile_bytes: 0,
            rows: VecDeque::new(),
            row_bytes: 0,
        };
        let plain = Cell { ch: ' ', mark: None, wide: false, style: 0, fg: [7, 8, 9], bg: [4, 8, 12] };
        let wide = Cell { wide: true, bg: [23, 42, 97], ..plain };
        let changed = Cell { bg: [99, 0, 77], ..plain };
        for run in [7, 8, 9, 16, 63] {
            let cells = [wide, changed].into_iter()
                .chain(std::iter::repeat_n(plain, run))
                .chain([changed])
                .chain(std::iter::repeat_n(plain, run))
                .chain([wide, changed, changed])
                .collect::<Vec<_>>();
            let data = raster.row(&cells).unwrap();
            for pixels in data.chunks_exact(cells.len() * 8 * 3) {
                let mut i = 0;
                while i < cells.len() {
                    let cell = cells[i];
                    let span = if cell.wide && i + 1 < cells.len() { 2 } else { 1 };
                    assert!(pixels[i * 8 * 3..(i + span) * 8 * 3]
                        .chunks_exact(3).all(|pixel| pixel == cell.bg));
                    i += span;
                }
            }
        }
        let cells = vec![plain; 16];
        assert_eq!(padding_run(&cells, 0, 7), None);
        assert_eq!(padding_run(&cells, 0, 8), Some(8));
        let mut cells = cells;
        cells[3].style = sys::OT_ATTR_UNDERLINE as u8;
        assert_eq!(padding_run(&cells, 0, 16), None);
        cells[3] = changed;
        assert_eq!(padding_run(&cells, 0, 16), None);
    }

    #[test]
    fn trailing_padding_starts_after_the_consumed_wide_slot() {
        let mut raster = Raster {
            fonts: [None, None, None, None],
            fallback: OnceCell::new(),
            size: 0,
            baseline: 0,
            width: 8,
            height: 16,
            tiles: HashMap::new(),
            fifo: VecDeque::new(),
            tile_bytes: 0,
            rows: VecDeque::new(),
            row_bytes: 0,
        };
        let blank = Cell { ch: ' ', mark: None, wide: false, style: 0, fg: [7, 8, 9], bg: [4, 8, 12] };
        let wide = Cell { wide: true, bg: [23, 42, 97], ..blank };
        for pad in [1, 3, 7, 8, 9, 17, 64] {
            let cells = vec![wide].into_iter().chain(std::iter::repeat_n(blank, pad)).collect::<Vec<_>>();
            let bytes = raster.row(&cells).unwrap();
            for line in bytes.chunks_exact(cells.len() * 8 * 3) {
                assert!(line[..16 * 3].chunks_exact(3).all(|pixel| pixel == wide.bg));
                assert!(line[16 * 3..].chunks_exact(3).all(|pixel| pixel == blank.bg));
            }
        }
        assert_eq!(raster.tiles.len(), 2);
    }

    #[test]
    fn strip_row_borrows_the_pixels_kept_in_the_cache() {
        let mut raster = Raster {
            fonts: [None, None, None, None],
            fallback: OnceCell::new(),
            size: 0,
            baseline: 0,
            width: 8,
            height: 16,
            tiles: HashMap::new(),
            fifo: VecDeque::new(),
            tile_bytes: 0,
            rows: VecDeque::new(),
            row_bytes: 0,
        };
        let cells = [Cell { ch: ' ', mark: None, wide: false, style: 0, fg: [0; 3], bg: [4, 8, 12] }; 12];
        // A solid background needs no font. Both the first upload and later
        // strip uploads point to the one cached allocation.
        let first = raster.row(&cells).unwrap().as_ptr();
        let stored = raster.rows.back().unwrap().1.as_ptr();
        let again = raster.row(&cells).unwrap().as_ptr();
        assert_eq!(first, stored);
        assert_eq!(again, stored);
        assert_eq!(raster.rows.len(), 1);
    }

    #[test]
    fn antialiasing_is_in_linear_light() {
        let palette = Linear::get();
        for gray in 0..=255 {
            assert_eq!(palette.blend(gray, 8, 255), gray);
            assert_eq!(palette.blend(238, gray, 0), gray);
            assert_eq!(palette.blend(gray, gray, 129), gray);
        }
        assert_eq!(palette.blend(238, 8, 126), 174);
        assert_eq!(palette.blend(255, 0, 128), 188);
    }

    #[test]
    fn rgb_triplets_match_individual_channels_for_every_alpha() {
        let colors = Linear::get();
        let mask: Vec<u8> = (0..=255).collect();
        for (fg, bg) in [([212, 0, 127], [13, 0, 255]), ([255; 3], [0; 3]), ([30; 3], [30; 3])] {
            for dim in [false, true] {
                let pixels = colors.pixels(&mask, fg, bg, dim);
                for (&amount, rgb) in mask.iter().zip(pixels.chunks_exact(3)) {
                    let amount = if dim { (f32::from(amount) * 0.4).round() as u8 } else { amount };
                    let expected: [u8; 3] = std::array::from_fn(|i| colors.blend(fg[i], bg[i], amount));
                    assert_eq!(rgb, expected);
                }
            }
        }
    }

    #[test]
    fn braille_dots_follow_unicode_order() {
        for (bit, index) in [0usize, 2, 4, 1, 3, 5, 6, 7].into_iter().enumerate() {
            let mut path = Vec::new();
            braille(&mut path, 1 << bit, 8, 16);
            let mut alpha = [0; 8 * 16];
            Mask::new(&path).size(8, 16).render_into(&mut alpha, None);
            for i in 0..8 {
                let center = (2 + i / 2 * 4) * 8 + 2 + i % 2 * 4;
                assert_eq!(alpha[center] > 0, i == index);
            }
        }
    }
}
