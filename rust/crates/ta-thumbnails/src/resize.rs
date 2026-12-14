//! Match Pillow's thumbnail geometry, reducing_gap=2, and 8-bit Lanczos passes.
use super::SIZE;
use image::{Rgba, RgbaImage};
use std::f64::consts::PI;

fn dimensions(w: u32, h: u32) -> (u32, u32) {
    if w.max(h) <= SIZE {
        return (w, h);
    }
    let aspect = w as f64 / h as f64;
    let edge = SIZE as f64;
    // Choose the integer dimension that minimizes the aspect ratio error.
    let nearest = |value: f64, error: &dyn Fn(f64) -> f64| {
        let (lo, hi) = (value.floor(), value.ceil());
        (if error(lo) <= error(hi) { lo } else { hi }) as u32
    };
    if w <= h {
        (
            nearest(edge * aspect, &|n| (aspect - n / edge).abs()).max(1),
            SIZE,
        )
    } else {
        (
            SIZE,
            nearest(edge / aspect, &|n| (aspect - edge / n).abs()).max(1),
        )
    }
}

pub(super) fn thumbnail(mut src: RgbaImage) -> RgbaImage {
    let (w, h) = src.dimensions();
    let (tw, th) = dimensions(w, h);
    if (w, h) == (tw, th) {
        return src;
    }
    // Interpolate premultiplied colors, avoiding fringes at transparent edges.
    let alpha = src.pixels().any(|p| p[3] != 255);
    if alpha {
        for p in src.pixels_mut() {
            let a = u16::from(p[3]);
            for c in &mut p.0[..3] {
                *c = ((u16::from(*c) * a + 127) / 255) as u8;
            }
        }
    }
    let fx = (w / (2 * tw)).max(1);
    let fy = (h / (2 * th)).max(1);
    if fx > 1 || fy > 1 {
        src = reduce(&src, fx, fy);
    }
    // Partial blocks count only for their fraction of the input rectangle.
    // Pillow passes this rectangle to its resampler as single-precision floats.
    let horizontal = weights(src.width(), tw, w as f32 / fx as f32);
    let rows = RgbaImage::from_fn(tw, src.height(), |x, y| {
        horizontal[x as usize].filter(|i| *src.get_pixel(i, y))
    });
    let vertical = weights(rows.height(), th, h as f32 / fy as f32);
    RgbaImage::from_fn(tw, th, |x, y| {
        let mut p = vertical[y as usize].filter(|i| *rows.get_pixel(x, i));
        if alpha && p[3] != 0 {
            let a = u16::from(p[3]);
            for c in &mut p.0[..3] {
                *c = (u16::from(*c) * 255 / a).min(255) as u8;
            }
        }
        p
    })
}

fn reduce(src: &RgbaImage, fx: u32, fy: u32) -> RgbaImage {
    let (w, h) = src.dimensions();
    RgbaImage::from_fn(w.div_ceil(fx), h.div_ceil(fy), |x, y| {
        let (left, top) = (x * fx, y * fy);
        let (right, bottom) = ((left + fx).min(w), (top + fy).min(h));
        let count = u64::from((right - left) * (bottom - top));
        let mut sums = [count / 2; 4];
        for row in top..bottom {
            for col in left..right {
                let pixel = src.get_pixel(col, row);
                for (sum, c) in sums.iter_mut().zip(pixel.0) {
                    *sum += u64::from(c);
                }
            }
        }
        // The reciprocal is truncated before multiplication in Pillow.
        let reciprocal = (1 << 24) / count;
        Rgba(sums.map(|sum| ((sum * reciprocal) >> 24) as u8))
    })
}

const PRECISION: i32 = 1 << 22;

struct Kernel {
    start: u32,
    coefficients: Vec<i32>,
}

impl Kernel {
    fn filter(&self, pixel: impl Fn(u32) -> Rgba<u8>) -> Rgba<u8> {
        let mut sums = [PRECISION / 2; 4];
        for (i, weight) in self.coefficients.iter().enumerate() {
            let p = pixel(self.start + i as u32);
            for (sum, c) in sums.iter_mut().zip(p.0) {
                *sum += *weight * i32::from(c);
            }
        }
        Rgba(sums.map(|v| (v / PRECISION).clamp(0, 255) as u8))
    }
}

fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        1.0
    } else {
        (x * PI).sin() / (x * PI)
    }
}

fn weights(input: u32, output: u32, extent: f32) -> Vec<Kernel> {
    let scale = f64::from(extent) / f64::from(output);
    let width = scale.max(1.0);
    (0..output)
        .map(|i| {
            let center = (f64::from(i) + 0.5) * scale;
            let start = (center - 3.0 * width + 0.5) as u32;
            let end = ((center + 3.0 * width + 0.5) as u32).min(input);
            let samples: Vec<_> = (start..end)
                .map(|j| {
                    let d = (f64::from(j) - center + 0.5) / width;
                    if d.abs() >= 3.0 {
                        0.0
                    } else {
                        sinc(d) * sinc(d / 3.0)
                    }
                })
                .collect();
            let total: f64 = samples.iter().sum();
            let coefficients = samples
                .into_iter()
                .map(|v| (v / total * f64::from(PRECISION)).round() as i32)
                .collect();
            Kernel {
                start,
                coefficients,
            }
        })
        .collect()
}
