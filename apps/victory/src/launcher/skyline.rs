//! A procedural evening waterfront. Generated once in host memory, with no
//! artwork, web requests, title files or cache. Integer RGB becomes BGRX in a
//! little-endian DIB. Leave the left third quiet for the preset and adapter.

use std::sync::OnceLock;

pub(super) const WIDTH: i32 = 1600;
pub(super) const HEIGHT: i32 = 340;

pub(super) fn pixels() -> &'static [u32] {
    static PIXELS: OnceLock<Vec<u32>> = OnceLock::new();
    PIXELS.get_or_init(|| Image::make().data)
}

fn blend(a: u32, b: u32, pct: i32) -> u32 {
    let n = pct.clamp(0, 256) as u32;
    let channel = |s: u32| (((a >> s & 255) * (256 - n) + (b >> s & 255) * n) >> 8) << s;
    channel(16) | channel(8) | channel(0)
}

struct Image {
    data: Vec<u32>,
    seed: u32,
}

impl Image {
    fn rand(&mut self, limit: i32) -> i32 {
        self.seed = self.seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (self.seed >> 8) as i32 % limit
    }

    fn block(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32) {
        let left = x.clamp(0, WIDTH);
        let right = (x + w).clamp(left, WIDTH);
        for row in y.max(0)..(y + h).min(HEIGHT) {
            let pos = row * WIDTH;
            self.data[(pos + left) as usize..(pos + right) as usize].fill(rgb);
        }
    }

    fn tower(&mut self, x: i32, width: i32, top: i32, rgb: u32, spire: bool) {
        self.block(x, top, width, 246 - top, rgb);
        self.block(x + width * 3 / 4, top, width / 4, 246 - top, blend(rgb, 0x091424, 90));
        self.block(x, top, 2, 246 - top, blend(rgb, 0xffb783, 52));
        if spire {
            self.block(x + 3, top - 6, width - 6, 7, rgb);
            self.block(x + width / 3, top - 13, width / 3, 10, rgb);
            self.block(x + width / 2, top - 29, 2, 20, rgb);
            self.block(x + width / 2, top - 31, 2, 2, 0xff8974);
        }
        if top < 190 {
            self.block(x + 1, top + 1, width * 3 / 4, 1, 0xffb080);
        }
        for xx in (x + 3..x + width - 2).step_by(4) {
            for yy in (top + 5..244).step_by(5) {
                let colour = match self.rand(10) {
                    0 => 0xf4b679,
                    1 => 0xb6896d,
                    2 => 0x668a99,
                    _ => continue,
                };
                self.block(xx, yy, 2, 2, colour);
            }
        }
    }

    fn palm(&mut self, x: i32, y: i32, size: i32, lean: i32) {
        let ink = 0x081522;
        for yy in 0..HEIGHT - y {
            let dx = lean * yy * yy / size / size;
            self.block(x + dx, y + yy, 3 + yy * 6 / size, 2, ink);
        }
        for i in 0_i32..16 {
            let direction = if i % 2 == 0 { -1 } else { 1 };
            let k = i / 2;
            let length = (26 + 24 * (4 - (k - 4).abs()) + self.rand(20)) * size / 260;
            let drop = (k * 22 - 79 + self.rand(14)) * size / 260;
            for t in 0..=180 {
                let nx = x + direction * t * length / 180;
                let ny = y + t * drop / 180 - t * (180 - t) * size / 52000;
                self.block(nx, ny, 3, 2, ink);
                if t % 5 == 0 {
                    let h = (5 + self.rand(17)) * t * (180 - t) / 8000;
                    for j in 0..=h {
                        self.block(nx + direction * j / 3, ny + j, 2, 2, ink);
                    }
                }
            }
        }
    }

    fn make() -> Self {
        let mut m = Self { data: vec![0; (WIDTH * HEIGHT) as usize], seed: 21718 };
        let cx = 1090;
        for y in 0..HEIGHT {
            let sky = match y {
                0..=92 => blend(0x102c46, 0x416782, y * 256 / 92),
                93..=178 => blend(0x416782, 0xe67f70, (y - 92) * 256 / 86),
                179..=245 => blend(0xe67f70, 0xffbd79, (y - 178) * 256 / 68),
                _ => blend(0x72566e, 0x0b2336, (y - 246) * 3),
            };
            for x in 0..WIDTH {
                let d = (x - cx) * (x - cx) + (y - 185) * (y - 185);
                let v = if y >= 246 {
                    let k = (110 - (x - cx).abs()).max(0);
                    blend(sky, 0xffcb7c, k * m.rand(210) / 100)
                } else if d <= 2401 && (y < 193 || (y - 193) % 7 != 0) {
                    blend(0xffffdb, 0xffc457, (y - 135) * 2)
                } else {
                    blend(sky, 0xffc081, 185 - d / 850)
                };
                m.block(x, y, 1, 1, v);
            }
        }
        for _ in 0..260 {
            let x = m.rand(WIDTH);
            let y = m.rand(230);
            let len = m.rand(316) + 10;
            for dx in 0..len.min(WIDTH - x) {
                let i = (x + dx + y * WIDTH) as usize;
                m.data[i] = blend(m.data[i], 0xffecd6, dx.min(len - dx).min(18));
            }
        }
        for layer in 0..3 {
            let mut x = 0;
            while x < WIDTH {
                let w = m.rand(19) + 8;
                let high = (198 - (x - 837_i32).abs().min((x - 1310_i32).abs())).max(0);
                let h = 15 + m.rand(15) + high * m.rand(if layer == 2 { 15 } else { 43 }) / 100;
                let c = match layer {
                    0 => 0x654d65,
                    1 => 0x2d354d,
                    _ => 0x142535,
                };
                m.tower(x, w, 246 - h, c, false);
                x += w + m.rand(4);
            }
            if layer == 1 {
                for (x, w, y, s) in [
                    (852, 28, 118, true),
                    (817, 24, 151, false),
                    (910, 22, 174, false),
                    (1270, 25, 165, false),
                    (1312, 22, 138, true),
                    (1370, 31, 175, false),
                ] {
                    m.tower(x, w, y, 0x233448, s);
                }
            }
        }
        m.block(0, 245, WIDTH, 4, 0x132536);
        for _ in 0..310 {
            let x = m.rand(WIDTH);
            let y = m.rand(82) + 249;
            let len = 1 + m.rand(41);
            let c = if (x - cx).abs() < 71 { 0xffbb76 } else { 0x3a5767 };
            m.block(x, y, len, 1, c);
        }
        for x in 0..WIDTH {
            let y = 314 - x * 47 / WIDTH;
            m.block(x, y, 2, 7, 0x091724);
            if x % 4 != 0 {
                m.block(x, y - 1, 1, 1, 0xffb17e);
            }
            if x % 55 == 0 {
                m.block(x, y, 7, HEIGHT - y, 0x091724);
                m.block(x, y - 14, 1, 16, 0x142234);
                m.block(x - 1, y - 15, 4, 2, 0xffcf86);
            }
        }
        m.palm(633, 218, 151, -32);
        m.palm(686, 203, 164, -21);
        m.palm(1465, 59, 302, 56);
        m.palm(1540, 144, 202, 28);
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let p = (y * WIDTH + x) as usize;
                let opacity = (278 - x * 3 / 11).max(0) + (y - 270).max(0);
                m.data[p] = blend(m.data[p], 0x091420, opacity);
            }
        }
        m
    }
}
