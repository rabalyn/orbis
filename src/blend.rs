//! Lays one picture of a tile over another, for map services shown over the base imagery.

use image::RgbaImage;

/// The position of a tile within an image, as (left, top, size) in 0..1, as `rect_in` gives.
pub type Rect = (f64, f64, f64);

/// Colour at a position within the tile, by bilinear sampling. The edges stay where they are.
fn sample(img: &RgbaImage, rect: Rect, fx: f64, fy: f64) -> [f32; 4] {
    let (w, h) = img.dimensions();
    let x = ((rect.0 + rect.2 * fx) * w as f64 - 0.5).clamp(0.0, (w - 1) as f64);
    let y = ((rect.1 + rect.2 * fy) * h as f64 - 0.5).clamp(0.0, (h - 1) as f64);
    let (x0, y0) = (x.floor() as u32, y.floor() as u32);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (tx, ty) = ((x - x0 as f64) as f32, (y - y0 as f64) as f32);
    let at = |px: u32, py: u32| img.get_pixel(px, py).0;
    let (a, b, c, d) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1));
    let mut out = [0.0; 4];
    for (i, o) in out.iter_mut().enumerate() {
        let top = a[i] as f32 + (b[i] as f32 - a[i] as f32) * tx;
        let bottom = c[i] as f32 + (d[i] as f32 - c[i] as f32) * tx;
        *o = top + (bottom - top) * ty;
    }
    out
}

/// The tile's area of `over` laid on that of `base`, `opacity` times the overlay's own
/// transparency. The result covers exactly the tile and has the finer of the two resolutions,
/// at most 512 pixels, so that a detailed overlay is not blurred by a coarse base.
pub fn composite(
    base: &RgbaImage,
    base_rect: Rect,
    over: &RgbaImage,
    over_rect: Rect,
    opacity: f32,
) -> RgbaImage {
    let finest = (base.width() as f64 * base_rect.2).max(over.width() as f64 * over_rect.2);
    let n: u32 = if finest > 256.0 { 512 } else { 256 };
    let opacity = opacity.clamp(0.0, 1.0);
    let mut out = RgbaImage::new(n, n);
    for py in 0..n {
        for px in 0..n {
            let (fx, fy) = ((px as f64 + 0.5) / n as f64, (py as f64 + 0.5) / n as f64);
            let b = sample(base, base_rect, fx, fy);
            let o = sample(over, over_rect, fx, fy);
            let a = o[3] / 255.0 * opacity;
            let mix = |i: usize| (b[i] * (1.0 - a) + o[i] * a).round().clamp(0.0, 255.0) as u8;
            out.put_pixel(px, py, image::Rgba([mix(0), mix(1), mix(2), 255]));
        }
    }
    out
}

/// Whether any part of a picture lets what is under it show through.
pub fn has_holes(img: &RgbaImage) -> bool {
    img.as_raw().chunks_exact(4).any(|p| p[3] < 255)
}

/// The side of the squares a picture is searched in for empty areas, as JPEG stores them.
const BLOCK: usize = 8;
/// An empty area has at least this many squares in one piece, so that a white roof is not one.
const MIN_EMPTY: usize = 12;
/// Fewer are enough at the picture's edge, where the area goes on in the next picture.
const MIN_EMPTY_AT_EDGE: usize = 4;
/// How far from pure white or black an empty area may be.
const SLACK: u8 = 6;
/// How many pixels beyond the empty squares its blurred edge is followed, and how many more are
/// taken away for good measure.
const EDGE: u8 = 12;
const MARGIN: u8 = 2;

/// Makes the areas transparent that a service left white or black because it has no data there,
/// as beyond the border of its state. Returns whether there were any.
pub fn clear_empty(img: &mut RgbaImage) -> bool {
    let (w, h) = (img.width() as usize, img.height() as usize);
    let (bw, bh) = (w / BLOCK, h / BLOCK);
    let mut clear = vec![false; w * h];
    for white in [true, false] {
        let px = img.as_raw();
        let is = |x: usize, y: usize, slack: u8| {
            let i = (y * w + x) * 4;
            px[i..i + 3].iter().all(|c| {
                if white {
                    *c >= 255 - slack
                } else {
                    *c <= slack
                }
            })
        };
        let mut empty: Vec<bool> = (0..bw * bh)
            .map(|b| {
                let (x, y) = (b % bw * BLOCK, b / bw * BLOCK);
                (0..BLOCK * BLOCK).all(|i| is(x + i % BLOCK, y + i / BLOCK, SLACK))
            })
            .collect();
        // Distance from the empty area, of the pixels that belong to it.
        let mut reached = vec![u8::MAX; w * h];
        let mut queue = std::collections::VecDeque::new();
        for first in 0..empty.len() {
            if !std::mem::take(&mut empty[first]) {
                continue;
            }
            let mut piece = vec![first];
            let mut i = 0;
            while i < piece.len() {
                let (x, y) = (piece[i] % bw, piece[i] / bw);
                i += 1;
                for ny in y.saturating_sub(1)..(y + 2).min(bh) {
                    for nx in x.saturating_sub(1)..(x + 2).min(bw) {
                        if std::mem::take(&mut empty[ny * bw + nx]) {
                            piece.push(ny * bw + nx);
                        }
                    }
                }
            }
            let at_edge = piece.iter().any(|b| {
                let (x, y) = (b % bw, b / bw);
                x == 0 || y == 0 || x + 1 == bw || y + 1 == bh
            });
            let least = if at_edge {
                MIN_EMPTY_AT_EDGE
            } else {
                MIN_EMPTY
            };
            if piece.len() < least {
                continue;
            }
            for b in piece {
                for i in 0..BLOCK * BLOCK {
                    let at = (b / bw * BLOCK + i / BLOCK) * w + b % bw * BLOCK + i % BLOCK;
                    reached[at] = 0;
                    queue.push_back(at);
                }
            }
        }
        // First along what is still nearly white or black, then a little into the picture.
        let mut edge = Vec::new();
        for (limit, any) in [(EDGE, false), (MARGIN, true)] {
            if any {
                for at in edge.drain(..) {
                    reached[at] = 0;
                    queue.push_back(at);
                }
            }
            while let Some(at) = queue.pop_front() {
                clear[at] = true;
                if !any {
                    edge.push(at);
                }
                let d = reached[at] + 1;
                if d > limit {
                    continue;
                }
                let (x, y) = (at % w, at / w);
                let near = [
                    (x > 0).then(|| at - 1),
                    (x + 1 < w).then(|| at + 1),
                    (y > 0).then(|| at - w),
                    (y + 1 < h).then(|| at + w),
                ];
                for n in near.into_iter().flatten() {
                    if reached[n] == u8::MAX && (any || is(n % w, n / w, 30)) {
                        reached[n] = d;
                        queue.push_back(n);
                    }
                }
            }
        }
    }
    let mut found = false;
    for (p, _) in img.pixels_mut().zip(&clear).filter(|(_, c)| **c) {
        p.0 = [0; 4];
        found = true;
    }
    found
}

/// `base` laid under `top` where `top` is transparent, for a finer layer with gaps over a
/// coarser one. Unlike [`composite`] the result keeps what transparency both leave, so that a
/// third layer can fill it in turn.
pub fn under(top: &RgbaImage, top_rect: Rect, base: &RgbaImage, base_rect: Rect) -> RgbaImage {
    let finest = (base.width() as f64 * base_rect.2).max(top.width() as f64 * top_rect.2);
    let n: u32 = if finest > 256.0 { 512 } else { 256 };
    let mut out = RgbaImage::new(n, n);
    for py in 0..n {
        for px in 0..n {
            let (fx, fy) = ((px as f64 + 0.5) / n as f64, (py as f64 + 0.5) / n as f64);
            let t = sample(top, top_rect, fx, fy);
            let b = sample(base, base_rect, fx, fy);
            let (ta, ba) = (t[3] / 255.0, b[3] / 255.0);
            let a = ta + ba * (1.0 - ta);
            let mix = |i: usize| {
                if a <= 0.0 {
                    0
                } else {
                    ((t[i] * ta + b[i] * ba * (1.0 - ta)) / a)
                        .round()
                        .clamp(0.0, 255.0) as u8
                }
            };
            out.put_pixel(
                px,
                py,
                image::Rgba([mix(0), mix(1), mix(2), (a * 255.0).round() as u8]),
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layer_with_holes_shows_the_one_under_it_there() {
        let mut top = flat(256, [200, 200, 200, 255]);
        for y in 0..256 {
            for x in 128..256 {
                top.put_pixel(x, y, image::Rgba([0, 0, 0, 0]));
            }
        }
        let base = flat(256, [10, 20, 30, 255]);
        assert!(has_holes(&top) && !has_holes(&base));
        let out = under(&top, WHOLE, &base, WHOLE);
        assert_eq!(out.get_pixel(10, 10).0, [200, 200, 200, 255]);
        assert_eq!(out.get_pixel(250, 10).0, [10, 20, 30, 255]);
        assert!(!has_holes(&out));
        // Two layers with holes leave a hole where neither has a picture.
        let empty = flat(256, [0, 0, 0, 0]);
        assert!(has_holes(&under(&top, WHOLE, &empty, WHOLE)));
    }

    /// A picture with some pattern, white (or `fill`) where `empty` says so.
    fn photo(fill: u8, empty: impl Fn(u32, u32) -> bool) -> RgbaImage {
        RgbaImage::from_fn(256, 256, |x, y| {
            image::Rgba(if empty(x, y) {
                [fill, fill, fill, 255]
            } else {
                [60 + (x % 50) as u8, 80 + (y % 40) as u8, 70, 255]
            })
        })
    }

    #[test]
    fn the_empty_side_of_a_border_is_cleared() {
        for fill in [255, 250, 0, 5] {
            // A slanted border.
            let empty = |x: u32, y: u32| x + y / 2 > 200;
            let mut img = photo(fill, empty);
            assert!(clear_empty(&mut img), "{fill}");
            for (x, y, p) in img.enumerate_pixels() {
                if empty(x, y) {
                    assert_eq!(p.0[3], 0, "left {fill} at {x}, {y}");
                } else if x + y / 2 < 190 {
                    assert_eq!(p.0[3], 255, "took the picture away at {x}, {y}");
                }
            }
        }
        // A corner of what lies mostly in the next picture, as the NRW service sends it.
        let mut corner = photo(250, |x, y| x >= 224 && y >= 232);
        assert!(clear_empty(&mut corner));
        assert_eq!(corner.get_pixel(255, 255).0[3], 0);
        assert_eq!(corner.get_pixel(100, 100).0[3], 255);
        let mut all = flat(256, [255, 255, 255, 255]);
        assert!(clear_empty(&mut all) && all.pixels().all(|p| p.0[3] == 0));
    }

    #[test]
    fn white_things_in_a_picture_stay() {
        // A white hall of 24 by 30 pixels, and bright, uneven snow over half the picture.
        let mut hall = photo(255, |x, y| (40..64).contains(&x) && (40..70).contains(&y));
        let before = hall.clone();
        assert!(!clear_empty(&mut hall) && hall == before);
        let mut snow = RgbaImage::from_fn(256, 256, |x, y| {
            let v = if x < 128 {
                238 + ((x * 7 + y * 13) % 18) as u8
            } else {
                90
            };
            image::Rgba([v, v, v, 255])
        });
        assert!(!clear_empty(&mut snow));
        let mut tiny = flat(4, [255, 255, 255, 255]);
        assert!(!clear_empty(&mut tiny), "smaller than a square");
    }

    fn flat(n: u32, c: [u8; 4]) -> RgbaImage {
        RgbaImage::from_pixel(n, n, image::Rgba(c))
    }

    const WHOLE: Rect = (0.0, 0.0, 1.0);

    #[test]
    fn zero_opacity_keeps_the_base_and_full_opacity_takes_the_overlay() {
        let (b, o) = (flat(256, [10, 20, 30, 255]), flat(256, [200, 100, 50, 255]));
        assert_eq!(
            composite(&b, WHOLE, &o, WHOLE, 0.0).get_pixel(5, 5).0,
            [10, 20, 30, 255]
        );
        assert_eq!(
            composite(&b, WHOLE, &o, WHOLE, 1.0).get_pixel(5, 5).0,
            [200, 100, 50, 255]
        );
        assert_eq!(
            composite(&b, WHOLE, &o, WHOLE, 0.5).get_pixel(5, 5).0,
            [105, 60, 40, 255]
        );
    }

    #[test]
    fn the_overlays_own_transparency_counts() {
        let (b, o) = (flat(256, [0, 0, 0, 255]), flat(256, [200, 200, 200, 0]));
        assert_eq!(
            composite(&b, WHOLE, &o, WHOLE, 1.0).get_pixel(9, 9).0,
            [0, 0, 0, 255]
        );
        let half = flat(256, [200, 200, 200, 128]);
        let v = composite(&b, WHOLE, &half, WHOLE, 1.0).get_pixel(9, 9).0[0];
        assert!((99..=101).contains(&v), "{v}");
    }

    #[test]
    fn the_part_of_a_coarser_image_that_the_tile_shows_is_used() {
        // The left half of the overlay is white, the right half black: the tile is its right half.
        let mut o = flat(256, [255, 255, 255, 255]);
        for y in 0..256 {
            for x in 128..256 {
                o.put_pixel(x, y, image::Rgba([0, 0, 0, 255]));
            }
        }
        let b = flat(256, [9, 9, 9, 255]);
        let out = composite(&b, WHOLE, &o, (0.5, 0.0, 0.5), 1.0);
        assert_eq!(out.get_pixel(128, 128).0[0], 0);
        let out = composite(&b, WHOLE, &o, (0.0, 0.0, 0.5), 1.0);
        assert_eq!(out.get_pixel(128, 128).0[0], 255);
    }

    #[test]
    fn detail_in_either_picture_raises_the_resolution() {
        let (small, big) = (flat(256, [1, 1, 1, 255]), flat(512, [1, 1, 1, 255]));
        assert_eq!(
            composite(&small, WHOLE, &small, WHOLE, 0.5).dimensions(),
            (256, 256)
        );
        assert_eq!(
            composite(&small, WHOLE, &big, WHOLE, 0.5).dimensions(),
            (512, 512)
        );
        assert_eq!(
            composite(&small, (0.0, 0.0, 0.25), &small, WHOLE, 0.5).dimensions(),
            (256, 256)
        );
    }
}
