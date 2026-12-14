//! A run of instants: one fixed-width array, and the unit is a type parameter.
//!
//! The shape is deliberately unglamorous. An entity's history ("when was this opened,
//! when was it finished") is tens to hundreds of instants, written whole and read whole,
//! so there is nothing to win from compressing it: a delta stream would need a summary
//! head to answer "how many" and "the last one" without walking, an invariant tying the
//! deltas to that head, and a varint reader with its overlong-form checks. Eight bytes
//! an instant buys `count`, `first`, `last` and `nth` as arithmetic, and leaves exactly
//! one thing to validate on the way in (`len % 8 == 0`).
//!
//! The unit is a type parameter because it is a *meaning*, not a width: a page's opens
//! want seconds or milliseconds, a machine-facing log wants microseconds. All three are
//! the same eight bytes; only the interpretation differs. Putting the unit in the type
//! keeps both ends of the encode/decode agreeing without spending a tag byte, and
//! `Precision` gives the runtime form for a format that has to store one (a file header
//! cannot have a type parameter).
//!
//! What this is NOT: the append-only log's time codec (`okm-series`), which delta-codes
//! because its records are variable-length, compressed and scanned by block. Same word
//! ("time"), different job — a row-level array is not a stream.

use core::marker::PhantomData;

/// The unit an instant is counted in. Four markers cover the range a store needs:
/// seconds for reading history, milliseconds for the wall clock, microseconds and
/// nanoseconds for measurements. `PER_SECOND` is the only number in the vocabulary —
/// every conversion and every `Precision` reads it from here.
pub trait Unit: Copy + 'static {
    const PER_SECOND: u64;
    const PRECISION: Precision;
}

/// Seconds since the epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Second;
/// Milliseconds since the epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Millis;
/// Microseconds since the epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Micros;
/// Nanoseconds since the epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nanos;

impl Unit for Second {
    const PER_SECOND: u64 = 1;
    const PRECISION: Precision = Precision::S;
}
impl Unit for Millis {
    const PER_SECOND: u64 = 1_000;
    const PRECISION: Precision = Precision::Ms;
}
impl Unit for Micros {
    const PER_SECOND: u64 = 1_000_000;
    const PRECISION: Precision = Precision::Us;
}
impl Unit for Nanos {
    const PER_SECOND: u64 = 1_000_000_000;
    const PRECISION: Precision = Precision::Ns;
}

/// The runtime form of a [`Unit`]: what a file header can store, and what a reader
/// arriving with nothing but bytes needs in order to interpret them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Precision {
    S,
    Ms,
    Us,
    Ns,
}

impl Precision {
    /// How many instants of this precision make a second — `1, 1e3, 1e6, 1e9`.
    pub fn per_second(self) -> u64 {
        match self {
            Precision::S => Second::PER_SECOND,
            Precision::Ms => Millis::PER_SECOND,
            Precision::Us => Micros::PER_SECOND,
            Precision::Ns => Nanos::PER_SECOND,
        }
    }

    pub fn code(self) -> u8 {
        match self {
            Precision::S => 0,
            Precision::Ms => 1,
            Precision::Us => 2,
            Precision::Ns => 3,
        }
    }

    /// `None` for a code this build does not know: a reader that guessed would
    /// interpret every instant a thousandfold wrong, silently.
    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Precision::S,
            1 => Precision::Ms,
            2 => Precision::Us,
            3 => Precision::Ns,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Precision::S => "s",
            Precision::Ms => "ms",
            Precision::Us => "us",
            Precision::Ns => "ns",
        }
    }
}

/// A non-decreasing run of instants in unit `U`.
///
/// Order is part of the contract, not a convention: `push` refuses an instant older
/// than the last one, and `decode` refuses bytes that are not non-decreasing. A clock
/// that steps backwards loses the write (the caller decides what that means) instead of
/// leaving a series whose "last" is a lie.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Times<U: Unit> {
    instants: Vec<u64>,
    unit: PhantomData<U>,
}

impl<U: Unit> Default for Times<U> {
    fn default() -> Self {
        Self::new()
    }
}

impl<U: Unit> Times<U> {
    pub fn new() -> Self {
        Self {
            instants: Vec::new(),
            unit: PhantomData,
        }
    }

    /// A run that starts at `first`.
    pub fn at(first: u64) -> Self {
        Self {
            instants: vec![first],
            unit: PhantomData,
        }
    }

    /// Append `instant`. `false` means it was older than the last one and nothing was
    /// written — the caller sees the refusal, the series stays ordered.
    pub fn push(&mut self, instant: u64) -> bool {
        if self.instants.last().is_some_and(|&last| instant < last) {
            return false;
        }
        self.instants.push(instant);
        true
    }

    pub fn count(&self) -> usize {
        self.instants.len()
    }

    pub fn is_empty(&self) -> bool {
        self.instants.is_empty()
    }

    pub fn first(&self) -> Option<u64> {
        self.instants.first().copied()
    }

    pub fn last(&self) -> Option<u64> {
        self.instants.last().copied()
    }

    /// The `nth` instant — an index, not a walk: the array is fixed width.
    pub fn get(&self, nth: usize) -> Option<u64> {
        self.instants.get(nth).copied()
    }

    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.instants.iter().copied()
    }

    pub fn as_slice(&self) -> &[u64] {
        &self.instants
    }

    pub fn unit(&self) -> Precision {
        U::PRECISION
    }

    /// The same instants in milliseconds.
    pub fn to_millis(&self) -> Vec<u64> {
        let per = U::PER_SECOND;
        self.instants
            .iter()
            .map(|&v| {
                if per >= 1_000 {
                    v / (per / 1_000)
                } else {
                    v * (1_000 / per)
                }
            })
            .collect()
    }

    /// Big-endian, eight bytes an instant, nothing before or after. An empty run is zero
    /// bytes, which is also what an absent field decodes to.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.instants.len() * 8);
        for instant in &self.instants {
            out.extend_from_slice(&instant.to_be_bytes());
        }
        out
    }

    /// `None` when the bytes are not a whole number of instants or are out of order —
    /// both are the writer's bug, and a reader that repaired either would hide it.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if !bytes.len().is_multiple_of(8) {
            return None;
        }
        let mut out = Vec::with_capacity(bytes.len() / 8);
        let mut previous: Option<u64> = None;
        for chunk in bytes.as_chunks::<8>().0 {
            let instant = u64::from_be_bytes(*chunk);
            if previous.is_some_and(|prev| instant < prev) {
                return None;
            }
            previous = Some(instant);
            out.push(instant);
        }
        Some(Self {
            instants: out,
            unit: PhantomData,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_is_the_array_itself() {
        let mut times = Times::<Millis>::new();
        assert!(times.is_empty());
        assert!(times.push(1_700_000_000_000));
        assert!(times.push(1_700_000_000_001));
        let bytes = times.encode();
        assert_eq!(bytes.len(), 16, "eight bytes an instant, no head");
        let back = Times::<Millis>::decode(&bytes).expect("whole instants");
        assert_eq!(back.count(), 2);
        assert_eq!(back.first(), Some(1_700_000_000_000));
        assert_eq!(back.last(), Some(1_700_000_000_001));
        assert_eq!(back.get(0), Some(1_700_000_000_000));
        assert_eq!(back.get(2), None);
        assert_eq!(back, times);
    }

    #[test]
    fn an_empty_run_is_zero_bytes() {
        let times = Times::<Second>::new();
        assert!(times.encode().is_empty());
        assert_eq!(Times::<Second>::decode(&[]).map(|t| t.count()), Some(0));
    }

    #[test]
    fn push_refuses_a_backwards_clock_and_writes_nothing() {
        let mut times = Times::<Second>::at(100);
        assert!(!times.push(99), "older than the last instant");
        assert_eq!(times.count(), 1);
        assert!(
            times.push(100),
            "equal is allowed: two instants may share one tick"
        );
        assert_eq!(times.count(), 2);
    }

    #[test]
    fn decode_refuses_half_an_instant_and_a_decreasing_run() {
        let mut bytes = Times::<Millis>::at(5).encode();
        bytes.truncate(7);
        assert!(Times::<Millis>::decode(&bytes).is_none(), "torn tail");

        let mut out_of_order = Vec::new();
        out_of_order.extend_from_slice(&10u64.to_be_bytes());
        out_of_order.extend_from_slice(&9u64.to_be_bytes());
        assert!(Times::<Millis>::decode(&out_of_order).is_none());
    }

    #[test]
    fn the_unit_is_the_type_and_the_numbers_agree() {
        assert_eq!(Millis::PER_SECOND, 1_000);
        assert_eq!(Precision::Ms.per_second(), Millis::PER_SECOND);
        assert_eq!(Precision::Ms.code(), 1);
        assert_eq!(Precision::from_code(1), Some(Precision::Ms));
        assert_eq!(Precision::from_code(4), None);
        assert_eq!(Times::<Micros>::new().unit(), Precision::Us);
        assert_eq!(Times::<Second>::at(3).to_millis(), vec![3_000]);
        assert_eq!(Times::<Micros>::at(3_000).to_millis(), vec![3]);
    }
}
