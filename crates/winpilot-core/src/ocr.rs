//! Text on screen through Windows' built-in OCR, for apps whose controls can't be read.

use anyhow::{Result, anyhow};
use image::imageops::FilterType;
use image::{GrayImage, RgbImage};
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Security::Cryptography::CryptographicBuffer;

/// A run of words on one line, split where a wide gap suggests separate labels.
pub struct Phrase {
    pub text: String,
    /// Left, top, right, bottom in picture pixels.
    pub rect: (i32, i32, i32, i32),
}

/// Reads the text in a picture of a window on a screen with `dpi`, top to bottom. Also returns the
/// name of the OCR language used.
pub fn recognize(img: &RgbImage, dpi: u32) -> Result<(Vec<Phrase>, String)> {
    let engine = OcrEngine::TryCreateFromUserProfileLanguages().map_err(|_| {
        anyhow!("Windows has no OCR language installed; add one in Settings > Time & language > Language & region")
    })?;
    let language = engine.RecognizerLanguage().and_then(|l| l.DisplayName()).map(|n| n.to_string()).unwrap_or_default();
    // Interface text at 100% scaling is small for the engine: enlarge it to about 150% size,
    // within the largest picture the engine takes.
    let max = OcrEngine::MaxImageDimension().unwrap_or(4096) as f64;
    let longest = img.width().max(img.height()) as f64;
    let k = (144.0 / dpi.max(48) as f64).clamp(1.0, 2.0).min(max / longest);
    let mut gray = prepare(img, k);
    // Two passes: as prepared, which suits small grey text, then with light backgrounds turned
    // white, which suits text on grey buttons. The second adds only what the first missed.
    let mut phrases = read(&engine, &gray, k)?;
    whiten(&mut gray);
    for p in read(&engine, &gray, k)? {
        let (l, t, r, b) = p.rect;
        if !phrases.iter().any(|q| l < q.rect.2 && q.rect.0 < r && t < q.rect.3 && q.rect.1 < b) {
            phrases.push(p);
        }
    }
    let lone = singles(&engine, &gray, k, &phrases, max as u32)?;
    phrases.extend(lone);
    // Top to bottom by rows of about one line, then left to right.
    phrases.sort_by_key(|p| ((p.rect.1 + p.rect.3) / 2 / 8, p.rect.0));
    Ok((phrases, language))
}

/// One OCR pass over a prepared picture enlarged by `k`; phrases in original picture pixels.
fn read(engine: &OcrEngine, gray: &GrayImage, k: f64) -> Result<Vec<Phrase>> {
    let (w, h) = gray.dimensions();
    let bgra: Vec<u8> = gray.pixels().flat_map(|p| [p.0[0], p.0[0], p.0[0], 255]).collect();
    let buffer = CryptographicBuffer::CreateFromByteArray(&bgra)?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Bgra8, w as i32, h as i32)?;
    let result = engine.RecognizeAsync(&bitmap)?.join()?;

    let mut phrases = Vec::new();
    for line in result.Lines()? {
        let words: Vec<(String, Rect)> = line
            .Words()?
            .into_iter()
            .filter_map(|wd| {
                let r = wd.BoundingRect().ok()?;
                let (x, y) = (r.X as f64 / k, r.Y as f64 / k);
                Some((wd.Text().ok()?.to_string(), (x, y, x + r.Width as f64 / k, y + r.Height as f64 / k)))
            })
            .collect();
        let height = words.iter().map(|(_, r)| r.3 - r.1).fold(0.0, f64::max);
        let mut cur: Option<(String, Rect)> = None;
        for (text, r) in words {
            cur = match cur {
                // Words closer than about one letter height belong together.
                Some((t, c)) if r.0 - c.2 <= height * 1.1 => Some((format!("{t} {text}"), (c.0, c.1.min(r.1), r.2, c.3.max(r.3)))),
                prev => {
                    phrases.extend(prev.map(phrase));
                    Some((text, r))
                }
            };
        }
        phrases.extend(cur.map(phrase));
    }
    Ok(phrases)
}

/// Windows' OCR ignores a character standing alone, such as a key on a keypad or a lone "+". Finds
/// small shapes that no phrase covers, reads each repeated three times in one extra picture, and
/// keeps those read as the same character at least twice.
fn singles(engine: &OcrEngine, g: &GrayImage, k: f64, found: &[Phrase], max_side: u32) -> Result<Vec<Phrase>> {
    let (w, h) = g.dimensions();
    let dark = |x: u32, y: u32| g.get_pixel(x, y).0[0] < 140;
    let covered = |(l, t, r, b): (u32, u32, u32, u32)| {
        let (cx, cy) = ((l + r) as f64 / 2.0 / k, (t + b) as f64 / 2.0 / k);
        found.iter().any(|p| cx >= p.rect.0 as f64 - 2.0 && cx <= p.rect.2 as f64 + 2.0 && cy >= p.rect.1 as f64 - 2.0 && cy <= p.rect.3 as f64 + 2.0)
    };
    // Connected dark shapes, as boxes (left, top, right, bottom; right and bottom exclusive).
    let mut seen = vec![false; (w * h) as usize];
    let mut shapes: Vec<(u32, u32, u32, u32)> = Vec::new();
    let mut stack = Vec::new();
    for y in 0..h {
        for x in 0..w {
            if seen[(y * w + x) as usize] || !dark(x, y) {
                continue;
            }
            seen[(y * w + x) as usize] = true;
            stack.push((x, y));
            let (mut l, mut t, mut r, mut b, mut n) = (x, y, x, y, 0u32);
            while let Some((cx, cy)) = stack.pop() {
                n += 1;
                (l, t, r, b) = (l.min(cx), t.min(cy), r.max(cx), b.max(cy));
                for (dx, dy) in [(-1i32, 0i32), (1, 0), (0, -1), (0, 1), (-1, -1), (1, 1), (-1, 1), (1, -1)] {
                    let (nx, ny) = (cx as i32 + dx, cy as i32 + dy);
                    if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
                        continue;
                    }
                    let j = (ny as u32 * w + nx as u32) as usize;
                    if !seen[j] && dark(nx as u32, ny as u32) {
                        seen[j] = true;
                        stack.push((nx as u32, ny as u32));
                    }
                }
            }
            if n < 20_000 && !covered((l, t, r + 1, b + 1)) {
                shapes.push((l, t, r + 1, b + 1));
            }
        }
    }
    // Pieces of one character (the dots of ÷, the bars of =) sit above each other.
    let mut merged = true;
    while merged {
        merged = false;
        'outer: for i in 0..shapes.len() {
            for j in i + 1..shapes.len() {
                let (a, b) = (shapes[i], shapes[j]);
                let tall = (a.3 - a.1).max(b.3 - b.1);
                let overlap_x = a.0 < b.2 && b.0 < a.2;
                let gap_y = b.1.saturating_sub(a.3).max(a.1.saturating_sub(b.3));
                if overlap_x && gap_y <= tall {
                    shapes[i] = (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3));
                    shapes.swap_remove(j);
                    merged = true;
                    break 'outer;
                }
            }
        }
    }
    let (min_h, max_h) = ((8.0 * k).max(8.0) as u32, (120.0 * k) as u32);
    let glyphs: Vec<(u32, u32, u32, u32)> = shapes
        .into_iter()
        .filter(|&(l, t, r, b)| {
            let (gw, gh) = (r - l, b - t);
            let ink = (t..b).flat_map(|y| (l..r).map(move |x| (x, y))).filter(|&(x, y)| dark(x, y)).count() as u32;
            (min_h..=max_h).contains(&gh) && gw <= gh * 2 && l > 1 && t > 1 && r < w - 1 && b < h - 1 && ink * 10 < gw * gh * 8
        })
        .take(80)
        .collect();
    if glyphs.is_empty() {
        return Ok(Vec::new());
    }
    // Each glyph scaled to one height and repeated three times, one per row.
    const H: u32 = 36;
    const ROW: u32 = H + 34;
    const PAD: u32 = 24;
    let tiles: Vec<GrayImage> = glyphs
        .iter()
        .map(|&(l, t, r, b)| {
            let crop = image::imageops::crop_imm(g, l, t, r - l, b - t).to_image();
            let tw = (((r - l) as f64) * H as f64 / (b - t) as f64).round().max(2.0) as u32;
            image::imageops::resize(&crop, tw, H, FilterType::CatmullRom)
        })
        .collect();
    let rows_per = ((max_side.saturating_sub(2 * PAD)) / ROW).max(1) as usize;
    let mut out = Vec::new();
    for (chunk_no, chunk) in tiles.chunks(rows_per).enumerate() {
        let gap = H / 6;
        let cw = 2 * PAD + chunk.iter().map(|t| 3 * t.width() + 2 * gap).max().unwrap_or(1);
        let ch = 2 * PAD + chunk.len() as u32 * ROW;
        let mut sheet = GrayImage::from_pixel(cw, ch, image::Luma([255]));
        for (row, tile) in chunk.iter().enumerate() {
            for copy in 0..3 {
                let x = PAD + copy * (tile.width() + gap);
                image::imageops::overlay(&mut sheet, tile, x as i64, (PAD + row as u32 * ROW) as i64);
            }
        }
        for p in read(engine, &sheet, 1.0)? {
            let mid = (p.rect.1 + p.rect.3) / 2;
            let row = ((mid - PAD as i32).max(0) / ROW as i32) as usize;
            let chars: Vec<char> = p.text.chars().filter(|c| !c.is_whitespace()).collect();
            let pick = match chars.as_slice() {
                [a, b, c] if a == b || a == c => Some(*a),
                [_, b, c] if b == c => Some(*b),
                _ => None,
            };
            if let (Some(c), Some(&(l, t, r, b))) = (pick, glyphs.get(chunk_no * rows_per + row)) {
                let at = |v: u32| (v as f64 / k).round() as i32;
                out.push(Phrase { text: c.to_string(), rect: (at(l), at(t), at(r), at(b)) });
            }
        }
    }
    Ok(out)
}

/// Turns near-white pixels white, so text on light grey stands out.
fn whiten(g: &mut GrayImage) {
    for p in g.pixels_mut() {
        if p.0[0] >= 185 {
            p.0[0] = 255;
        }
    }
}

type Rect = (f64, f64, f64, f64);

fn phrase((text, r): (String, Rect)) -> Phrase {
    Phrase { text, rect: (r.0.floor() as i32, r.1.floor() as i32, r.2.ceil() as i32, r.3.ceil() as i32) }
}

/// Enlarges by `k`, makes it dark text on light, and erases long straight lines. The engine skips
/// text inside boxes, such as a row of drawn buttons, while their borders are there.
fn prepare(img: &RgbImage, k: f64) -> GrayImage {
    let (w, h) = img.dimensions();
    let (sw, sh) = (((w as f64) * k).round().max(1.0) as u32, ((h as f64) * k).round().max(1.0) as u32);
    let mut g = GrayImage::from_fn(w, h, |x, y| {
        let p = img.get_pixel(x, y).0;
        image::Luma([((p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000) as u8])
    });
    if (sw, sh) != (w, h) {
        g = image::imageops::resize(&g, sw, sh, FilterType::CatmullRom);
    }
    // Dark areas (dark themes, dark panels): light text on dark becomes dark on light.
    invert_dark_areas(&mut g, (24.0 * k) as u32);
    // Box borders and separators are thin and far longer than any stroke of a letter. Thick dark
    // areas and letter stems aren't lines, so a run only counts where the picture is light a few
    // pixels away on both sides.
    let (across, down, side) = ((64.0 * k) as u32, (40.0 * k) as u32, (4.0 * k).ceil() as u32);
    let px = |x: u32, y: u32| g.get_pixel(x, y).0[0];
    let dark = |v: u8| v < 200;
    let thin_h = |x: u32, y: u32| dark(px(x, y)) && (y < side || !dark(px(x, y - side))) && (y + side >= sh || !dark(px(x, y + side)));
    let thin_v = |x: u32, y: u32| dark(px(x, y)) && (x < side || !dark(px(x - side, y))) && (x + side >= sw || !dark(px(x + side, y)));
    let mut erase = vec![false; (sw * sh) as usize];
    let at = |x: u32, y: u32| (y * sw + x) as usize;
    for y in 0..sh {
        let mut x = 0;
        while x < sw {
            let start = x;
            while x < sw && thin_h(x, y) {
                x += 1;
            }
            if x - start >= across {
                (start..x).for_each(|xx| erase[at(xx, y)] = true);
            }
            x += 1;
        }
    }
    for x in 0..sw {
        let mut y = 0;
        while y < sh {
            let start = y;
            while y < sh && thin_v(x, y) {
                y += 1;
            }
            if y - start >= down {
                (start..y).for_each(|yy| erase[at(x, yy)] = true);
            }
            y += 1;
        }
    }
    for (i, p) in g.pixels_mut().enumerate() {
        if erase[i] {
            p.0[0] = 255;
        }
    }
    g
}

/// Inverts every pixel whose surroundings (a square of `r` pixels each way) are dark on average.
fn invert_dark_areas(g: &mut GrayImage, r: u32) {
    let (w, h) = g.dimensions();
    // Summed-area table, one row and column larger.
    let mut sum = vec![0u64; ((w + 1) * (h + 1)) as usize];
    for y in 0..h {
        let mut row = 0u64;
        for x in 0..w {
            row += g.get_pixel(x, y).0[0] as u64;
            sum[((y + 1) * (w + 1) + x + 1) as usize] = sum[(y * (w + 1) + x + 1) as usize] + row;
        }
    }
    let area = |x0: u32, y0: u32, x1: u32, y1: u32| {
        let s = |x: u32, y: u32| sum[(y * (w + 1) + x) as usize];
        (s(x1, y1) + s(x0, y0) - s(x0, y1) - s(x1, y0)) / ((x1 - x0) as u64 * (y1 - y0) as u64).max(1)
    };
    for y in 0..h {
        for x in 0..w {
            let mean = area(x.saturating_sub(r), y.saturating_sub(r), (x + r + 1).min(w), (y + r + 1).min(h));
            if mean < 110 {
                let p = g.get_pixel_mut(x, y);
                p.0[0] = 255 - p.0[0];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_erases_box_borders_but_keeps_letters() {
        // A white picture with a 200x51 box outline and a short dark stroke inside it.
        let mut img = RgbImage::from_pixel(300, 100, image::Rgb([255, 255, 255]));
        for x in 20..220 {
            img.put_pixel(x, 20, image::Rgb([90, 90, 90]));
            img.put_pixel(x, 70, image::Rgb([90, 90, 90]));
        }
        for y in 20..=70 {
            img.put_pixel(20, y, image::Rgb([90, 90, 90]));
            img.put_pixel(219, y, image::Rgb([90, 90, 90]));
        }
        for y in 30..50 {
            img.put_pixel(50, y, image::Rgb([0, 0, 0]));
        }
        let g = prepare(&img, 1.0);
        assert_eq!(g.get_pixel(100, 20).0[0], 255, "top border erased");
        assert_eq!(g.get_pixel(20, 40).0[0], 255, "side border erased");
        assert!(g.get_pixel(50, 40).0[0] < 50, "letter stroke kept");
    }

    #[test]
    fn prepare_keeps_text_in_a_dark_panel() {
        // Light page with a dark band holding a light stroke: the band turns light, the stroke dark.
        let mut img = RgbImage::from_pixel(300, 200, image::Rgb([255, 255, 255]));
        for y in 100..200 {
            for x in 0..300 {
                img.put_pixel(x, y, image::Rgb([30, 30, 30]));
            }
        }
        for y in 140..160 {
            img.put_pixel(150, y, image::Rgb([250, 250, 250]));
        }
        let g = prepare(&img, 1.0);
        assert!(g.get_pixel(100, 170).0[0] > 200, "dark band turned light");
        assert!(g.get_pixel(150, 150).0[0] < 50, "its light stroke turned dark");
        assert!(g.get_pixel(100, 50).0[0] > 200, "the light page stays light");
    }

    #[test]
    fn prepare_inverts_dark_pictures() {
        let mut img = RgbImage::from_pixel(100, 50, image::Rgb([20, 20, 20]));
        img.put_pixel(10, 10, image::Rgb([240, 240, 240]));
        let g = prepare(&img, 1.0);
        assert!(g.get_pixel(0, 0).0[0] > 200);
        assert!(g.get_pixel(10, 10).0[0] < 50);
    }
}
