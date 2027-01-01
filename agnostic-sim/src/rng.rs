use core::{ops::Range, time::Duration};

/// xoshiro256++, seeded through splitmix64. All numbers are `u64`, so a seed gives the same
/// numbers on every machine.
#[derive(Clone, Debug)]
pub(crate) struct Xoshiro {
  s: [u64; 4],
}

impl Xoshiro {
  pub(crate) fn new(seed: u64) -> Self {
    let mut state = seed;
    let mut s = [0u64; 4];
    for word in &mut s {
      *word = splitmix64(&mut state);
    }
    Self { s }
  }

  /// One of the sources of a run that do not touch each other.
  pub(crate) fn stream(seed: u64, index: u64) -> Self {
    let mut state = seed ^ index.wrapping_mul(0xD1B5_4A32_D192_ED03);
    Self::new(splitmix64(&mut state))
  }

  #[cfg(test)]
  fn from_state(s: [u64; 4]) -> Self {
    Self { s }
  }

  pub(crate) fn next_u64(&mut self) -> u64 {
    let result = self.s[0]
      .wrapping_add(self.s[3])
      .rotate_left(23)
      .wrapping_add(self.s[0]);
    let t = self.s[1] << 17;
    self.s[2] ^= self.s[0];
    self.s[3] ^= self.s[1];
    self.s[1] ^= self.s[2];
    self.s[0] ^= self.s[3];
    self.s[2] ^= t;
    self.s[3] = self.s[3].rotate_left(45);
    result
  }

  /// Evenly in `0..n`; `0` when `n` is `0`.
  pub(crate) fn below(&mut self, n: u64) -> u64 {
    if n == 0 {
      return 0;
    }
    let zone = n.wrapping_neg() % n;
    loop {
      let wide = u128::from(self.next_u64()) * u128::from(n);
      if (wide as u64) >= zone {
        return (wide >> 64) as u64;
      }
    }
  }
}

fn splitmix64(state: &mut u64) -> u64 {
  *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
  let mut z = *state;
  z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
  z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
  z ^ (z >> 31)
}

pub(crate) fn nanos(d: Duration) -> u64 {
  u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Evenly in `range`, to the nanosecond; its start when it is empty.
pub(crate) fn between(rng: &mut Xoshiro, range: Range<Duration>) -> Duration {
  let (lo, hi) = (nanos(range.start), nanos(range.end));
  if hi <= lo {
    return range.start;
  }
  Duration::from_nanos(lo + rng.below(hi - lo))
}

/// FNV-1a over little-endian words, the same on 32 and on 64 bits.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Digest(u64);

impl Digest {
  pub(crate) const fn new() -> Self {
    Self(0xcbf2_9ce4_8422_2325)
  }

  pub(crate) fn feed(&mut self, tag: u8, value: u64) {
    self.byte(tag);
    for b in value.to_le_bytes() {
      self.byte(b);
    }
  }

  pub(crate) fn bytes(&mut self, octets: &[u8]) {
    for &b in octets {
      self.byte(b);
    }
  }

  fn byte(&mut self, b: u8) {
    self.0 ^= u64::from(b);
    self.0 = self.0.wrapping_mul(0x0000_0100_0000_01B3);
  }

  pub(crate) const fn value(self) -> u64 {
    self.0
  }
}

/// The scenario's own dice: a source of chance of its own, so that one more question of the
/// program does not change what the scenario draws.
#[derive(Clone, Debug)]
pub struct Dice(Xoshiro);

impl Dice {
  /// Dice that begin at `seed`.
  pub fn from_seed(seed: u64) -> Self {
    Self(Xoshiro::new(seed))
  }

  /// The next number.
  pub fn next_u64(&mut self) -> u64 {
    self.0.next_u64()
  }

  /// Evenly in `0..n`; `0` when `n` is `0`.
  pub fn below(&mut self, n: u64) -> u64 {
    self.0.below(n)
  }

  /// Evenly in `range`, to the nanosecond; its start when it is empty.
  pub fn between(&mut self, range: Range<Duration>) -> Duration {
    between(&mut self.0, range)
  }

  /// `true` in `per_mille` of a thousand throws.
  pub fn chance(&mut self, per_mille: u16) -> bool {
    self.0.below(1000) < u64::from(per_mille)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn xoshiro256plusplus_reference() {
    // The reference implementation, from the state 1, 2, 3, 4.
    let mut rng = Xoshiro::from_state([1, 2, 3, 4]);
    assert_eq!(rng.next_u64(), 41_943_041);
    assert_eq!(rng.next_u64(), 58_720_359);
  }

  #[test]
  fn below_stays_below() {
    let mut rng = Xoshiro::new(7);
    for n in 1..200u64 {
      for _ in 0..50 {
        assert!(rng.below(n) < n);
      }
    }
    assert_eq!(rng.below(0), 0);
  }

  #[test]
  fn streams_differ() {
    let a = Xoshiro::stream(1, 0).next_u64();
    let b = Xoshiro::stream(1, 1).next_u64();
    let c = Xoshiro::stream(2, 0).next_u64();
    assert_ne!(a, b);
    assert_ne!(a, c);
  }

  #[test]
  fn between_is_inside() {
    let mut rng = Xoshiro::new(3);
    let range = Duration::from_micros(10)..Duration::from_millis(20);
    for _ in 0..1000 {
      let d = between(&mut rng, range.clone());
      assert!(range.contains(&d));
    }
    let empty = Duration::from_secs(1)..Duration::from_secs(1);
    assert_eq!(between(&mut rng, empty), Duration::from_secs(1));
  }
}
