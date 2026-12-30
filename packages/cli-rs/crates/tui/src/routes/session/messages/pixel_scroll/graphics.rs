//! Kitty uses a source crop and a destination offset within each cell.
//! Only replace our temporary placements, never the terminal's other images.
use super::{
    Grid,
    raster::{Cell, Raster},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use miniz_oxide::deflate::core::{
    CompressorOxide, TDEFLFlush, TDEFLStatus, compress_to_output, create_comp_flags_from_zip_params,
};
use opentui::native::Session;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;

const MAX_UPLOAD: usize = 640 * 1024;
type Strip = Vec<Vec<Cell>>;

const MAX_STRIP: usize = 8;

struct Row {
    cells: Vec<Cell>,
    image: u32,
    source: u32,
}

/// Adjacent rows of the same texture can move as one rectangle. If a
/// streamed update replaces a line in the middle, its neighbours remain
/// valid, with distinct placement IDs for the resulting fragments.
#[derive(Debug, PartialEq, Eq)]
struct Placement {
    image: u32,
    id: u32,
    cell: u32,
    offset: i32,
    crop: i32,
    height: i32,
}

fn placements(rows: &BTreeMap<i32, Row>, grid: Grid, top: i32) -> Option<Vec<Placement>> {
    let mut result: Vec<Placement> = vec![];
    if grid.rows == 0 {
        return Some(result);
    }
    let h = grid.h as i32;
    let start = top.div_euclid(h);
    let phase = top.rem_euclid(h);
    let extra = u32::from(phase != 0);
    let following_offset = if extra == 0 { 0 } else { h - phase };
    let mut visible = rows.range(start..);
    for i in 0..grid.rows + extra {
        let (&position, row) = visible.next()?;
        if position != start + i as i32 {
            return None;
        }
        // A fractional offset clips the first and last rows; the others keep their full height.
        let (cell, offset, crop, size) = if i == 0 {
            (0, 0, phase, h - phase)
        } else {
            (i - extra, following_offset, 0, if i == grid.rows { phase } else { h })
        };
        let crop = crop + row.source as i32 * h;
        if let Some(last) = result.last_mut()
            && last.image == row.image
            && last.crop + last.height == crop
        {
            last.height += size;
        } else {
            result.push(Placement { image: row.image, id: row.source + 1, cell, offset, crop, height: size });
        }
    }
    Some(result)
}

pub(super) struct Layer {
    session: Session,
    grid: Grid,
    rows: BTreeMap<i32, Row>,
    images: BTreeMap<u32, usize>,
    shown: HashSet<(u32, u32)>,
    // A successful placement reconciles images with the retained rows. Interpolation alone cannot change that set.
    images_changed: bool,
    queue: String,
}

impl Layer {
    pub(super) fn new(session: &Session, grid: Grid) -> Self {
        Self {
            session: session.clone(),
            grid,
            rows: BTreeMap::new(),
            images: BTreeMap::new(),
            shown: HashSet::new(),
            images_changed: false,
            queue: String::new(),
        }
    }

    pub(super) fn extend(&mut self, shown: i32, start: i32, lines: Strip, raster: &mut Raster) -> Option<()> {
        // Compare by transcript position, not by screen position. Only newly
        // exposed or edited rows need an upload on subsequent ticks.
        let keep = retained(shown, start, self.grid);
        let previous_rows = self.rows.len();
        self.rows.retain(|row, _| keep.contains(row));
        self.images_changed |= self.rows.len() != previous_rows;
        let dirty: Vec<_> = lines
            .into_iter()
            .enumerate()
            .filter_map(|(i, cells)| {
                let row = start + i as i32;
                (!self.rows.get(&row).is_some_and(|old| old.cells == cells)).then_some((row, cells))
            })
            .collect();
        let mut dirty = dirty.into_iter();
        if dirty.as_slice().is_empty() {
            return Some(());
        }
        self.images_changed = true;
        let mut encoder = StripEncoder::default();
        let mut allocated: usize = self.images.values().sum();
        let bytes_per_row = self.grid.width() as usize * self.grid.h as usize * 3;
        let strip_limit = (768 * 1024 / bytes_per_row).clamp(1, MAX_STRIP);
        while let Some(&(first, _)) = dirty.as_slice().first() {
            let id = rand::random::<u32>() | 0x8000_0000;
            if self.images.contains_key(&id) {
                return None;
            }
            let n = dirty
                .as_slice()
                .iter()
                .take(strip_limit)
                .enumerate()
                .take_while(|(offset, (row, _))| *row == first + *offset as i32)
                .count();
            // Count complete textures, including hidden portions of a strip
            // kept alive by only one row. A fragmented page falls back to text.
            allocated += n;
            let fits = allocated <= self.grid.rows as usize * 3;
            let mut upload = fits.then(|| encoder.begin(self.queue.len())).flatten();
            for i in 0..n {
                let (row, cells) = dirty.next()?;
                let pixels = raster.row(&cells)?;
                // Borrow raster storage directly. On an upload failure, still retain the same raster rows
                // before discarding the layer as the old aggregate path did.
                upload = upload.filter(|&limit| encoder.feed(&pixels, limit, i + 1 == n));
                self.rows.insert(row, Row { cells, image: id, source: i as u32 });
            }
            if !fits {
                return None;
            }
            self.images.insert(id, n);
            upload?;
            encoder.finish(&mut self.queue, id, self.grid.width(), n as u32 * self.grid.h)?;
        }
        Some(())
    }

    pub(super) fn paint(&mut self, top: i32) -> Option<()> {
        let grid = self.grid;
        let next = placements(&self.rows, grid, top)?;
        let shown: HashSet<_> = next.iter().map(|p| (p.image, p.id)).collect();
        let retained = self.images_changed.then(|| self.rows.values().map(|row| row.image).collect::<HashSet<_>>());
        self.queue.push_str("\x1b[?2026h\x1b7");
        // Kitty replaces placements with the same (image, placement) pair.
        // Only remove rectangles that actually left this frame.
        for (id, p) in self.shown.difference(&shown) {
            if retained.as_ref().map_or_else(|| self.images.contains_key(id), |images| images.contains(id)) {
                write!(self.queue, "\x1b_Ga=d,d=i,i={id},p={p},q=2\x1b\\").ok()?;
            }
        }
        if let Some(retained) = &retained {
            for id in self.images.keys() {
                if !retained.contains(id) {
                    write!(self.queue, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\").ok()?;
                }
            }
        }
        let x = grid.x + 1;
        let width = grid.width();
        for Placement { image, id, cell, offset, crop, height } in next {
            let y = grid.y + 1 + cell;
            write!(
                self.queue,
                "\x1b[{y};{x}H\x1b_Ga=p,i={image},p={id},q=2,C=1,z=1,Y={offset},y={crop},w={width},h={height}\x1b\\"
            )
            .ok()?;
        }
        self.queue.push_str("\x1b8\x1b[?2026l");
        self.session.write(self.queue.as_bytes()).ok()?;
        self.queue.clear();
        if let Some(retained) = retained {
            self.images.retain(|id, _| retained.contains(id));
            self.images_changed = false;
        }
        self.shown = shown;
        Some(())
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        if self.images.is_empty() {
            return;
        }
        let mut clear = String::from("\x1b[?2026h");
        for id in self.images.keys() {
            let _ = write!(clear, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
        }
        clear.push_str("\x1b[?2026l");
        let _ = self.session.write(clear.as_bytes());
    }
}

fn retained(shown: i32, target: i32, grid: Grid) -> std::ops::RangeInclusive<i32> {
    let first = shown.div_euclid(grid.h as i32);
    let last = first + i32::from(shown.rem_euclid(grid.h as i32) != 0);
    first.min(target)..=last.max(target) + grid.rows as i32 - 1
}

#[cfg(test)]
fn place(at: i32, cell: i32, height: i32) -> Option<(u32, i32, i32, i32)> {
    let start = at.max(0);
    let size = (at + cell).min(height) - start;
    (size > 0).then(|| ((start / cell) as u32, start % cell, start - at, size))
}

/// Scratch for one batch; neither the compressor nor its output stays with the overlay.
#[derive(Default)]
struct StripEncoder {
    compressor: Option<CompressorOxide>,
    compressed: Vec<u8>,
}

impl StripEncoder {
    fn begin(&mut self, out_len: usize) -> Option<usize> {
        // Even ignoring the first packet's image metadata, each upload needs framing and a nonempty payload.
        // Abort as soon as the compressed stream cannot fit the remaining Base64 payload budget.
        const MIN_FRAMING: usize = "\x1b_Gq=2,m=0;\x1b\\".len();
        let remaining = MAX_UPLOAD.checked_sub(out_len)?.checked_sub(MIN_FRAMING)?;
        let limit = (remaining / 4) * 3;
        if limit == 0 {
            return None;
        }
        match &mut self.compressor {
            Some(compressor) => {
                // Each image still has an independent zlib stream.
                compressor.reset();
            }
            slot => {
                *slot = Some(CompressorOxide::new(create_comp_flags_from_zip_params(1, 1, 0)));
            }
        }
        self.compressed.clear();
        Some(limit)
    }

    fn feed(&mut self, rgb: &[u8], limit: usize, last: bool) -> bool {
        let Some(compressor) = &mut self.compressor else { return false };
        let compressed = &mut self.compressed;
        let flush = if last { TDEFLFlush::Finish } else { TDEFLFlush::None };
        let (status, consumed) = compress_to_output(compressor, rgb, flush, |block| {
            if block.len() > limit - compressed.len() {
                return false;
            }
            compressed.extend_from_slice(block);
            true
        });
        consumed == rgb.len() && status == if last { TDEFLStatus::Done } else { TDEFLStatus::Okay }
    }

    fn finish(&self, out: &mut String, id: u32, w: u32, h: u32) -> Option<()> {
        packet(out, id, &self.compressed, w, h);
        (out.len() <= MAX_UPLOAD).then_some(())
    }

    #[cfg(test)]
    fn upload(&mut self, out: &mut String, id: u32, rgb: &[u8], w: u32, h: u32) -> Option<()> {
        let limit = self.begin(out.len())?;
        self.feed(rgb, limit, true).then_some(())?;
        self.finish(out, id, w, h)
    }

}

fn packet(out: &mut String, id: u32, compressed: &[u8], w: u32, h: u32) {
    // Non-final chunks must end on a Base64 quantum, so only the last chunk can be padded.
    const ENCODED_CHUNK: usize = 4096;
    let mut encoded = [0; ENCODED_CHUNK];
    let mut chunks = compressed.chunks(ENCODED_CHUNK / 4 * 3).peekable();
    let mut first = true;
    while let Some(chunk) = chunks.next() {
        let len = STANDARD.encode_slice(chunk, &mut encoded).expect("base64 chunk fits");
        out.push_str("\x1b_G");
        if first {
            first = false;
            let _ = write!(out, "a=t,i={id},o=z,f=24,s={w},v={h},");
        }
        let more = u8::from(chunks.peek().is_some());
        let _ = write!(out, "q=2,m={more};");
        out.push_str(std::str::from_utf8(&encoded[..len]).expect("base64 is ASCII"));
        out.push_str("\x1b\\");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_reversals_keep_both_visible_edges_and_bound_storage() {
        let grid = Grid { x: 3, y: 2, cols: 76, rows: 20, w: 8, h: 17 };
        for pixel in -430..=430 {
            let row = i32::div_euclid(pixel, 17);
            for target in row - 19..=row + 19 {
                let range = retained(pixel, target, grid);
                assert!(range.contains(&row));
                assert!(range.contains(&(pixel + grid.height() as i32 - 1).div_euclid(17)));
                assert!(range.contains(&target) && range.contains(&(target + 19)));
                assert!(range.count() <= 40);
            }
        }
    }

    #[test]
    fn adjacent_rows_move_together_even_at_fractional_offsets_and_after_a_partial_repaint() {
        let grid = Grid { x: 4, y: 2, cols: 82, rows: 35, w: 10, h: 21 };
        let mut rows = BTreeMap::new();
        for i in -36i32..72 {
            let image = (i.div_euclid(8) + 16) as u32;
            rows.insert(i, Row { cells: vec![], image, source: i.rem_euclid(8) as u32 });
        }
        assert_eq!(placements(&rows, grid, 0).unwrap().len(), 5);
        rows.insert(2, Row { cells: vec![], image: 100, source: 0 });
        let split = placements(&rows, grid, 0).unwrap();
        assert_eq!(split.len(), 7);
        assert_eq!(split[0].image, split[2].image);
        assert_ne!(split[0].id, split[2].id);
        for top in -735..=735 {
            let frame = placements(&rows, grid, top).unwrap();
            let mut edge = 0;
            let mut ids = HashSet::new();
            for p in &frame {
                assert!(ids.insert((p.image, p.id)));
                assert_eq!(p.cell as i32 * 21 + p.offset, edge);
                assert!(p.height > 0 && p.crop >= 0 && p.crop + p.height <= 8 * 21);
                for pixel in 0..p.height {
                    let y = top + edge + pixel;
                    let row = &rows[&y.div_euclid(21)];
                    assert_eq!(p.image, row.image);
                    assert_eq!(p.crop + pixel, row.source as i32 * 21 + y.rem_euclid(21));
                }
                edge += p.height;
            }
            assert_eq!(edge, grid.height() as i32);
        }
        rows.remove(&3);
        assert!(placements(&rows, grid, 0).is_none());
    }

    #[test]
    fn layer_uploads_cached_and_new_rows_in_identical_strips() {
        let app = opentui::testing::TestApp::new(60, 10);
        let grid = Grid { x: 0, y: 0, cols: 60, rows: 8, w: 10, h: 21 };
        let Some(mut raster) = Raster::new(10, 21) else { return };
        let mut layer = Layer::new(app.app().session(), grid);
        let row = |color: u8| {
            vec![Cell {
                ch: ' ', mark: None, wide: false, style: 0,
                fg: [color; 3], bg: [color; 3],
            }; grid.cols as usize]
        };
        let mut lines: Vec<_> = (0..grid.rows).map(|i| row(i as u8)).collect();
        let cached: Vec<_> = lines.iter().map(|cells| raster.row(cells).unwrap().as_ptr()).collect();
        layer.extend(0, 0, lines.clone(), &mut raster).unwrap();
        for (cells, cached) in lines.iter().zip(cached) {
            assert_eq!(raster.row(cells).unwrap().as_ptr(), cached);
        }
        let mut expected = String::new();
        let mut rgb = Vec::new();
        let mut encoder = StripEncoder::default();
        let id = layer.rows[&0].image;
        for (i, cells) in lines.iter().enumerate() {
            let current = &layer.rows[&(i as i32)];
            assert_eq!(current.image, id);
            assert_eq!(current.source, i as u32);
            rgb.extend_from_slice(&raster.row(cells).unwrap());
        }
        encoder.upload(&mut expected, id, &rgb, grid.width(), grid.height()).unwrap();
        assert_eq!(layer.queue, expected);
        layer.queue.clear();

        lines[3] = row(100);
        layer.extend(0, 0, lines.clone(), &mut raster).unwrap();
        let changed = &layer.rows[&3];
        assert_ne!(changed.image, id);
        assert_eq!(changed.source, 0);
        expected.clear();
        encoder.upload(
            &mut expected, changed.image, &raster.row(&lines[3]).unwrap(), grid.width(), grid.h,
        ).unwrap();
        assert_eq!(layer.queue, expected);

        // A failed packet keeps the image ID registered for Layer::drop, with no queued new bytes.
        layer.queue = "x".repeat(MAX_UPLOAD - 4);
        lines[4] = row(101);
        assert!(layer.extend(0, 0, lines.clone(), &mut raster).is_none());
        let rejected = layer.rows[&4].image;
        assert_eq!(layer.images.get(&rejected), Some(&1));
        assert_eq!(layer.rows[&4].cells, lines[4]);
        assert_eq!(layer.queue, "x".repeat(MAX_UPLOAD - 4));

        // A retained-texture cap rejection still records the raster row but does not register an unsent texture.
        layer.queue.clear();
        layer.images.insert(id, grid.rows as usize * 3);
        lines[5] = row(102);
        assert!(layer.extend(0, 0, lines.clone(), &mut raster).is_none());
        let oversized = layer.rows[&5].image;
        assert!(!layer.images.contains_key(&oversized));
        assert_eq!(layer.rows[&5].cells, lines[5]);
        assert!(layer.queue.is_empty());
    }

    #[test]
    fn row_chunks_preserve_packets_and_budget_decisions() {
        let mut one = StripEncoder::default();
        let mut rows = StripEncoder::default();
        for len in [3, 97, 8192, 65536, 75600, 786432] {
            for kind in 0..4 {
                let rgb: Vec<_> = (0..len as u32)
                    .map(|i| match kind {
                        0 => 0,
                        1 => (i % 97) as u8,
                        2 => i.wrapping_mul(23).rotate_left(i % 31) as u8,
                        _ => (i.wrapping_mul(0x9e3779b9) ^ (i >> 7)) as u8,
                    })
                    .collect();
                for chunk in [3, 7, 64, 4096, 16384, 75600] {
                    for prefix in [0, MAX_UPLOAD - 100, MAX_UPLOAD - 4] {
                        let mut expected = "x".repeat(prefix);
                        let mut actual = expected.clone();
                        let expected_ok = one.upload(&mut expected, 42, &rgb, 200, 200).is_some();
                        let actual_ok = rows.begin(actual.len()).is_some_and(|limit| {
                            let mut chunks = rgb.chunks(chunk).peekable();
                            while let Some(row) = chunks.next() {
                                if !rows.feed(row, limit, chunks.peek().is_none()) {
                                    return false;
                                }
                            }
                            rows.finish(&mut actual, 42, 200, 200).is_some()
                        });
                        assert_eq!(actual_ok, expected_ok);
                        assert_eq!(actual, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn upload_keeps_the_wire_and_falls_back_before_overfilling_the_queue() {
        let rgb: Vec<u8> = (0..120_000u32).map(|i| i.wrapping_mul(23).rotate_left(i % 31) as u8).collect();
        let mut encoder = StripEncoder::default();
        let mut normal = String::new();
        encoder.upload(&mut normal, 42, &rgb, 200, 200).unwrap();
        let mut full = "x".repeat(MAX_UPLOAD - 4);
        assert!(encoder.upload(&mut full, 42, &rgb, 200, 200).is_none());
        assert_eq!(full.len(), MAX_UPLOAD - 4);
        let mut too_large_after_compression = "x".repeat(MAX_UPLOAD - 1024);
        assert!(encoder.upload(&mut too_large_after_compression, 42, &rgb, 200, 200).is_none());
        assert_eq!(too_large_after_compression.len(), MAX_UPLOAD - 1024);

        let mut exact = "x".repeat(MAX_UPLOAD - normal.len());
        encoder.upload(&mut exact, 42, &rgb, 200, 200).unwrap();
        assert_eq!(exact.len(), MAX_UPLOAD);
        assert!(exact.ends_with(&normal));
    }

    #[test]
    fn uploads_are_chunked_lossless_rgb() {
        let mut rng = 5334_u32;
        let rgb = (0..768 * 17 * 3)
            .map(|_| {
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                (rng >> 24) as u8
            })
            .collect::<Vec<_>>();
        let mut out = String::new();
        StripEncoder::default().upload(&mut out, 42, &rgb, 768, 17).unwrap();
        let mut data = String::new();
        let mut commands = out.split_terminator("\x1b\\").peekable();
        while let Some(cmd) = commands.next() {
            let (control, payload) = cmd.split_once(';').unwrap();
            if data.is_empty() {
                assert!(control.starts_with("\x1b_Ga=t,i=42,o=z,f=24,s=768,v=17,"));
            }
            assert!(payload.len() <= 4096);
            assert!(control.ends_with(if commands.peek().is_some() { "m=1" } else { "m=0" }));
            data.push_str(payload);
        }
        assert!(data.len() > 4096);
        // Chunked encoding must be byte-identical to encoding the complete stream once.
        assert_eq!(data, STANDARD.encode(miniz_oxide::deflate::compress_to_vec_zlib(&rgb, 1)));
        let bytes = STANDARD.decode(data).unwrap();
        assert_eq!(miniz_oxide::inflate::decompress_to_vec_zlib(&bytes).unwrap(), rgb);
    }

    #[test]
    fn any_fraction_of_a_row_covers_only_the_transcript() {
        for cell in [13_i32, 19, 24, 31] {
            for top in -5 * cell..5 * cell {
                let mut next = 0;
                for i in 0..=17 {
                    let at = (top.div_euclid(cell) + i) * cell - top;
                    let Some((row, y, crop, size)) = place(at, cell, cell * 17) else {
                        continue;
                    };
                    assert_eq!(row as i32 * cell + y, next);
                    assert!(crop >= 0 && crop + size <= cell);
                    assert!(size > 0 && y < cell);
                    next += size;
                }
                assert_eq!(next, cell * 17);
            }
        }
    }
}
