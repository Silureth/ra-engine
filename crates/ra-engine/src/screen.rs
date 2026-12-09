//! Presenting the game's 1024×768 picture in a window of any size: as large
//! as fits keeping 4:3 (1024×768 is too big for whole multiples to work on
//! common screens), centred on black.

pub const W: u32 = 1024;
pub const H: u32 = 768;

/// Where the game picture lands in the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub window: (u32, u32),
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Layout {
    pub fn new(ww: u32, wh: u32) -> Layout {
        let (ww, wh) = (ww.max(1), wh.max(1));
        let (w, h) = if ww * H <= wh * W {
            (ww, ww * H / W)
        } else {
            (wh * W / H, wh)
        };
        Layout { window: (ww, wh), x: (ww - w) / 2, y: (wh - h) / 2, w: w.max(1), h: h.max(1) }
    }

    /// A window position (physical pixels) as the nearest game position.
    pub fn game_point(self, px: f64, py: f64) -> (u32, u32) {
        let gx = (px - self.x as f64) * W as f64 / self.w as f64;
        let gy = (py - self.y as f64) * H as f64 / self.h as f64;
        (gx.clamp(0.0, W as f64 - 1.0) as u32, gy.clamp(0.0, H as f64 - 1.0) as u32)
    }
}

/// Scales `pixels` (0xRRGGBB, `sw`×`sh`) into `out` (window-sized).
pub fn present(layout: &Layout, pixels: &[u32], sw: u32, sh: u32, out: &mut [u32]) {
    let (ww, wh) = layout.window;
    let cols: Vec<usize> = (0..layout.w).map(|x| (x * sw / layout.w) as usize).collect();
    for wy in 0..wh {
        let row = &mut out[(wy * ww) as usize..((wy + 1) * ww) as usize];
        if wy < layout.y || wy >= layout.y + layout.h {
            row.fill(0);
            continue;
        }
        let sy = ((wy - layout.y) * sh / layout.h) as usize;
        let src = &pixels[sy * sw as usize..(sy + 1) * sw as usize];
        let (left, rest) = row.split_at_mut(layout.x as usize);
        let (mid, right) = rest.split_at_mut(layout.w as usize);
        left.fill(0);
        right.fill(0);
        if layout.w == sw {
            mid.copy_from_slice(src);
        } else {
            for (d, &sx) in mid.iter_mut().zip(&cols) {
                *d = src[sx];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_keep_4_3() {
        assert_eq!(Layout::new(1024, 768), Layout { window: (1024, 768), x: 0, y: 0, w: 1024, h: 768 });
        assert_eq!(Layout::new(1920, 1080), Layout { window: (1920, 1080), x: 240, y: 0, w: 1440, h: 1080 });
        assert_eq!(Layout::new(2048, 1600), Layout { window: (2048, 1600), x: 0, y: 32, w: 2048, h: 1536 });
    }

    #[test]
    fn maps_window_points_to_the_game() {
        let l = Layout::new(1920, 1080);
        assert_eq!(l.game_point(240.0, 0.0), (0, 0));
        assert_eq!(l.game_point(1679.0, 1079.0), (1023, 767));
        assert_eq!(l.game_point(10.0, 10.0), (0, 7));
    }
}
