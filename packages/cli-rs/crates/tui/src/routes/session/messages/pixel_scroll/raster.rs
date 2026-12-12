//! RGB24 cells for one terminal row. Use one Raster per grid geometry.
use freetype::{Face, Library, bitmap::PixelMode, face::LoadFlag};
use opentui::sys;
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    process::Command,
    sync::OnceLock,
};
use zeno::{Command as PathCommand, Mask, PathBuilder};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Cell {
    pub ch: char,
    pub style: u8,
    pub fg: [u8; 3],
    pub bg: [u8; 3],
}

const ROW_BUDGET: usize = 4 * 1024 * 1024;

pub(crate) struct Raster {
    fonts: [Option<Face>; 4],
    baseline: i32,
    width: usize,
    height: usize,
    tiles: HashMap<Cell, Box<[u8]>>,
    fifo: VecDeque<Cell>,
    limit: usize,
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
        let limit = (1024 * 1024 / (width * height * 3)).min(512);
        Some(Self {
            fonts,
            baseline,
            width,
            height,
            tiles: HashMap::new(),
            fifo: VecDeque::new(),
            limit,
            rows: VecDeque::new(),
            row_bytes: 0,
        })
    }

    pub fn row(&mut self, cells: &[Cell]) -> Option<Vec<u8>> {
        if cells.is_empty() {
            return Some(Vec::new());
        }
        let line = self.width * 3;
        let stride = cells.len().checked_mul(line)?;
        let len = stride.checked_mul(self.height)?;
        if len > 16 * 1024 * 1024 {
            return None;
        }
        // A scrolling viewport revisits the same lines with a different crop.
        // Compare complete cells, including colours. No hash can alias a row.
        if let Some((_, bytes)) = self.rows.iter().rev().find(|(row, _)| row.as_ref() == cells) {
            return Some(bytes.to_vec());
        }
        let mut rgb = vec![0; len];
        for (i, &cell) in cells.iter().enumerate() {
            let decorated = u32::from(cell.style) & (sys::OT_ATTR_UNDERLINE | sys::OT_ATTR_STRIKETHROUGH) != 0;
            let key = if (!decorated && (cell.ch.is_whitespace() || cell.ch.is_control())) || cell.fg == cell.bg {
                Cell { ch: ' ', style: 0, fg: cell.bg, bg: cell.bg }
            } else {
                cell
            };
            let tile = if let Some(tile) = self.tiles.get(&key) {
                tile
            } else {
                let data = self.tile(key)?;
                if self.tiles.len() == self.limit {
                    self.tiles.remove(&self.fifo.pop_front()?);
                }
                self.fifo.push_back(key);
                self.tiles.entry(key).or_insert(data)
            };
            for (source, target) in tile.chunks_exact(line).zip(rgb[i * line..].chunks_mut(stride)) {
                target[..line].copy_from_slice(source);
            }
        }
        let cost = rgb.len() + std::mem::size_of_val(cells);
        if cost <= ROW_BUDGET {
            while self.row_bytes + cost > ROW_BUDGET || self.rows.len() >= 64 {
                let (old, data) = self.rows.pop_front()?;
                self.row_bytes -= data.len() + std::mem::size_of_val(old.as_ref());
            }
            self.row_bytes += cost;
            self.rows.push_back((cells.into(), rgb.as_slice().into()));
        }
        Some(rgb)
    }

    fn tile(&self, cell: Cell) -> Option<Box<[u8]>> {
        let pixels = self.width * self.height;
        let style = u32::from(cell.style);
        if matches!(cell.ch, ' ' | '\u{2800}') && style == 0 {
            return Some(cell.bg.repeat(pixels).into_boxed_slice());
        }
        let mut alpha = vec![0; pixels];
        if matches!(cell.ch, '\u{2801}'..='\u{28ff}') {
            let mut path = Vec::new();
            braille(&mut path, cell.ch as u8, self.width, self.height);
            Mask::new(&path).size(self.width as u32, self.height as u32).render_into(&mut alpha, None);
        } else if !cell.ch.is_whitespace() && cell.ch != '\u{2800}' {
            let index = usize::from(style & sys::OT_ATTR_BOLD != 0) + 2 * usize::from(style & sys::OT_ATTR_ITALIC != 0);
            let face = self.fonts[index].as_ref().or(self.fonts[0].as_ref())?;
            let glyph = face.get_char_index(cell.ch as usize)?;
            face.load_glyph(glyph, FLAGS).ok()?;
            let slot = face.glyph();
            let bitmap = slot.bitmap();
            if bitmap.pixel_mode().ok()? != PixelMode::Gray {
                return None;
            }
            let width = self.width.min(usize::try_from(bitmap.width()).ok()?);
            let pitch = usize::try_from(bitmap.pitch()).ok()?;
            let left = slot.bitmap_left().min((self.width - width) as i32);
            for row in 0..bitmap.rows() {
                let y = self.baseline - slot.bitmap_top() + row;
                if !(0..self.height as i32).contains(&y) {
                    continue;
                }
                let from = row as usize * pitch;
                for (col, a) in bitmap.buffer().get(from..from + width)?.iter().enumerate() {
                    let x = left + col as i32;
                    if (0..self.width as i32).contains(&x) {
                        alpha[y as usize * self.width + x as usize] = *a;
                    }
                }
            }
        }
        for (flag, y) in
            [(sys::OT_ATTR_UNDERLINE, self.baseline + 1), (sys::OT_ATTR_STRIKETHROUGH, self.baseline * 2 / 3)]
        {
            if style & flag != 0 && (0..self.height as i32).contains(&y) {
                let at = y as usize * self.width;
                alpha[at..at + self.width].fill(255);
            }
        }
        let colors = Linear::get();
        let mut data = Vec::with_capacity(pixels * 3);
        for amount in alpha {
            let amount = if style & sys::OT_ATTR_DIM != 0 { (f32::from(amount) * 0.4).round() as u8 } else { amount };
            for (fg, bg) in cell.fg.into_iter().zip(cell.bg) {
                data.push(colors.blend(fg, bg, amount));
            }
        }
        Some(data.into_boxed_slice())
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
        });
    });
}

fn font_files() -> &'static [FontFile; 4] {
    FILES.get_or_init(|| {
        ["", ":bold", ":italic", ":bold:italic"].map(|style| {
            let output = Command::new("fc-match")
                .args(["-f", "%{file}\n%{index}", &format!("DejaVu Sans Mono{style}")])
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let (file, index) = std::str::from_utf8(&output.stdout).ok()?.split_once('\n')?;
            let path = PathBuf::from(file);
            let info = path.metadata().ok()?;
            (info.is_file() && info.len() <= 16 * 1024 * 1024).then(|| (path, index.parse().unwrap_or(0)))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
