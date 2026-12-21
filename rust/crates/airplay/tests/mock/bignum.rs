//! Modular arithmetic for the receiver side of SRP: Montgomery multiplication on 64-bit limbs.
//! Only for odd moduli and for values below the modulus. Not constant time; tests only.

/// An odd modulus with its Montgomery constants.
pub struct Modulus {
    /// Little-endian limbs.
    n: Vec<u64>,
    /// `-n^-1 mod 2^64`.
    n0: u64,
    /// `R^2 mod n`, R = 2^(64 * limbs).
    r2: Vec<u64>,
    /// Length of the modulus in bytes.
    pub bytes: usize,
}

fn mac(t: u64, a: u64, b: u64, c: u64) -> (u64, u64) {
    let v = u128::from(t) + u128::from(a) * u128::from(b) + u128::from(c);
    (v as u64, (v >> 64) as u64)
}

fn at_least(a: &[u64], n: &[u64]) -> bool {
    // `a` may have one limb more than `n`.
    if a.len() > n.len() && a[n.len()..].iter().any(|x| *x != 0) {
        return true;
    }
    for i in (0..n.len()).rev() {
        if a[i] != n[i] {
            return a[i] > n[i];
        }
    }
    true
}

fn subtract(a: &mut [u64], n: &[u64]) {
    let mut borrow = 0u64;
    for (i, limb) in a.iter_mut().enumerate() {
        let rhs = n.get(i).copied().unwrap_or(0);
        let (d1, b1) = limb.overflowing_sub(rhs);
        let (d2, b2) = d1.overflowing_sub(borrow);
        *limb = d2;
        borrow = u64::from(b1 || b2);
    }
}

impl Modulus {
    /// From big-endian bytes.
    pub fn new(be: &[u8]) -> Self {
        let bytes = be.iter().skip_while(|b| **b == 0).count();
        let limbs = bytes.div_ceil(8);
        let n = Self::limbs(be, limbs);
        let mut inv = 1u64;
        for _ in 0..6 {
            inv = inv.wrapping_mul(2u64.wrapping_sub(n[0].wrapping_mul(inv)));
        }
        assert_eq!(n[0].wrapping_mul(inv), 1, "the modulus is odd");
        // R^2 mod n by doubling 1, 2 * 64 * limbs times.
        let mut r2 = vec![0u64; limbs + 1];
        r2[0] = 1;
        for _ in 0..2 * 64 * limbs {
            let mut carry = 0;
            for limb in r2.iter_mut() {
                let next = *limb >> 63;
                *limb = (*limb << 1) | carry;
                carry = next;
            }
            if at_least(&r2, &n) {
                subtract(&mut r2, &n);
            }
        }
        r2.truncate(limbs);
        Self {
            n,
            n0: inv.wrapping_neg(),
            r2,
            bytes,
        }
    }

    fn limbs(be: &[u8], limbs: usize) -> Vec<u64> {
        let mut out = vec![0u64; limbs];
        for (i, byte) in be.iter().rev().enumerate() {
            if *byte != 0 {
                assert!(i / 8 < limbs, "a value below the modulus");
                out[i / 8] |= u64::from(*byte) << (8 * (i % 8));
            }
        }
        out
    }

    fn to_bytes(&self, x: &[u64]) -> Vec<u8> {
        let mut out: Vec<u8> = x.iter().rev().flat_map(|l| l.to_be_bytes()).collect();
        out.drain(..out.len() - self.bytes);
        out
    }

    fn mont_mul(&self, a: &[u64], b: &[u64]) -> Vec<u64> {
        let s = self.n.len();
        let mut t = vec![0u64; s + 2];
        for &bi in b.iter().take(s) {
            let mut c = 0;
            for j in 0..s {
                (t[j], c) = mac(t[j], a[j], bi, c);
            }
            let (lo, hi) = mac(t[s], 1, c, 0);
            t[s] = lo;
            t[s + 1] = hi;
            let m = t[0].wrapping_mul(self.n0);
            let (_, mut c) = mac(t[0], m, self.n[0], 0);
            for j in 1..s {
                (t[j - 1], c) = mac(t[j], m, self.n[j], c);
            }
            let (lo, hi) = mac(t[s], 1, c, 0);
            t[s - 1] = lo;
            t[s] = t[s + 1] + hi;
        }
        t.truncate(s + 1);
        if at_least(&t, &self.n) {
            subtract(&mut t, &self.n);
        }
        t.truncate(s);
        t
    }

    fn value(&self, be: &[u8]) -> Vec<u64> {
        Self::limbs(be, self.n.len())
    }

    fn one(&self) -> Vec<u64> {
        let mut one = vec![0u64; self.n.len()];
        one[0] = 1;
        one
    }

    /// `a * b mod n`, as long as the modulus.
    pub fn mul(&self, a: &[u8], b: &[u8]) -> Vec<u8> {
        let product = self.mont_mul(&self.value(a), &self.value(b));
        self.to_bytes(&self.mont_mul(&product, &self.r2))
    }

    /// `a + b mod n`, as long as the modulus.
    pub fn add(&self, a: &[u8], b: &[u8]) -> Vec<u8> {
        let (a, b) = (self.value(a), self.value(b));
        let mut sum = vec![0u64; a.len() + 1];
        let mut carry = false;
        for i in 0..a.len() {
            let (s1, c1) = a[i].overflowing_add(b[i]);
            let (s2, c2) = s1.overflowing_add(u64::from(carry));
            sum[i] = s2;
            carry = c1 || c2;
        }
        sum[a.len()] = u64::from(carry);
        if at_least(&sum, &self.n) {
            subtract(&mut sum, &self.n);
        }
        sum.truncate(a.len());
        self.to_bytes(&sum)
    }

    /// `base ^ exponent mod n`, as long as the modulus. The exponent may have any length.
    pub fn pow(&self, base: &[u8], exponent: &[u8]) -> Vec<u8> {
        let base = self.mont_mul(&self.value(base), &self.r2);
        let mut x = self.mont_mul(&self.one(), &self.r2);
        for byte in exponent {
            for bit in (0..8).rev() {
                x = self.mont_mul(&x, &x);
                if byte >> bit & 1 == 1 {
                    x = self.mont_mul(&x, &base);
                }
            }
        }
        self.to_bytes(&self.mont_mul(&x, &self.one()))
    }
}

/// Without zeros in front.
pub fn min_bytes(x: &[u8]) -> &[u8] {
    let zeros = x.iter().take_while(|b| **b == 0).count();
    &x[zeros..]
}

/// Big-endian `x`, padded to `len`.
pub fn pad(x: &[u8], len: usize) -> Vec<u8> {
    let x = min_bytes(x);
    let mut out = vec![0u8; len.saturating_sub(x.len())];
    out.extend_from_slice(x);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_numbers_come_out_right() {
        // 2^61 - 1 is prime and fits one limb; 2^127 - 1 takes two.
        let m = Modulus::new(&((1u64 << 61) - 1).to_be_bytes());
        assert_eq!(min_bytes(&m.pow(&[2], &[10])), &[4, 0]);
        assert_eq!(min_bytes(&m.mul(&[0, 7], &[9])), &[63]);
        let p = (1u128 << 127) - 1;
        let m = Modulus::new(&p.to_be_bytes());
        // Fermat: a^(p-1) = 1.
        assert_eq!(min_bytes(&m.pow(&[3], &(p - 1).to_be_bytes())), &[1]);
        let big = (p - 5).to_be_bytes();
        assert_eq!(min_bytes(&m.add(&big, &[9])), &[4]);
    }
}
