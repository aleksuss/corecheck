//! Deterministic helpers: the random generator, the digest and the description of a mismatch.

/// A small deterministic generator (SplitMix64). The same seed gives the same data on every
/// CPU, so the results of the CPUs can be compared.
#[derive(Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number below `bound`, which has to be positive.
    pub fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    /// A number in `low..high`.
    pub fn range(&mut self, low: usize, high: usize) -> usize {
        low + self.below(high - low)
    }

    pub fn fill(&mut self, buffer: &mut [u8]) {
        let mut chunks = buffer.chunks_exact_mut(8);
        for chunk in &mut chunks {
            chunk.copy_from_slice(&self.next().to_le_bytes());
        }
        let tail = chunks.into_remainder();
        let last = self.next().to_le_bytes();
        tail.copy_from_slice(&last[..tail.len()]);
    }

    /// A string of `len` characters of the alphabet.
    pub fn string(&mut self, alphabet: &[u8], len: usize) -> String {
        (0..len)
            .map(|_| alphabet[self.below(alphabet.len())] as char)
            .collect()
    }
}

/// A 64-bit digest of the data. It only has to be deterministic and sensitive to every byte:
/// the digests of the tested CPU are compared with the ones of the reference CPU.
pub fn digest(data: &[u8]) -> u64 {
    const K: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut state = (data.len() as u64).wrapping_mul(K) ^ 0x243f_6a88_85a3_08d3;
    let mut chunks = data.chunks_exact(8);

    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().expect("a chunk of 8 bytes"));
        state = (state ^ word).wrapping_mul(K).rotate_left(29);
    }
    let mut last = [0u8; 8];
    let tail = chunks.remainder();
    last[..tail.len()].copy_from_slice(tail);
    state = (state ^ u64::from_le_bytes(last)).wrapping_mul(K);

    state ^ (state >> 32)
}

/// Combines digests into one.
pub fn combine(digests: &[u64]) -> u64 {
    let mut bytes = Vec::with_capacity(digests.len() * 8);
    for digest in digests {
        bytes.extend_from_slice(&digest.to_le_bytes());
    }
    digest(&bytes)
}

/// Describes how `got` differs from `expected`, or returns `None` if they are equal.
pub fn difference(what: &str, got: &[u8], expected: &[u8]) -> Option<String> {
    if got == expected {
        return None;
    }

    let common = got.len().min(expected.len());
    let mut differing = 0usize;
    let mut bits = 0u32;
    let mut examples = Vec::new();

    for (offset, (g, e)) in got[..common].iter().zip(&expected[..common]).enumerate() {
        if g != e {
            differing += 1;
            bits += (g ^ e).count_ones();
            if examples.len() < 4 {
                examples.push(format!(
                    "offset {offset}: expected 0x{e:02x}, got 0x{g:02x}"
                ));
            }
        }
    }

    let mut text = format!("{what} is wrong: ");
    if got.len() != expected.len() {
        text.push_str(&format!(
            "the length is {} instead of {}; ",
            got.len(),
            expected.len()
        ));
    }
    if differing == 0 {
        // Slices which compare as different but have no differing byte: the comparison
        // itself gave a wrong answer.
        if got.len() == expected.len() {
            text.push_str(
                "the comparison reported a difference, but a byte-by-byte scan finds none",
            );
        } else {
            text.push_str("the common part is equal");
        }
    } else {
        text.push_str(&format!(
            "{differing} of {common} bytes differ ({bits} bits); {}",
            examples.join("; ")
        ));
    }

    Some(text)
}

#[cfg(test)]
mod tests {
    use super::{combine, difference, digest, Rng};

    #[test]
    fn rng_is_deterministic() {
        let mut a = Rng::new(7);
        let mut b = Rng::new(7);
        let mut x = [0u8; 37];
        let mut y = [0u8; 37];

        a.fill(&mut x);
        b.fill(&mut y);
        assert_eq!(x, y);
        assert_ne!(x, [0u8; 37]);
        assert_eq!(a.next(), b.next());
        assert_ne!(Rng::new(1).next(), Rng::new(2).next());
    }

    #[test]
    fn digest_sees_every_byte_and_the_length() {
        let mut data = vec![0u8; 1027];
        Rng::new(1).fill(&mut data);
        let original = digest(&data);

        for position in [0, 1, 7, 8, 511, 1024, 1026] {
            data[position] ^= 0x10;
            assert_ne!(digest(&data), original, "position {position}");
            data[position] ^= 0x10;
        }
        assert_eq!(digest(&data), original);
        assert_ne!(digest(&data[..1026]), original);
        assert_ne!(digest(&[]), digest(&[0]));
        assert_ne!(combine(&[1, 2]), combine(&[2, 1]));
    }

    #[test]
    fn difference_is_described() {
        assert_eq!(difference("data", b"abc", b"abc"), None);

        let text = difference("data", b"abd", b"abc").unwrap();
        assert!(text.contains("1 of 3 bytes differ (3 bits)"), "{text}");
        assert!(text.contains("offset 2: expected 0x63, got 0x64"), "{text}");

        let text = difference("data", b"ab", b"abc").unwrap();
        assert!(text.contains("the length is 2 instead of 3"), "{text}");
    }
}
