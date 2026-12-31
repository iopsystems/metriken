//! Conversions between the nanosecond times a recording stores and the `f64`
//! seconds a query takes and returns.
//!
//! Every time a query returns goes through [`secs`], so two expressions that
//! report the same instant (`timestamp(x)` and `time()`, a sample time and a
//! grid time) give the same `f64`. Every query time goes through [`nanos`].

const NS_PER_S: u64 = 1_000_000_000;
const NS_PER_MS: u64 = 1_000_000;

/// The first time that `u64 as f64` can round: 2^53 ns, about 104 days after
/// the epoch.
const EXACT_NS: u64 = 1 << 53;

/// `ns` nanoseconds as seconds, rounded to the nearest `f64`.
///
/// For a millisecond time this equals Prometheus's `float64(ms) / 1000`, which
/// is also the nearest `f64`.
///
/// Below 2^53 ns, `ns as f64` is exact and the one division rounds once. At or
/// above it, `ns as f64` would round first, so the whole seconds (exact) and
/// the fraction are added. The fraction `r / 1e9` rounds with an error of at
/// most 2^-54 s. A fraction that is not exactly a rounding midpoint of the sum
/// is at least `2^(E-53) / 5^9` from one, where `2^E <= secs < 2^(E+1)`; for
/// `E >= 23` (every time the `else` branch sees) that is more than 2^-54, so
/// the rounded fraction and the exact one round the sum the same way.
/// The same sum below about 2^20 s (12 days) is not always the nearest: it is
/// wrong for 788 of the millisecond times between 1.1 s and 32 s.
pub(crate) fn secs(ns: u64) -> f64 {
    if ns < EXACT_NS {
        ns as f64 / 1e9
    } else {
        (ns / NS_PER_S) as f64 + (ns % NS_PER_S) as f64 / 1e9
    }
}

/// A query time in seconds as nanoseconds: the millisecond whose [`secs`] is
/// exactly `t`, if there is one, otherwise the nanosecond nearest `t`.
/// Negative and NaN times give 0, and times past `u64::MAX` ns saturate.
///
/// Prometheus parses a query time to the millisecond. `t * 1e9` would not
/// recover it: near 1.7e9 s an `f64` is spaced about 238 ns apart, so
/// `1700000000.001` parsed and scaled comes to 64 ns before the
/// millisecond, and a sample at that millisecond is not read. A time that is
/// not a millisecond becomes the nanosecond nearest `t`; near 1.7e9 s, where
/// an `f64` is spaced 2^-22 s apart, that is within 119 ns of the time `t`
/// was made from.
pub(crate) fn nanos(t: f64) -> u64 {
    if t.is_nan() || t <= 0.0 {
        return 0;
    }
    let ms = (t * 1e3).round();
    // `u64::MAX / NS_PER_MS` is below 2^53, so `ms` here is also exact.
    if ms <= (u64::MAX / NS_PER_MS) as f64 {
        let ns = ms as u64 * NS_PER_MS;
        if secs(ns) == t {
            return ns;
        }
    }
    let whole = t.trunc();
    // `t - whole` is exact.
    let frac_ns = ((t - whole) * 1e9).round() as u64;
    (whole as u64)
        .saturating_mul(NS_PER_S)
        .saturating_add(frac_ns)
}

/// A duration from a query (a range, a subquery's step) as nanoseconds,
/// `u64::MAX` when it does not fit: a range of 585 years or more reaches
/// back past time 0, as a longer one would, rather than wrapping to a short
/// one.
pub(crate) fn duration_nanos(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The nearest `f64` to `n / 1e9`, from an integer quotient with a sticky
    /// bit: `q` has at least 56 bits, so its low bit is below the rounding
    /// position and marks a nonzero remainder.
    fn nearest(n: u64) -> f64 {
        if n == 0 {
            return 0.0;
        }
        let mut k = 0;
        while (u128::from(n) << k) / u128::from(NS_PER_S) < 1 << 56 {
            k += 1;
        }
        let num = u128::from(n) << k;
        let mut q = num / u128::from(NS_PER_S);
        if num % u128::from(NS_PER_S) != 0 {
            q |= 1;
        }
        q as f64 * 2f64.powi(-k)
    }

    fn check_ms(lo: u64, hi: u64, every: usize) {
        for ms in (lo..hi).step_by(every) {
            assert_eq!(secs(ms * NS_PER_MS), ms as f64 / 1e3, "{ms} ms");
        }
    }

    #[test]
    fn secs_is_prometheus_for_milliseconds_near_one_second() {
        // Where `whole + frac / 1e9` is wrong for 788 values.
        check_ms(1_100, 32_000, 1);
    }

    #[test]
    fn secs_is_prometheus_for_milliseconds_near_the_current_epoch() {
        // Where `ns as f64 / 1e9` is wrong for about 27% of values.
        check_ms(1_700_000_000_000, 1_700_000_000_000 + 1_000_000, 1);
        check_ms(1_048_576_000, 4_000_000_000_000, 999_983);
    }

    #[test]
    fn secs_example() {
        let ns = 1_700_000_000_123 * NS_PER_MS;
        assert_ne!(ns as f64 / 1e9, 1700000000.123);
        assert_eq!(secs(ns), 1700000000.123);
    }

    #[test]
    fn secs_is_nearest_for_any_nanosecond() {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..200_000 {
            let r = next();
            let n = r >> (r % 48);
            assert_eq!(secs(n), nearest(n), "{n} ns");
        }
        for n in [0, 1, EXACT_NS - 1, EXACT_NS, EXACT_NS + 1, u64::MAX] {
            assert_eq!(secs(n), nearest(n), "{n} ns");
        }
    }

    #[test]
    fn nanos_inverts_secs_on_milliseconds() {
        for ms in (1_700_000_000_000..1_700_000_000_000 + 100_000).chain(1_000..40_000) {
            let ns = ms * NS_PER_MS;
            assert_eq!(nanos(secs(ns)), ns, "{ms} ms");
        }
        // The example where `(t * 1e9).round()` lands 64 ns early.
        assert_eq!(
            (1700000000.001f64 * 1e9).round() as u64,
            1_700_000_000_000_999_936
        );
        assert_eq!(nanos(1700000000.001), 1_700_000_000_001_000_000);
        // A step of 1.001 s truncated by `as u64` is 1 ns short.
        assert_eq!((1.001f64 * 1e9) as u64, 1_000_999_999);
        assert_eq!(nanos(1.001), 1_001_000_000);
    }

    #[test]
    fn nanos_keeps_nanoseconds_off_the_millisecond() {
        assert_eq!(nanos(1.000_000_5), 1_000_000_500);
        assert_eq!(nanos(0.25e-6), 250);
        // Within the 238 ns spacing of an `f64` near 1.7e9 s.
        let t = secs(1_700_000_000_000_000_500);
        assert!(nanos(t).abs_diff(1_700_000_000_000_000_500) <= 120);
        assert_eq!(nanos(-1.0), 0);
        assert_eq!(nanos(f64::NAN), 0);
        assert_eq!(nanos(1e30), u64::MAX);
    }

    #[test]
    fn nanos_saturates_past_u64_max_below_2_pow_53_ms() {
        // About 1.8447e10 s is `u64::MAX` ns; up to 9.007e12 s the time is
        // below 2^53 ms, where the millisecond path must not multiply.
        for t in [1.9e10, 1e11, 1e12, 9e12] {
            assert_eq!(nanos(t), u64::MAX, "{t} s");
        }
        assert_eq!(nanos(18_446_744_073.709), 18_446_744_073_709_000_000);
    }

    #[test]
    fn duration_nanos_saturates() {
        use std::time::Duration;
        assert_eq!(duration_nanos(Duration::from_secs(60)), 60 * NS_PER_S);
        assert_eq!(duration_nanos(Duration::from_nanos(u64::MAX)), u64::MAX);
        // 585 years of 365 days, which `as u64` wraps to about 21 days.
        let d = Duration::from_secs(585 * 365 * 86_400);
        assert_eq!(duration_nanos(d), u64::MAX);
        assert_eq!(duration_nanos(Duration::MAX), u64::MAX);
    }
}
