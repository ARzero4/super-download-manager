//! Procedurally drawn app icon (no binary assets needed): a blue disc with a white
//! down-arrow over a baseline.

pub fn rgba(size: u32) -> Vec<u8> {
    let s = size as f32;
    let mut px = vec![0u8; (size * size * 4) as usize];
    let c = s / 2.0;
    let r = s * 0.47;
    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let d = ((fx - c).powi(2) + (fy - c).powi(2)).sqrt();
            // Anti-aliased disc.
            let a = (r - d + 0.5).clamp(0.0, 1.0);
            if a <= 0.0 {
                continue;
            }
            // Vertical gradient.
            let t = fy / s;
            let (mut cr, mut cg, mut cb) = (
                lerp(0x2f as f32, 0x15 as f32, t),
                lerp(0x8c as f32, 0x5e as f32, t),
                lerp(0xff as f32, 0xd8 as f32, t),
            );
            if in_arrow(fx / s, fy / s) {
                cr = 255.0;
                cg = 255.0;
                cb = 255.0;
            }
            let i = ((y * size + x) * 4) as usize;
            px[i] = cr as u8;
            px[i + 1] = cg as u8;
            px[i + 2] = cb as u8;
            px[i + 3] = (a * 255.0) as u8;
        }
    }
    px
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Arrow shape in unit coordinates.
fn in_arrow(x: f32, y: f32) -> bool {
    // Shaft.
    let shaft = (x - 0.5).abs() < 0.085 && y > 0.2 && y < 0.56;
    // Head: triangle from y=0.48 to y=0.72.
    let head = (0.46..=0.72).contains(&y) && (x - 0.5).abs() < (0.72 - y) * 0.95;
    // Baseline.
    let base = y > 0.76 && y < 0.83 && (x - 0.5).abs() < 0.24;
    shaft || head || base
}
