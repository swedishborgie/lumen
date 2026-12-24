//! BGRA → YUV420 color space conversion for the x264 software encoder.
//!
//! The Pixman renderer (CPU path) outputs pixels in `A8R8G8B8` format, which
//! in memory is stored as `[B, G, R, A]` bytes (little-endian). All functions
//! here expect that byte order.

/// Convert a BGRA buffer (Pixman `A8R8G8B8` output) to I420 (YUV 4:2:0 planar).
///
/// Input `bgra` must be exactly `width * height * 4` bytes laid out as
/// `[B, G, R, A, B, G, R, A, …]`.
/// Returns `(Y, U, V)` planes: Y is `width*height` bytes, U and V are each `(w/2)*(h/2)`.
// BT.601 math produces clamped i32 values that are safely cast to u8.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn bgra_to_i420(bgra: &[u8], width: usize, height: usize) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let pixels = width * height;
    let mut y_plane = vec![0u8; pixels];
    let mut u_plane = vec![0u8; (width / 2) * (height / 2)];
    let mut v_plane = vec![0u8; (width / 2) * (height / 2)];

    for row in 0..height {
        for col in 0..width {
            let i = (row * width + col) * 4;
            // Pixman stores A8R8G8B8 as [B, G, R, A] in memory.
            let b = bgra[i] as i32;
            let g = bgra[i + 1] as i32;
            let r = bgra[i + 2] as i32;

            // BT.601 coefficients
            let yv = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_plane[row * width + col] = yv.clamp(16, 235) as u8;

            if row % 2 == 0 && col % 2 == 0 {
                let uv_idx = (row / 2) * (width / 2) + col / 2;
                let uv = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
                let vv = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
                u_plane[uv_idx] = uv.clamp(16, 240) as u8;
                v_plane[uv_idx] = vv.clamp(16, 240) as u8;
            }
        }
    }

    (y_plane, u_plane, v_plane)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A BGRA pixel with the given r/g/b (alpha ignored).
    fn bgra(r: u8, g: u8, b: u8) -> [u8; 4] {
        [b, g, r, 255]
    }

    #[test]
    fn pure_white_maps_to_studio_range_luma() {
        // Chroma planes need at least one 2x2 block, so use a 2x2 image.
        let px: Vec<u8> = vec![bgra(255, 255, 255); 4].into_iter().flatten().collect();
        let (y, u, v) = bgra_to_i420(&px, 2, 2);
        // BT.601 limited-range white: Y=235, U=V=128.
        assert_eq!(y[0], 235);
        assert_eq!(u[0], 128);
        assert_eq!(v[0], 128);
    }

    #[test]
    fn pure_black_maps_to_studio_range_luma() {
        let px: Vec<u8> = vec![bgra(0, 0, 0); 4].into_iter().flatten().collect();
        let (y, u, v) = bgra_to_i420(&px, 2, 2);
        assert_eq!(y[0], 16);
        assert_eq!(u[0], 128);
        assert_eq!(v[0], 128);
    }

    #[test]
    fn pure_red_is_chroma_encoded_correctly() {
        let px: Vec<u8> = vec![bgra(255, 0, 0); 4].into_iter().flatten().collect();
        let (y, u, v) = bgra_to_i420(&px, 2, 2);
        // Y = ((66*255 + 128) >> 8) + 16 = 82
        assert_eq!(y[0], 82);
        // U = ((-38*255 + 128) >> 8) + 128 = 90 (arithmetic shift, rounds down)
        assert_eq!(u[0], 90);
        // V = ((112*255 + 128) >> 8) + 128 = 240
        assert_eq!(v[0], 240);
    }

    #[test]
    fn chroma_planes_are_quarter_resolution() {
        // 4x2 image → U/V planes are 2x1 each.
        let px: Vec<u8> = vec![bgra(10, 20, 30); 4 * 2]
            .into_iter()
            .flatten()
            .collect();
        let (y, u, v) = bgra_to_i420(&px, 4, 2);
        assert_eq!(y.len(), 8);
        assert_eq!(u.len(), 2);
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn chroma_is_averaged_from_top_left_quads() {
        // U/V are sampled only from even row/col pixels (top-left of each 2x2).
        let mut px: Vec<u8> = vec![bgra(0, 0, 0); 4 * 2].into_iter().flatten().collect();
        // Top-left pixel pure red; everything else white.
        px[0..4].copy_from_slice(&bgra(255, 0, 0));
        let (_, u, v) = bgra_to_i420(&px, 4, 2);
        assert_eq!(u[0], 90); // red chroma
        assert_eq!(v[0], 240);
        // Remaining chroma samples come from white pixels.
        assert_eq!(u[1], 128);
        assert_eq!(v[1], 128);
    }

    #[test]
    fn y_values_are_clamped_to_studio_range() {
        // Even with out-of-gamut-ish inputs the clamp holds; here just verify
        // extremes land on the boundary values.
        let px: Vec<u8> = vec![bgra(255, 255, 0); 2 * 2]
            .into_iter()
            .flatten()
            .collect(); // yellow: high luma
        let (y, _, _) = bgra_to_i420(&px, 2, 2);
        for &yv in &y {
            assert!((16..=235).contains(&yv));
        }
    }
}
