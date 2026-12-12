//! Only FFmpeg-dependent rows degrade to unavailable on an encoder failure.
use std::{
    io::{self, Write},
    path::Path,
    process::{Command, Stdio},
};

use crate::{art, script::Random};
use image::{Rgb, RgbImage, imageops};

fn ffmpeg() -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-nostdin", "-y", "-filter_threads", "1"])
        .env_remove("DATABASE_URL")
        .env("DB_TYPE", "sqlite");
    cmd
}

fn encode(
    mut cmd: Command,
    path: &Path,
    frames: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> bool {
    // Outputs are in backups/media/<chat>. Only the encoder sees these
    // environment variables. SQLx always uses the explicit local path.
    let backup = path.ancestors().nth(3).unwrap();
    let Ok(output) = tempfile::Builder::new()
        .suffix(path.file_name().unwrap())
        .tempfile_in(path.parent().unwrap())
    else {
        return false;
    };
    cmd.env("BACKUP_PATH", backup)
        .env("DB_PATH", backup.join(crate::DB))
        .args(["-threads", "2"])
        .arg(output.path())
        .stdin(Stdio::piped());
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let mut input = child.stdin.take().unwrap();
    let written = frames(&mut input);
    drop(input);
    child.wait().is_ok_and(|s| s.success())
        && written.is_ok()
        && output
            .path()
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
        && output.persist_noclobber(path).is_ok()
}

pub fn voice(path: &Path, seconds: u32, seed: u32) -> bool {
    let f = 150 + seed % 60;
    let src = format!(
        "aevalsrc=0.4*sin(2*PI*{f}*t)*(0.5+0.5*sin(2*PI*3.1*t))*(0.6+0.4*sin(2*PI*0.37*t)):s=48000:d={seconds}"
    );
    let mut cmd = ffmpeg();
    cmd.args(["-f", "lavfi", "-i", &src, "-c:a", "libopus", "-b:a", "24k"]);
    encode(cmd, path, |_| Ok(()))
}

pub fn sticker(path: &Path) -> bool {
    let radius = "(150+40*sin(2*PI*T/1.5))";
    let shape = format!(
        "nullsrc=s=512x512:d=3:r=30,format=rgba,geq=r='255':g='120+80*hypot(X-256,Y-256)/{radius}':b='40':a='if(lt(hypot(X-256,Y-256),{radius}),255,0)'"
    );
    let mut cmd = ffmpeg();
    cmd.args([
        "-f",
        "lavfi",
        "-i",
        &shape,
        "-c:v",
        "libvpx-vp9",
        "-pix_fmt",
        "yuva420p",
        "-b:v",
        "0",
        "-crf",
        "40",
        "-an",
    ]);
    encode(cmd, path, |_| Ok(()))
}

pub fn clip(path: &Path, (w, h): (u32, u32), seconds: u32, seed: u32, kind: &str) -> bool {
    let mut cmd = ffmpeg();
    cmd.args([
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-s",
        &format!("{w}x{h}"),
        "-r",
        "25",
        "-i",
        "pipe:0",
    ]);
    let round = kind == "video_note";
    if kind != "animation" {
        let audio = if round {
            format!("anoisesrc=color=brown:amplitude=0.06:d={seconds}")
        } else {
            format!(
                "aevalsrc=0.3*sin(2*PI*170*t)*(0.5+0.5*sin(2*PI*3.3*t))*(0.6+0.4*sin(2*PI*0.41*t)):s=48000:d={seconds}"
            )
        };
        cmd.args(["-f", "lavfi", "-i", &audio, "-c:a", "aac", "-shortest"]);
    }
    cmd.args([
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-movflags",
        "+faststart",
    ]);
    encode(cmd, path, |input| {
        if round {
            return snow(input, seconds * 25);
        }
        let scene = art::landscape(seed, (w * 3 / 2, h), Some(true));
        for i in 0..seconds * 25 {
            let x = (scene.width() - w) * i / (seconds * 25);
            input.write_all(&imageops::crop_imm(&scene, x, 0, w, h).to_image())?;
        }
        Ok(())
    })
}

fn snow(out: &mut dyn Write, frames: u32) -> io::Result<()> {
    const SIDE: u32 = 384;
    let mut rng = Random::new(7);
    let mut scene = RgbImage::from_fn(2 * SIDE, SIDE, |_, y| {
        let t = y as f64 / SIDE as f64;
        Rgb([
            (122. + 92. * t) as u8,
            (146. + 76. * t) as u8,
            (178. + 54. * t) as u8,
        ])
    });
    for (i, (color, base, amp)) in [
        ([150, 162, 182], 0.50, 0.14),
        ([196, 204, 218], 0.64, 0.10),
        ([240, 243, 248], 0.80, 0.08),
    ]
    .into_iter()
    .enumerate()
    {
        let phase = rng.unit() * 10.;
        for x in 0..2 * SIDE {
            let t = x as f64 / SIDE as f64;
            let y = SIDE as f64
                * (base
                    - amp * ((t * (2 + i) as f64 + phase).sin() + 0.4 * (t * 7. + phase).sin()));
            for yy in y as u32..SIDE {
                scene.put_pixel(x, yy, Rgb(color));
            }
        }
    }
    for _ in 0..18 {
        let x = rng.between(16, 750);
        let y = rng.between(285, 350);
        let height = rng.between(28, 52);
        for i in 0..height {
            for j in -i / 4..=i / 4 {
                scene.put_pixel((x + j) as u32, (y - height + i) as u32, Rgb([46, 74, 66]));
            }
        }
    }
    let side = SIDE as f64;
    let flakes: Vec<_> = (0..140)
        .map(|_| {
            (
                rng.unit() * side,
                rng.unit() * side,
                0.6 + rng.unit() * 1.6,
                rng.unit() * 0.8 - 0.4,
            )
        })
        .collect();
    for i in 0..frames {
        let offset = (side * i as f64 * 0.35 / (frames - 1) as f64) as u32;
        let mut frame = imageops::crop_imm(&scene, offset, 0, SIDE, SIDE).to_image();
        for &(fx, fy, r, drift) in &flakes {
            let y = (fy + i as f64 * r * 1.6) % side;
            let x = (fx + i as f64 * drift + 3. * ((i as f64 + fy) / 9.).sin()).rem_euclid(side);
            for yy in (y - r) as u32..=(y + r).min(side - 1.) as u32 {
                for xx in (x - r) as u32..=(x + r).min(side - 1.) as u32 {
                    if (xx as f64 - x).hypot(yy as f64 - y) <= r {
                        frame.put_pixel(xx, yy, Rgb([255; 3]));
                    }
                }
            }
        }
        out.write_all(&frame)?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn successful_exit_without_output_never_adopts_an_old_clip() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("media/7");
        fs::create_dir_all(&folder)?;
        let path = folder.join("voice.ogg");
        fs::write(&path, b"old")?;
        for command in ["true", "false"] {
            assert!(!encode(Command::new(command), &path, |_| Ok(())));
            assert_eq!(fs::read(&path)?, b"old");
            assert_eq!(folder.read_dir()?.count(), 1);
        }
        Ok(())
    }
}
