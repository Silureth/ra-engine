//! `ra-tool bink FILE.bik --dll binkw32.dll [--ref ref.yuv] [--png N --out F.png]`:
//! decodes a Bink file; with `--ref`, compares every frame with a raw
//! YUV 4:2:0 reference (e.g. `ffmpeg -i F.bik -f rawvideo -pix_fmt yuv420p ref.yuv`).

use std::path::PathBuf;

use ra_bink::{Decoder, Header, Tables};

pub fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut file = None;
    let mut dll = None;
    let mut reference = None;
    let mut crcs: Option<Vec<u32>> = None;
    let mut png_frame = None;
    let mut out = PathBuf::from("frame.png");
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--dll" => dll = it.next().map(PathBuf::from),
            "--ref" => reference = it.next().map(PathBuf::from),
            "--framecrc" => {
                // ffmpeg -i F.bik -f framecrc -pix_fmt yuv420p crc.txt
                let text = std::fs::read_to_string(it.next().ok_or("--framecrc needs a file")?)?;
                crcs = Some(
                    text.lines()
                        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
                        .filter_map(|l| l.rsplit(',').next())
                        .map(|c| u32::from_str_radix(c.trim().trim_start_matches("0x"), 16))
                        .collect::<Result<_, _>>()?,
                );
            }
            "--png" => png_frame = Some(it.next().ok_or("--png needs a frame")?.parse::<usize>()?),
            "--out" => out = PathBuf::from(it.next().ok_or("--out needs a file")?),
            _ => file = Some(PathBuf::from(a)),
        }
    }
    let file = file.ok_or("usage: ra-tool bink FILE.bik --dll binkw32.dll [--ref ref.yuv] [--png N --out F.png]")?;
    let tables = Tables::from_dll(&std::fs::read(dll.ok_or("--dll binkw32.dll is required")?)?)?;
    let data = std::fs::read(&file)?;
    let header = Header::parse(&data)?;
    let (w, h) = (header.width as usize, header.height as usize);
    println!(
        "{}: BIK{} {}x{} {} frames {}/{} fps, flags {:#x}, {} audio tracks",
        file.display(), header.revision as char, w, h, header.frames, header.fps_num, header.fps_den,
        header.flags, header.audio_tracks
    );
    let reference = match reference {
        Some(r) => Some(std::fs::read(r)?),
        None => None,
    };
    let frame_size = w * h + 2 * (w / 2) * (h / 2);
    let mut dec = Decoder::new(header.clone(), &tables)?;
    let start = std::time::Instant::now();
    let mut exact = 0;
    for i in 0..header.frames as usize {
        let packet = header.video_packet(&data, i)?;
        if let Err(e) = dec.decode(packet) {
            println!("frame {i}: decode error: {e}");
            break;
        }
        if let Some(r) = &reference {
            let base = i * frame_size;
            let mut diffs = 0;
            let mut first = None;
            let dims = [(w, h, 0), (w / 2, h / 2, w * h), (w / 2, h / 2, w * h + (w / 2) * (h / 2))];
            for (p, &(pw, ph, off)) in dims.iter().enumerate() {
                let plane = &dec.planes[p];
                for y in 0..ph {
                    for x in 0..pw {
                        let ours = plane.data[y * plane.stride + x];
                        let theirs = r.get(base + off + y * pw + x).copied().unwrap_or(0);
                        if ours != theirs {
                            diffs += 1;
                            first.get_or_insert((p, x, y, ours, theirs));
                        }
                    }
                }
            }
            if diffs == 0 {
                exact += 1;
            } else {
                println!("frame {i} (key {}): {diffs} differing samples, first {:?}", header.is_keyframe(i), first.unwrap());
                if diffs > 0 && exact == i {
                    println!("  (first mismatch)");
                }
            }
        }
        if let Some(c) = &crcs {
            let mut a = 0u32; // ffmpeg starts its Adler-32 at 0
            let mut b = 0u32;
            let dims = [(w, h), (w / 2, h / 2), (w / 2, h / 2)];
            for (p, &(pw, ph)) in dims.iter().enumerate() {
                let plane = &dec.planes[p];
                for y in 0..ph {
                    for &v in &plane.data[y * plane.stride..y * plane.stride + pw] {
                        a = (a + v as u32) % 65521;
                        b = (b + a) % 65521;
                    }
                }
            }
            let ours = (b << 16) | a;
            if c.get(i) == Some(&ours) {
                exact += 1;
            } else {
                println!("frame {i} (key {}): checksum {ours:#010x}, reference {:?}", header.is_keyframe(i), c.get(i));
            }
        }
        if png_frame == Some(i) {
            let rgb = yuv_to_rgb(&dec, w, h);
            crate::png::rgb888(&out, w as u32, h as u32, &rgb)?;
            println!("wrote frame {i} to {}", out.display());
        }
    }
    let secs = start.elapsed().as_secs_f64();
    println!("decoded in {secs:.2} s ({:.1} frames/s)", header.frames as f64 / secs);
    if reference.is_some() || crcs.is_some() {
        println!("{exact} of {} frames identical to the reference", header.frames);
    }
    Ok(())
}

/// BT.601 limited range YUV -> 0xRRGGBB.
pub fn yuv_to_rgb(dec: &Decoder, w: usize, h: usize) -> Vec<u32> {
    let (yp, up, vp) = (&dec.planes[0], &dec.planes[1], &dec.planes[2]);
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let yy = yp.data[y * yp.stride + x] as f32 - 16.0;
            let u = up.data[(y / 2) * up.stride + x / 2] as f32 - 128.0;
            let v = vp.data[(y / 2) * vp.stride + x / 2] as f32 - 128.0;
            let c = |f: f32| f.round().clamp(0.0, 255.0) as u32;
            let r = c(1.164 * yy + 1.596 * v);
            let g = c(1.164 * yy - 0.392 * u - 0.813 * v);
            let b = c(1.164 * yy + 2.017 * u);
            out.push(r << 16 | g << 8 | b);
        }
    }
    out
}
