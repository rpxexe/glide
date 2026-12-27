//! The picture of Glide. Also used by `build.rs`, which puts it into the program file.

pub const BLUE: u32 = 0xFF2F80ED;

/// Two overlapping screens, the front one in `color`, as rows of ARGB.
pub fn pixels(size: i32, color: u32) -> Vec<u32> {
    let inside = |x: i32, y: i32, l: i32, t: i32, r: i32, b: i32| (l..r).contains(&x) && (t..b).contains(&y);
    let pixel = |i: i32| {
        let (x, y) = (i % size * 32 / size, i / size * 32 / size);
        let stand = inside(x, y, 20, 25, 23, 28) || inside(x, y, 16, 28, 27, 30);
        if inside(x, y, 11, 10, 32, 25) || stand {
            color
        } else if inside(x, y, 0, 2, 21, 17) && !inside(x, y, 9, 8, 32, 32) {
            0xFFB9C0CA
        } else {
            0
        }
    };
    (0..size * size).map(pixel).collect()
}
