//! Helpers for the "never panics on hostile input" tests: a small seeded RNG and
//! mutators that derive broken inputs from valid samples (no fuzzing framework needed;
//! the seeds keep every run reproducible).

/// xorshift64*.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.max(1))
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// `0..n` (0 when `n == 0`).
    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }

    pub fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len())]
    }

    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

const INTERESTING_U32: [u32; 12] = [0, 1, 7, 8, 9, 15, 16, 0x7f, 0xffff, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff];

/// A few random edits of `data`: bit flips, interesting values (also as big-endian
/// 32/64-bit fields, since box sizes and counts are), inserted / deleted / duplicated
/// ranges, truncation.
pub fn mutate_bytes(rng: &mut Rng, data: &[u8]) -> Vec<u8> {
    let mut d = data.to_vec();
    for _ in 0..1 + rng.below(6) {
        let len = d.len();
        match rng.below(9) {
            0 if len > 0 => {
                let i = rng.below(len);
                d[i] ^= 1 << rng.below(8);
            }
            1 if len > 0 => {
                let i = rng.below(len);
                d[i] = *rng.pick(&[0, 1, 0x7f, 0x80, 0xff, 0x47]);
            }
            2 if len >= 4 => {
                let i = rng.below(len - 3);
                d[i..i + 4].copy_from_slice(&rng.pick(&INTERESTING_U32).to_be_bytes());
            }
            3 if len >= 8 => {
                let i = rng.below(len - 7);
                let v = *rng.pick(&[0u64, 1, 16, u32::MAX as u64 + 1, i64::MAX as u64, u64::MAX, u64::MAX - 7]);
                d[i..i + 8].copy_from_slice(&v.to_be_bytes());
            }
            4 => {
                let i = rng.below(len + 1);
                let n = 1 + rng.below(16);
                let ins = rng.bytes(n);
                d.splice(i..i, ins);
            }
            5 if len > 0 => {
                let i = rng.below(len);
                let n = 1 + rng.below((len - i).min(64));
                d.drain(i..i + n);
            }
            6 if len > 0 => {
                let i = rng.below(len);
                let n = 1 + rng.below((len - i).min(256));
                let copy = d[i..i + n].to_vec();
                let at = rng.below(len + 1);
                d.splice(at..at, copy);
            }
            7 if len > 0 => d.truncate(rng.below(len)),
            _ => {
                if len > 0 {
                    let i = rng.below(len);
                    d[i] = rng.next() as u8;
                }
            }
        }
    }
    d
}

/// `edits` in-place changes (the length stays, so fixed-size packets stay aligned); half
/// of them land in the first 16 bytes of a `unit`-sized block, where the headers are.
pub fn mutate_in_place(rng: &mut Rng, data: &[u8], unit: usize, edits: usize) -> Vec<u8> {
    let mut d = data.to_vec();
    if d.is_empty() {
        return d;
    }
    for _ in 0..edits {
        let i = if rng.below(2) == 0 && unit > 0 {
            (rng.below(d.len() / unit + 1) * unit + rng.below(16)).min(d.len() - 1)
        } else {
            rng.below(d.len())
        };
        match rng.below(4) {
            0 => d[i] ^= 1 << rng.below(8),
            1 => d[i] = *rng.pick(&[0, 1, 0x3f, 0x7f, 0x80, 0xff]),
            2 if i + 4 <= d.len() => d[i..i + 4].copy_from_slice(&rng.pick(&INTERESTING_U32).to_be_bytes()),
            _ => d[i] = rng.next() as u8,
        }
    }
    d
}

const NUMBERS: [&str; 18] = [
    "0",
    "-1",
    "1",
    "-9223372036854775808",
    "9223372036854775807",
    "18446744073709551615",
    "18446744073709551616",
    "4294967295",
    "4294967296",
    "2147483648",
    "99999999999999999999999",
    "1e308",
    "1e999",
    "-0.0",
    "NaN",
    "inf",
    "0x10",
    "",
];

const SNIPPETS: [&str; 24] = [
    "\"", "'", ",", ";", "=", "$", "$$", "%", "%0", "@", "#", "\n", "\r", "\\", "/", "../", "?", "&", "<", ">", "é", "\u{feff}", "\0", "\u{10ffff}",
];

/// Replace one run of digits with an edge value (huge, near a wrap, negative, not a number).
fn replace_number(rng: &mut Rng, s: &mut String) {
    let runs: Vec<(usize, usize)> = digit_runs(s);
    if let Some(&(a, b)) = (!runs.is_empty()).then(|| rng.pick(&runs)) {
        let n = match rng.below(3) {
            0 => (u64::MAX - rng.below(3) as u64).to_string(),
            1 => (u32::MAX as u64 + 1 - rng.below(3) as u64).to_string(),
            _ => rng.pick(&NUMBERS).to_string(),
        };
        s.replace_range(a..b, &n);
    }
}

/// Only numbers changed: the structure (e.g. XML) stays valid, so the values reach the
/// code that computes with them.
pub fn mutate_numbers(rng: &mut Rng, text: &str) -> String {
    let mut s = text.to_string();
    for _ in 0..1 + rng.below(4) {
        replace_number(rng, &mut s);
    }
    s
}

/// A few random edits of a text sample: numbers swapped for edge values (huge, negative,
/// not numbers), lines dropped / duplicated / swapped, punctuation inserted, truncation,
/// or byte-level damage.
pub fn mutate_text(rng: &mut Rng, text: &str) -> String {
    let mut s = text.to_string();
    for _ in 0..1 + rng.below(4) {
        match rng.below(7) {
            0 | 1 => replace_number(rng, &mut s),
            2 => {
                let mut lines: Vec<&str> = s.lines().collect();
                if !lines.is_empty() {
                    let i = rng.below(lines.len());
                    match rng.below(3) {
                        0 => {
                            lines.remove(i);
                        }
                        1 => lines.insert(i, lines[i]),
                        _ => {
                            let j = rng.below(lines.len());
                            lines.swap(i, j);
                        }
                    }
                    s = lines.join("\n");
                }
            }
            3 | 4 => {
                let i = char_boundary(&s, rng.below(s.len() + 1));
                s.insert_str(i, rng.pick(&SNIPPETS));
            }
            5 => {
                let i = char_boundary(&s, rng.below(s.len() + 1));
                s.truncate(i);
            }
            _ => s = String::from_utf8_lossy(&mutate_bytes(rng, s.as_bytes())).into_owned(),
        }
    }
    s
}

fn digit_runs(s: &str) -> Vec<(usize, usize)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let a = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            out.push((a, i));
        } else {
            i += 1;
        }
    }
    out
}

fn char_boundary(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Run `f` on `input`; a panic fails the test with the input that caused it.
pub fn no_panic<T: std::fmt::Debug>(what: &str, input: &T, f: impl FnOnce(&T)) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(input))).is_err() {
        panic!("{what} panicked on input: {input:?}");
    }
}
