//! Copying and comparing of memory with the instructions the crashes were seen at.
//!
//! The service crashed in the `memcmp` and `memcpy` of glibc, which use 32-byte AVX2 loads,
//! compares and stores, and `rep movsb` for copies of a medium size. A static musl binary has
//! none of that in its libc, so the same instructions are used here directly.

/// The name of the implementation behind [`copy`] and [`first_difference`].
pub fn implementation() -> &'static str {
    if avx2() {
        "avx2"
    } else {
        "scalar (no AVX2 on this CPU or architecture)"
    }
}

#[cfg(target_arch = "x86_64")]
fn avx2() -> bool {
    std::arch::is_x86_feature_detected!("avx2")
}

#[cfg(not(target_arch = "x86_64"))]
fn avx2() -> bool {
    false
}

/// Copies `src` to `dst` with unaligned 32-byte loads and stores.
pub fn copy(dst: &mut [u8], src: &[u8]) {
    assert_eq!(dst.len(), src.len(), "the buffers have the same length");

    #[cfg(target_arch = "x86_64")]
    if avx2() {
        // SAFETY: AVX2 is available and the slices have the same length.
        unsafe { x86::copy(dst, src) };
        return;
    }

    for (d, s) in dst.iter_mut().zip(src) {
        *d = *s;
    }
}

/// Copies `src` to `dst` with `rep movsb`, as glibc does for a part of the sizes.
pub fn copy_string_op(dst: &mut [u8], src: &[u8]) {
    assert_eq!(dst.len(), src.len(), "the buffers have the same length");

    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: both pointers are valid for `len` bytes and the buffers don't overlap:
        // one of them is borrowed mutably.
        unsafe { x86::copy_rep_movsb(dst.as_mut_ptr(), src.as_ptr(), src.len()) };
    }

    #[cfg(not(target_arch = "x86_64"))]
    dst.copy_from_slice(src);
}

/// Returns the offset of the first byte which differs, comparing 32 bytes at a time. The
/// slices have to be of the same length.
pub fn first_difference(a: &[u8], b: &[u8]) -> Option<usize> {
    assert_eq!(a.len(), b.len(), "the buffers have the same length");

    #[cfg(target_arch = "x86_64")]
    if avx2() {
        // SAFETY: AVX2 is available and the slices have the same length.
        return unsafe { x86::first_difference(a, b) };
    }

    a.iter().zip(b).position(|(x, y)| x != y)
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::{
        __m256i, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_storeu_si256,
    };

    /// Four vectors per iteration, like the main loop of the `memmove` of glibc.
    ///
    /// # Safety
    ///
    /// The CPU has to support AVX2 and the slices have to be of the same length.
    #[target_feature(enable = "avx2")]
    pub unsafe fn copy(dst: &mut [u8], src: &[u8]) {
        let len = src.len();
        let s = src.as_ptr();
        let d = dst.as_mut_ptr();
        let mut i = 0;

        while i + 128 <= len {
            let v0 = _mm256_loadu_si256(s.add(i).cast::<__m256i>());
            let v1 = _mm256_loadu_si256(s.add(i + 32).cast::<__m256i>());
            let v2 = _mm256_loadu_si256(s.add(i + 64).cast::<__m256i>());
            let v3 = _mm256_loadu_si256(s.add(i + 96).cast::<__m256i>());
            _mm256_storeu_si256(d.add(i).cast::<__m256i>(), v0);
            _mm256_storeu_si256(d.add(i + 32).cast::<__m256i>(), v1);
            _mm256_storeu_si256(d.add(i + 64).cast::<__m256i>(), v2);
            _mm256_storeu_si256(d.add(i + 96).cast::<__m256i>(), v3);
            i += 128;
        }
        while i + 32 <= len {
            let v = _mm256_loadu_si256(s.add(i).cast::<__m256i>());
            _mm256_storeu_si256(d.add(i).cast::<__m256i>(), v);
            i += 32;
        }
        while i < len {
            *d.add(i) = *s.add(i);
            i += 1;
        }
    }

    /// `vpcmpeqb` and `vpmovmskb` over 32 bytes, like the `memcmp` of glibc.
    ///
    /// # Safety
    ///
    /// The CPU has to support AVX2 and the slices have to be of the same length.
    #[target_feature(enable = "avx2")]
    pub unsafe fn first_difference(a: &[u8], b: &[u8]) -> Option<usize> {
        let len = a.len();
        let x = a.as_ptr();
        let y = b.as_ptr();
        let mut i = 0;

        while i + 32 <= len {
            let u = _mm256_loadu_si256(x.add(i).cast::<__m256i>());
            let v = _mm256_loadu_si256(y.add(i).cast::<__m256i>());
            let equal = _mm256_movemask_epi8(_mm256_cmpeq_epi8(u, v)) as u32;
            if equal != u32::MAX {
                return Some(i + (!equal).trailing_zeros() as usize);
            }
            i += 32;
        }
        while i < len {
            if *x.add(i) != *y.add(i) {
                return Some(i);
            }
            i += 1;
        }

        None
    }

    /// # Safety
    ///
    /// `dst` and `src` have to be valid for `len` bytes and must not overlap.
    pub unsafe fn copy_rep_movsb(dst: *mut u8, src: *const u8, len: usize) {
        // The direction flag is clear on entry of a function by the ABI.
        std::arch::asm!(
            "rep movsb",
            inout("rcx") len => _,
            inout("rdi") dst => _,
            inout("rsi") src => _,
            options(nostack, preserves_flags)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{copy, copy_string_op, first_difference};
    use crate::util::Rng;

    #[test]
    fn copies_are_exact_for_every_tail_length() {
        let mut rng = Rng::new(3);

        for len in [0usize, 1, 31, 32, 33, 127, 128, 129, 1000, 4096 + 77] {
            let mut src = vec![0u8; len];
            rng.fill(&mut src);

            let mut dst = vec![0xaa; len];
            copy(&mut dst, &src);
            assert_eq!(dst, src, "len {len}");

            let mut dst = vec![0x55; len];
            copy_string_op(&mut dst, &src);
            assert_eq!(dst, src, "len {len}");
        }
    }

    #[test]
    fn first_difference_is_found_at_every_position() {
        let mut a = vec![0u8; 300];
        Rng::new(4).fill(&mut a);
        let mut b = a.clone();

        assert_eq!(first_difference(&a, &b), None);
        for position in [0usize, 1, 31, 32, 63, 64, 255, 256, 290, 299] {
            b[position] ^= 0x80;
            assert_eq!(first_difference(&a, &b), Some(position));
            b[position] ^= 0x80;
        }
        // The first of two differences is reported.
        b[10] ^= 1;
        b[200] ^= 1;
        assert_eq!(first_difference(&a, &b), Some(10));
    }
}
