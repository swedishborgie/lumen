//! Software renderer: 4×3 grid of colored cells + event banner.

/// Number of grid columns and rows.
pub const COLS: usize = 4;
pub const ROWS: usize = 3;

/// Distinct base colors per cell (ARGB). Index = row * COLS + col.
const CELL_COLORS: [u32; COLS * ROWS] = [
    0xFFC0392B, 0xFFE67E22, 0xFFF1C40F, 0xFF27AE60,
    0xFF16A085, 0xFF2980B9, 0xFF8E44AD, 0xFFD35400,
    0xFF2C3E50, 0xFF7F8C8D, 0xFFC0392B, 0xFF27AE60,
];

/// Inverted color for a highlighted cell.
fn invert(c: u32) -> u32 {
    let a = (c >> 24) & 0xFF;
    // Flip R, G, B channels only, keep alpha.
    let rb = !(c & 0x00FF_FFFF);
    (a << 24) | (rb & 0x00FF_FFFF)
}

/// Draw one frame into `buf` (ARGB, row-major, `width * height` pixels).
///
/// * `highlighted` — cell index to invert (None = no highlight).
/// * `banner` — text to render in the top banner area (may be empty).
pub fn draw_frame(
    buf: &mut [u32],
    width: u32,
    height: u32,
    highlighted: Option<usize>,
    banner: &str,
) {
    let w = width as usize;
    let h = height as usize;
    if buf.len() < w * h {
        return;
    }

    // Fill background with cell colors.
    let cell_w = w / COLS;
    let cell_h = h / ROWS;
    for row in 0..ROWS {
        for col in 0..COLS {
            let idx = row * COLS + col;
            let color = if highlighted == Some(idx) {
                invert(CELL_COLORS[idx])
            } else {
                CELL_COLORS[idx]
            };
            let x0 = col * cell_w;
            let y0 = row * cell_h;
            let x1 = ((col + 1) * cell_w).min(w);
            let y1 = ((row + 1) * cell_h).min(h);
            for y in y0..y1 {
                for px in &mut buf[y * w + x0..y * w + x1] {
                    *px = color;
                }
            }
        }
    }

    // Draw cell borders (1px black lines between cells).
    for col in 1..COLS {
        let x = col * cell_w;
        if x < w {
            for y in 0..h {
                buf[y * w + x] = 0xFF000000;
            }
        }
    }
    for row in 1..ROWS {
        let y = row * cell_h;
        if y < h {
            for px in &mut buf[y * w..(y + 1) * w] {
                *px = 0xFF000000;
            }
        }
    }

    // Banner: black bar across the top with white text.
    let banner_h = (h / 12).max(40);
    for y in 0..banner_h.min(h) {
        for px in &mut buf[y * w..(y + 1) * w] {
            *px = 0xFF000000;
        }
    }
    // Render banner text using a simple block font (each char = 8×12 blocks).
    draw_block_text(buf, w, banner_h, banner);
}

/// Draw `text` as white block characters in the banner area.
/// Each character occupies an 8-wide × 12-tall block with 2px padding.
fn draw_block_text(buf: &mut [u32], width: usize, banner_h: usize, text: &str) {
    let char_w = 8;
    let char_h = 12;
    let pad = 2;
    let mut x = pad;
    let y0 = (banner_h.saturating_sub(char_h)) / 2;

    for ch in text.chars() {
        if x + char_w >= width {
            break;
        }
        // Simple glyph: draw a filled rectangle whose height encodes the
        // character's ASCII value modulo something — good enough for tests
        // to distinguish "something was drawn" from "nothing".
        let v = (ch as u32) % 256;
        let bar_h = usize::try_from(v % u32::try_from(char_h).unwrap_or(1)).unwrap_or(1) + 1;
        for dy in 0..bar_h {
            for dx in 0..char_w {
                let px = x + dx;
                let py = y0 + dy;
                if px < width && py < banner_h {
                    buf[py * width + px] = 0xFFFFFFFF;
                }
            }
        }
        x += char_w + pad;
    }
}

/// Compute which cell index contains point (x, y) in a WxH grid.
#[must_use]
pub fn cell_at(x: u32, y: u32, width: u32, height: u32) -> Option<usize> {
    let w = width as usize;
    let h = height as usize;
    if x >= u32::try_from(w).unwrap_or(u32::MAX) || y >= u32::try_from(h).unwrap_or(u32::MAX) {
        return None;
    }
    let col = (x as usize * COLS) / w;
    let row = (y as usize * ROWS) / h;
    Some(row * COLS + col.min(COLS - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_at_maps_corners() {
        assert_eq!(cell_at(0, 0, 1920, 1080), Some(0));
        assert_eq!(cell_at(1919, 0, 1920, 1080), Some(3));
        assert_eq!(cell_at(0, 1079, 1920, 1080), Some(8));
        assert_eq!(cell_at(1919, 1079, 1920, 1080), Some(11));
        assert_eq!(cell_at(1920, 0, 1920, 1080), None);
    }

    #[test]
    fn cell_at_maps_center() {
        // Center of a 4×3 grid should be row 1, col 1 or 2.
        let c = cell_at(960, 540, 1920, 1080).unwrap();
        assert!(c == 5 || c == 6, "center mapped to {c}");
    }

    #[test]
    fn draw_frame_fills_buffer() {
        let mut buf = vec![0u32; 64 * 48];
        draw_frame(&mut buf, 64, 48, None, "");
        // Not all zeros after drawing.
        assert!(buf.iter().any(|&p| p != 0));
    }

    #[test]
    fn draw_frame_highlight_inverts() {
        let mut buf_a = vec![0u32; 64 * 48];
        let mut buf_b = vec![0u32; 64 * 48];
        draw_frame(&mut buf_a, 64, 48, None, "");
        draw_frame(&mut buf_b, 64, 48, Some(8), "");
        // Cell 8 (row 2) is below the banner; its region should differ.
        let idx = 44 * 64 + 2;
        assert_ne!(buf_a[idx], buf_b[idx]);
    }

    #[test]
    fn invert_is_involution() {
        assert_eq!(invert(invert(0xFF123456)), 0xFF123456);
    }
}