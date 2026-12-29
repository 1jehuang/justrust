// Compile-time lookup table: a 6-bit RGB index to a packed display color.
// Raise N to 262144 to cover the whole color cube in the GPU benchmark.
const N: usize = 4096;

const fn color(index: u32) -> u32 {
    let r = (index >> 12) & 63;
    let g = (index >> 6) & 63;
    let b = index & 63;
    let r = (r << 2) | (r >> 4);
    let g = (g << 2) | (g >> 4);
    let b = (b << 2) | (b >> 4);
    let r = (r * r + 128) >> 8;
    let g = (g * g + 128) >> 8;
    let b = (b * b + 128) >> 8;
    let y = (77 * r + 150 * g + 29 * b) >> 8;
    let r = (3 * r + y) >> 2;
    let g = (3 * g + y) >> 2;
    let b = (3 * b + y) >> 2;
    (r << 16) | (g << 8) | b
}

const PALETTE: [u32; N] = {
    let mut t = [0; N];
    let mut i = 0;
    while i < N {
        t[i] = color(i as u32);
        i += 1;
    }
    t
};

fn main() {
    let mut sum = 0u64;
    let mut i = 0;
    while i < N {
        sum += PALETTE[i] as u64;
        i += 1;
    }
    println!("{} {} {}", PALETTE[N / 2], PALETTE[N - 1], sum);
}
