//! Detect print showing through from the back of the paper, and whiten it.
//!
//! Some stores print their return policy on the back of the roll. On thin paper
//! it shows through, mirrored, and OCR reads it as lowercase gibberish. The
//! worst of it cannot be filtered afterwards: the detector draws one box around
//! a ghost and the real text beside it, so a `Total` label comes back as
//! `Totalnsx muero` and is lost. The ghosts have to go before detection.
//!
//! What separates them is ink. Real print is near black. A ghost is seen through
//! the paper, so even its darkest pixels are pale. The danger is a genuinely
//! faded receipt, which is pale too, and the difference there is the rest of the
//! page: a faded receipt is pale all over, a ghosted one has black print on it.
//!
//! This module only answers what the pixels show. Whether a cleaned page is worth
//! a second read, and whether to believe that read, depends on the parse, so
//! `scan` decides both. Whitening every page that passes the test below was
//! measured and rejected: see `scan::second_read`.

use image::{Rgb, RgbImage};

use crate::engine::Detection;

/// A detection whose darkest ink is at least this light is a ghost.
///
/// Measured over 236 receipts: the print on a receipt with show-through bottoms
/// out at 22-90, and boxes holding nothing but a ghost at 198 or more. Boxes in
/// between are the glued ones, which hold both.
const GHOST_INK_MIN: u8 = 180;

/// The page's own print must be at least this dark for pale boxes to be ghosts.
///
/// Compared with the ink level a fifth of the page's boxes reach. Receipts with
/// show-through measured 0-70, faded ones 106-186.
const PAGE_INK_MAX: u8 = 100;

/// Fewer ghosts than this is not show-through worth a second read.
const MIN_GHOSTS: usize = 3;

/// A ghost is a run of text, at least this many times wider than tall. A lone
/// faded tax flag at the end of a row is pale and real.
const GHOST_MIN_ASPECT: f32 = 2.0;

/// Pixels at least this light become paper, and the [`WHITEN_RAMP`] levels below
/// fade towards it, so a real stroke's antialiased edge is not cut off square.
///
/// Every cut from 160 to 210 gives the same second reads, accepted and refused,
/// over the corpus.
const WHITEN_FROM: u8 = 190;
const WHITEN_RAMP: u8 = 30;

/// The page with its show-through whitened, or `None` when it has none.
///
/// `detections` must have been measured on `img` itself.
pub fn whiten_show_through(img: &RgbImage, detections: &[Detection]) -> Option<RgbImage> {
    let inks: Vec<u8> = detections.iter().map(|d| darkest_ink(img, d)).collect();
    let mut sorted = inks.clone();
    sorted.sort_unstable();
    let page_ink = *sorted.get(sorted.len() / 5)?;
    let ghosts = detections
        .iter()
        .zip(&inks)
        .filter(|(d, &ink)| ink >= GHOST_INK_MIN && is_text_run(d))
        .count();
    if page_ink > PAGE_INK_MAX || ghosts < MIN_GHOSTS {
        return None;
    }

    let mut out = img.clone();
    for pixel in out.pixels_mut() {
        *pixel = whitened(*pixel);
    }
    Some(out)
}

fn whitened(pixel: Rgb<u8>) -> Rgb<u8> {
    let (level, from, ramp) = (
        u32::from(luminance(pixel)),
        u32::from(WHITEN_FROM),
        u32::from(WHITEN_RAMP),
    );
    // How far up the ramp this pixel is: 0 is untouched ink, `ramp` is paper.
    let faded = (level + ramp).saturating_sub(from).min(ramp);
    Rgb(pixel.0.map(|c| {
        let c = u32::from(c);
        (c + (255 - c) * faded / ramp) as u8
    }))
}

/// Integer Rec. 601 luma.
fn luminance(Rgb([r, g, b]): Rgb<u8>) -> u8 {
    ((u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000) as u8
}

/// Axis-aligned `(x0, y0, x1, y1)` of a detection's quad.
fn bounds(detection: &Detection) -> (f32, f32, f32, f32) {
    detection.points.iter().fold(
        (f32::MAX, f32::MAX, f32::MIN, f32::MIN),
        |(x0, y0, x1, y1), p| (x0.min(p[0]), y0.min(p[1]), x1.max(p[0]), y1.max(p[1])),
    )
}

fn is_text_run(detection: &Detection) -> bool {
    let (x0, y0, x1, y1) = bounds(detection);
    x1 - x0 >= GHOST_MIN_ASPECT * (y1 - y0)
}

/// The luminance of the darkest 2% of a detection's pixels. The minimum would be
/// one speck of noise; this is about the width of a stroke.
fn darkest_ink(img: &RgbImage, detection: &Detection) -> u8 {
    if img.width() == 0 || img.height() == 0 {
        return u8::MAX;
    }
    let (x0, y0, x1, y1) = bounds(detection);
    let clamp = |v: f32, size: u32| v.max(0.0).min((size - 1) as f32) as u32;
    let mut histogram = [0u32; 256];
    let mut total = 0u32;
    for y in clamp(y0, img.height())..=clamp(y1, img.height()) {
        for x in clamp(x0, img.width())..=clamp(x1, img.width()) {
            histogram[usize::from(luminance(*img.get_pixel(x, y)))] += 1;
            total += 1;
        }
    }
    let mut seen = 0;
    for (level, count) in (0u8..=u8::MAX).zip(histogram) {
        seen += count;
        if seen > total / 50 {
            return level;
        }
    }
    u8::MAX
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROW: u32 = 40;

    /// One 200x20 box per ink level, on white paper, with a stroke through each.
    fn page(inks: &[u8], width: u32) -> (RgbImage, Vec<Detection>) {
        let mut img = RgbImage::from_pixel(300, ROW * (inks.len() as u32 + 1), Rgb([255; 3]));
        let mut detections = Vec::new();
        for (i, &ink) in inks.iter().enumerate() {
            let y = ROW * i as u32 + 10;
            for x in 20..20 + width {
                for dy in 8..12 {
                    img.put_pixel(x, y + dy, Rgb([ink; 3]));
                }
            }
            let (x0, y0, x1, y1) = (20.0, y as f32, (20 + width) as f32, (y + 20) as f32);
            detections.push(Detection {
                points: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
                text: "row".into(),
                confidence: 0.9,
            });
        }
        (img, detections)
    }

    fn stroke(img: &RgbImage, row: u32) -> u8 {
        img.get_pixel(100, ROW * row + 20).0[0]
    }

    #[test]
    fn ghosts_behind_black_print_are_whitened_and_the_print_is_kept() {
        let (img, detections) = page(&[60, 60, 60, 215, 215, 215], 200);
        let clean = whiten_show_through(&img, &detections).expect("show-through");
        assert_eq!(stroke(&clean, 0), 60, "print is untouched");
        assert_eq!(stroke(&clean, 4), 255, "the ghost is gone");
        assert_eq!(clean.dimensions(), img.dimensions());
    }

    #[test]
    fn a_receipt_that_is_pale_all_over_is_faded_not_ghosted() {
        let (img, detections) = page(&[150, 155, 160, 185, 190, 195], 200);
        assert!(whiten_show_through(&img, &detections).is_none());
    }

    #[test]
    fn a_clean_page_and_an_empty_one_have_no_show_through() {
        let (img, detections) = page(&[60; 6], 200);
        assert!(whiten_show_through(&img, &detections).is_none());
        let (img, detections) = page(&[60, 60, 60, 60, 215, 215], 200);
        assert!(whiten_show_through(&img, &detections).is_none(), "two");
        assert!(whiten_show_through(&img, &[]).is_none());
        assert!(whiten_show_through(&RgbImage::new(0, 0), &detections).is_none());
    }

    #[test]
    fn faded_tax_flags_are_too_narrow_to_be_ghosts() {
        let (img, mut detections) = page(&[60, 60, 60, 215, 215, 215], 200);
        for flag in &mut detections[3..] {
            for p in &mut flag.points {
                p[0] = p[0].min(45.0);
            }
        }
        assert!(whiten_show_through(&img, &detections).is_none());
    }

    #[test]
    fn detections_reaching_past_the_image_are_clamped() {
        let (img, mut detections) = page(&[60, 60, 60, 215, 215, 215], 200);
        for d in &mut detections {
            d.points[0][0] = -15.0;
            d.points[2][0] = 900.0;
        }
        assert!(whiten_show_through(&img, &detections).is_some());
    }

    #[test]
    fn the_ramp_is_monotonic_and_ends_at_paper() {
        let levels: Vec<u8> = (0..=255).map(|l| whitened(Rgb([l; 3])).0[0]).collect();
        assert!(levels.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(levels[usize::from(WHITEN_FROM - WHITEN_RAMP)], 160);
        assert_eq!(levels[usize::from(WHITEN_FROM)], 255);
    }
}
