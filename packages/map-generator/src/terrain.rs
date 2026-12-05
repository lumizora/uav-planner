//! Continuous bare-earth elevation in metres, using local UTM coordinates.

pub(crate) struct Terrain {
    pub(crate) seed: u64,
    pub(crate) site: [f64; 2],
}

impl Terrain {
    pub(crate) fn height(&self, x: f64, y: f64) -> f64 {
        let x = x - self.site[0];
        let y = y - self.site[1];

        let warp = 3_000.0 * noise(self.seed ^ 0x812d, x, y, 52_000.0);
        let northern_ridge = y - (23_000.0 + 0.28 * x + 6_500.0 * (x / 28_000.0).sin() + warp);
        let southwest_ridge = y - (-32_000.0 - 0.32 * x + 6_000.0 * (x / 20_000.0).sin() - warp);
        let valley = y - (0.12 * x + 8_000.0 * (x / 23_000.0).sin());

        let mut relief = 0.0;
        let mut amplitude = 47.0;
        let mut wavelength = 48_000.0;
        // The shortest octave is 1,500 m, resolvable on the regional DEM.
        for octave in 0..6 {
            relief += amplitude * noise(self.seed.wrapping_add(octave), x, y, wavelength);
            amplitude *= 0.45;
            wavelength *= 0.5;
        }

        72.0 + 150.0 * ridge(northern_ridge, 10_000.0) + 90.0 * ridge(southwest_ridge, 7_000.0)
            - 18.0 * ridge(valley, 3_800.0)
            + relief
    }
}

fn ridge(distance: f64, width: f64) -> f64 {
    (-(distance / width).powi(2)).exp()
}

fn noise(seed: u64, x: f64, y: f64, wavelength: f64) -> f64 {
    let x = x / wavelength;
    let y = y / wavelength;
    let col = x.floor() as i64;
    let row = y.floor() as i64;
    let sx = smooth(x - col as f64);
    let sy = smooth(y - row as f64);
    let north = sample(seed, col, row) * (1.0 - sx) + sample(seed, col + 1, row) * sx;
    let south = sample(seed, col, row + 1) * (1.0 - sx) + sample(seed, col + 1, row + 1) * sx;
    north * (1.0 - sy) + south * sy
}

fn smooth(t: f64) -> f64 {
    t * t * t * (t * (6.0 * t - 15.0) + 10.0)
}

fn sample(seed: u64, col: i64, row: i64) -> f64 {
    let mut hash =
        seed ^ (col as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (row as u64).rotate_left(32);
    hash = (hash ^ (hash >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash = (hash ^ (hash >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^= hash >> 31;
    (hash >> 11) as f64 * (2.0 / (1_u64 << 53) as f64) - 1.0
}
