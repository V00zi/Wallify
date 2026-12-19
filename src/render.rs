//! Pure CPU rendering: a cell function plus a blitter that only touches changed cells.

use ab_glyph::{Font, FontVec, PxScale, ScaleFont, point};

/// 0 is blank, otherwise 1 + level * GLYPHS + glyph.
pub type Cell = u16;
/// Never produced by an effect, so every cell holding it gets redrawn.
pub const DIRTY: Cell = Cell::MAX;

const GLYPHS: u32 = 94; // '!'..='~'
const COLORS: [[u8; 3]; 6] = [
    [0, 40, 12],
    [0, 75, 24],
    [0, 115, 38],
    [0, 160, 55],
    [40, 215, 90],
    [210, 255, 220],
];

fn hash(a: u32, b: u32, c: u32) -> u32 {
    let mut h = a.wrapping_mul(0x9E37_79B1) ^ b.wrapping_mul(0x85EB_CA77) ^ c.wrapping_mul(0xC2B2_AE3D);
    h = (h ^ (h >> 15)).wrapping_mul(0x2C1B_3C6D);
    h = (h ^ (h >> 12)).wrapping_mul(0x297A_2D39);
    h ^ (h >> 15)
}

/// The wallpaper itself: which character is at (col, row) at a given tick.
/// Replace this function to make a different wallpaper.
pub fn rain(col: u32, row: u32, rows: u32, tick: u64) -> Cell {
    let h = hash(col, 0, 0);
    let speed = 2 + h % 5; // quarter rows per tick
    let len = 8 + (h >> 8) % 24;
    let span = u64::from(rows + len + (h >> 16) % rows);
    let pos = tick * u64::from(speed) / 4 + u64::from(hash(col, 1, 0));
    let (cycle, head) = (pos / span, (pos % span) as u32);

    if row > head || head - row >= len {
        return 0;
    }
    let top = COLORS.len() as u32 - 1;
    let behind = head - row;
    let level = if behind == 0 { top } else { (len - behind) * top / (len + 1) };
    (1 + level * GLYPHS + hash(col, row, cycle as u32) % GLYPHS) as Cell
}

/// Every glyph at every brightness, rasterised once as XRGB pixels.
pub struct Atlas {
    pub cell_w: usize,
    pub cell_h: usize,
    pixels: Vec<u8>,
}

impl Atlas {
    pub fn new(font: &FontVec, cell_h: usize) -> Self {
        let scale = PxScale::from(cell_h as f32);
        let scaled = font.as_scaled(scale);
        let cell_w = (scaled.h_advance(font.glyph_id('M')).ceil() as usize).max(1);
        let cell_bytes = cell_w * cell_h * 4;
        let mut pixels = vec![0; cell_bytes * (1 + COLORS.len() * GLYPHS as usize)];

        for glyph in 0..GLYPHS as usize {
            let id = font.glyph_id((b'!' + glyph as u8) as char);
            let Some(outline) = font.outline_glyph(id.with_scale_and_position(scale, point(0.0, scaled.ascent())))
            else {
                continue;
            };
            let min = outline.px_bounds().min;
            outline.draw(|gx, gy, coverage| {
                let (x, y) = (min.x as i32 + gx as i32, min.y as i32 + gy as i32);
                if x < 0 || y < 0 || x >= cell_w as i32 || y >= cell_h as i32 {
                    return;
                }
                for (level, [r, g, b]) in COLORS.iter().enumerate() {
                    let cell = 1 + level * GLYPHS as usize + glyph;
                    let at = cell * cell_bytes + (y as usize * cell_w + x as usize) * 4;
                    let shade = |c: &u8| (f32::from(*c) * coverage.min(1.0)) as u8;
                    pixels[at..at + 3].copy_from_slice(&[shade(b), shade(g), shade(r)]);
                }
            });
        }
        Self { cell_w, cell_h, pixels }
    }

    /// Copies one cell into the canvas, clipped at the right and bottom edges.
    fn blit(&self, canvas: &mut [u8], (w, h): (usize, usize), (col, row): (usize, usize), cell: Cell) {
        let (x, y) = (col * self.cell_w, row * self.cell_h);
        let src_stride = self.cell_w * 4;
        let src = &self.pixels[usize::from(cell) * src_stride * self.cell_h..];
        let len = self.cell_w.min(w - x) * 4;
        for line in 0..self.cell_h.min(h - y) {
            let dst = ((y + line) * w + x) * 4;
            canvas[dst..dst + len].copy_from_slice(&src[line * src_stride..][..len]);
        }
    }

    /// Brings a canvas that currently shows `shown` up to date with `next`.
    pub fn paint(&self, canvas: &mut [u8], size: (usize, usize), cols: usize, shown: &mut [Cell], next: &[Cell]) {
        for (i, (old, &new)) in shown.iter_mut().zip(next).enumerate() {
            if *old != new {
                self.blit(canvas, size, (i % cols, i / cols), new);
                *old = new;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (usize, usize) = (333, 205); // deliberately not a multiple of the cell size

    fn grid(cols: usize, rows: usize, tick: u64) -> Vec<Cell> {
        (0..cols * rows).map(|i| rain((i % cols) as u32, (i / cols) as u32, rows as u32, tick)).collect()
    }

    #[test]
    fn partial_updates_match_full_redraw() {
        let atlas = Atlas::new(&crate::load_font().unwrap(), 20);
        let (cols, rows) = (SIZE.0.div_ceil(atlas.cell_w), SIZE.1.div_ceil(atlas.cell_h));
        let mut canvas = vec![7; SIZE.0 * SIZE.1 * 4];
        let mut shown = vec![DIRTY; cols * rows];
        for tick in 0..200 {
            let next = grid(cols, rows, tick);
            atlas.paint(&mut canvas, SIZE, cols, &mut shown, &next);

            let mut full = vec![7; canvas.len()];
            atlas.paint(&mut full, SIZE, cols, &mut vec![DIRTY; cols * rows], &next);
            assert!(canvas == full, "tick {tick}: partial redraw differs");
        }
    }

    #[test]
    fn rain_leaves_most_cells_alone() {
        let changed: usize = (0..500)
            .map(|t| grid(192, 54, t).iter().zip(grid(192, 54, t + 1)).filter(|(a, b)| *a != b).count())
            .sum();
        let share = changed as f64 / (500 * 192 * 54) as f64;
        println!("{:.1}% of cells change per tick", share * 100.0);
        assert!(share > 0.0 && share < 0.2);
    }
}
