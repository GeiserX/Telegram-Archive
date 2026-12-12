//! All image assets are drawn locally. The Lottie composition is the
//! reference generator's vector design, shared by the sticker and emoji.
use crate::script::Random;
use anyhow::Result;
use flate2::{Compression, write::GzEncoder};
use image::{Rgb, RgbImage, Rgba, RgbaImage, codecs::jpeg::JpegEncoder, imageops};
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::Path,
};

type Color = [u8; 3];
type Palette = [Color; 7];
const COLORS: [Palette; 6] = [
    [
        [255, 183, 128],
        [255, 226, 190],
        [255, 244, 214],
        [190, 120, 130],
        [130, 80, 110],
        [70, 45, 80],
        [230, 150, 120],
    ],
    [
        [90, 160, 230],
        [190, 225, 250],
        [255, 250, 230],
        [120, 160, 190],
        [70, 115, 140],
        [40, 80, 90],
        [80, 150, 200],
    ],
    [
        [40, 50, 110],
        [230, 120, 110],
        [255, 210, 160],
        [110, 70, 120],
        [70, 45, 95],
        [35, 25, 60],
        [180, 100, 120],
    ],
    [
        [120, 200, 220],
        [220, 245, 235],
        [255, 255, 240],
        [110, 170, 140],
        [60, 125, 95],
        [30, 80, 60],
        [100, 180, 190],
    ],
    [
        [20, 30, 70],
        [70, 90, 150],
        [240, 240, 255],
        [60, 70, 120],
        [40, 45, 90],
        [20, 25, 55],
        [60, 80, 140],
    ],
    [
        [250, 210, 140],
        [255, 240, 200],
        [255, 255, 235],
        [200, 160, 110],
        [150, 110, 80],
        [90, 65, 50],
        [230, 190, 130],
    ],
];

fn mix(a: Color, b: Color, f: f32) -> Color {
    std::array::from_fn(|i| (a[i] as f32 * (1. - f) + b[i] as f32 * f) as u8)
}
fn gradient(w: u32, h: u32, a: Color, b: Color) -> RgbImage {
    let mut img = RgbImage::new(w, h);
    for (y, row) in img.rows_mut().enumerate() {
        let color = Rgb(mix(a, b, y as f32 / h as f32));
        for p in row {
            *p = color;
        }
    }
    img
}

pub fn landscape(seed: u32, (w, h): (u32, u32), lake: Option<bool>) -> RgbImage {
    let mut rng = Random::new(seed);
    let [a, b, sun, far, mid, near, water] = COLORS[seed as usize % 6];
    let mut img = gradient(w, h, a, b);
    let sx = rng.between((w / 5).into(), (w * 4 / 5).into()) as f32;
    let sy = rng.between((h / 6).into(), (h / 3).into()) as f32;
    let r = rng.between((h / 14).into(), (h / 8).into()) as f32;
    for y in 0..h {
        let sky = img.get_pixel(0, y).0;
        for x in (sx - 4. * r) as u32..w.min((sx + 4. * r) as u32) {
            let d = (x as f32 - sx).hypot(y as f32 - sy) / r;
            let color = if d <= 1. {
                sun
            } else {
                mix(sky, sun, 0.44 * (1. - d / 4.).max(0.))
            };
            img.put_pixel(x, y, Rgb(color));
        }
    }
    let lake = lake.unwrap_or_else(|| rng.unit() < 0.5);
    for (i, (color, base, amp)) in [(far, 0.45, 0.16), (mid, 0.58, 0.12), (near, 0.7, 0.1)]
        .into_iter()
        .enumerate()
    {
        let phase = rng.unit() * 10.;
        let mut prev = 0.;
        let mut next = 0.;
        for x in 0..w {
            if x % 16 == 0 {
                let ridge = |x: f64, jitter: f64| {
                    let t = x / w as f64;
                    h as f64
                        * (base
                            - amp
                                * (0.6 * (t * (3 + i) as f64 + phase).sin()
                                    + 0.3 * (t * (9 + i * 2) as f64 + 2. * phase).sin()
                                    + 0.1 * jitter))
                };
                prev = if x == 0 { ridge(0., rng.unit()) } else { next };
                next = ridge((x + 16) as f64, rng.unit());
            }
            let start = (prev + (next - prev) * f64::from(x % 16) / 16.) as u32;
            for y in start..h {
                img.put_pixel(x, y, Rgb(color));
            }
        }
    }
    if lake {
        let horizon = h * 72 / 100;
        for row in img.rows_mut().skip(horizon as usize) {
            for pixel in row {
                *pixel = Rgb(water)
            }
        }
        for _ in 0..14 {
            let y = rng.between((horizon + 8).into(), (h - 8).into()) as u32;
            let left = rng.between(0, w.saturating_sub(200).into()) as u32;
            for x in left..w.min(left + rng.between(60, 220) as u32) {
                for yy in y..y + 2 {
                    img.put_pixel(x, yy, Rgb(mix(water, [255; 3], 0.35)));
                }
            }
        }
    }
    img
}

pub fn jpeg(path: &Path, img: &RgbImage) -> Result<()> {
    let mut file = BufWriter::new(File::create(path)?);
    JpegEncoder::new_with_quality(&mut file, 86).encode_image(img)?;
    file.flush()?;
    Ok(())
}

pub fn avatar(path: &Path, seed: u32, kind: &str) -> Result<()> {
    if kind == "landscape" {
        return jpeg(
            path,
            &landscape(seed, (320, 320), Some(seed.is_multiple_of(2))),
        );
    }
    let mut rng = Random::new(seed);
    let b = COLORS[(seed as usize + 2) % 6][3];
    let mut img = gradient(320, 320, COLORS[seed as usize % 6][0], b);
    for _ in 0..5 {
        let r = rng.between(40, 110) as f32;
        let cx = rng.between(0, 320) as f32;
        let cy = rng.between(0, 320) as f32;
        let c = mix(b, [255; 3], rng.unit() as f32 * 0.6);
        for (x, y, p) in img.enumerate_pixels_mut() {
            let d = (x as f32 - cx).hypot(y as f32 - cy);
            *p = Rgb(mix(p.0, c, ((r + 28. - d) / 56.).clamp(0., 1.)));
        }
    }
    jpeg(path, &img)
}

pub fn map(path: &Path, seed: u32) -> Result<()> {
    let mut rng = Random::new(seed);
    let park = (rng.between(40, 320), rng.between(40, 240));
    let pond = (rng.between(380, 550), rng.between(280, 410));
    let roads: Vec<_> = (0..9)
        .map(|_| (rng.unit() < 0.5, rng.between(0, 560), rng.between(-40, 40)))
        .collect();
    RgbImage::from_fn(640, 480, |x, y| {
        let (x, y) = (i64::from(x), i64::from(y));
        let mut color = [241, 238, 232];
        if (park.0..park.0 + 165).contains(&x) && (park.1..park.1 + 115).contains(&y) {
            color = [205, 232, 196]
        }
        if (x - pond.0).pow(2) * 4 + (y - pond.1).pow(2) * 9 < 22500 {
            color = [174, 212, 236]
        }
        for &(horizontal, offset, slope) in &roads {
            let (a, b) = if horizontal { (x, y) } else { (y, x) };
            if (b - offset - a * slope / 500).abs() < 4 {
                color = [255; 3]
            }
        }
        let distance = (x - 320 - (y - 240).abs() / 4)
            .abs()
            .min((y - 250 + (x - 285).abs() / 7).abs());
        Rgb(match distance {
            0..=7 => [253, 226, 160],
            8..=10 => [214, 206, 190],
            _ => color,
        })
    })
    .save(path)?;
    Ok(())
}

pub fn sticker(path: &Path, size: u32) -> Result<()> {
    let img = RgbaImage::from_fn(512, 512, |x, y| {
        let (x, y) = (x as f32 - 256., y as f32 - 256.);
        let d = x.hypot(y);
        let angle = std::f32::consts::PI / 6.;
        let off = (y.atan2(x) / angle).round() * angle - y.atan2(x);
        Rgba(
            if ((x.abs() - 50.) / 20.).hypot((y + 22.) / 28.) < 1.
                || (y > 48. && ((x / 80.).hypot((y - 30.) / 60.) - 1.).abs() < 0.11)
            {
                [60, 40, 30, 255]
            } else if ((x.abs() - 95.) / 20.).hypot((y - 30.) / 15.) < 1. {
                [255, 140, 110, 210]
            } else if d <= 140. {
                [255, 204, 51, 255]
            } else if d <= 150. {
                [240, 150, 20, 255]
            } else if d <= 235. && d * off.sin().abs() < 17. {
                [255, 176, 32, 255]
            } else {
                [0; 4]
            },
        )
    });
    if size == 512 {
        img.save(path)?
    } else {
        imageops::resize(&img, size, size, imageops::FilterType::Lanczos3).save(path)?
    }
    Ok(())
}

pub fn tgs(path: &Path) -> Result<()> {
    let mut gzip = GzEncoder::new(File::create(path)?, Compression::default());
    gzip.write_all(include_bytes!("../fixtures/sun.json"))?;
    gzip.finish()?;
    Ok(())
}

// A single-page text PDF with a built-in monospaced font.
pub fn budget(path: &Path) -> Result<()> {
    let content = "BT /F1 24 Tf 64 720 Td (Cabin trip budget) Tj /F1 14 Tf 30 TL T*
        (Cabin, two nights ........ 90.00) Tj T* (Groceries ................ 25.00) Tj T*
        (Fuel ..................... 12.50) Tj T* (Ferry .................... 8.00) Tj T*
        (Total per person ........ 135.50) Tj ET";
    let mut pdf = String::from("%PDF-1.4\n");
    let mut xref = String::from("xref\n0 6\n0000000000 65535 f \n");
    for (i,obj) in [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>",
        &format!("<< /Length {} >>\nstream\n{content}\nendstream",content.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>",
    ].iter().enumerate(){
        xref.push_str(&format!("{:010} 00000 n \n",pdf.len()));
        pdf.push_str(&format!("{} 0 obj\n{obj}\nendobj\n",i+1));
    }
    pdf.push_str(&format!(
        "{xref}trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        pdf.len()
    ));
    std::fs::write(path, pdf)?;
    Ok(())
}
