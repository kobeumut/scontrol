//! Pricing and metering rules of the reseller model, as pure functions.
//!
//! Money never touches a float. A price is `micros` (millionths of one
//! currency unit) per resource unit per hour; an hour's charge is kept in
//! micros; a statement adds its hourly charges in micros and rounds **once**
//! to minor units (cents), half up, so a month of tiny hourly amounts is
//! not lost to per-line rounding. Fees and credits are minor units already.
//!
//! One resource unit is [`crate::resources::RESOURCE_UNIT_MB`] of memory
//! plus a CPU share set by the administrator.

use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Utc};

/// Micros in one currency unit.
pub const MICROS_PER_CURRENCY_UNIT: i64 = 1_000_000;
/// Highest price accepted per unit-hour: 1000 currency units.
pub const MAX_UNIT_PRICE_MICROS: i64 = 1_000 * MICROS_PER_CURRENCY_UNIT;
/// Highest fee, credit or credit limit accepted, in minor units.
pub const MAX_AMOUNT_MINOR: i64 = 1_000_000_000_000;
/// Hours used to show a monthly estimate next to an hourly price.
pub const HOURS_PER_MONTH_ESTIMATE: i64 = 730;
const SECONDS_PER_HOUR: i64 = 3600;

/// `numerator / denominator`, rounded half up (half away from zero for a
/// negative numerator). `denominator` must be positive.
fn div_round_half_up(numerator: i128, denominator: i128) -> i128 {
    debug_assert!(denominator > 0);
    let magnitude = (numerator.abs() * 2 + denominator) / (denominator * 2);
    if numerator < 0 {
        -magnitude
    } else {
        magnitude
    }
}

/// Charge in micros for `unit_seconds` (units × seconds held) at
/// `price_micros` per unit-hour, rounded half up to a whole micro.
pub fn charge_micros(unit_seconds: i64, price_micros: i64) -> i64 {
    if unit_seconds <= 0 || price_micros <= 0 {
        return 0;
    }
    let exact = i128::from(unit_seconds) * i128::from(price_micros);
    i64::try_from(div_round_half_up(exact, i128::from(SECONDS_PER_HOUR))).unwrap_or(i64::MAX)
}

/// Micros in one minor unit for a currency with `minor_decimals` decimals
/// (2 for USD/EUR/TRY, 0 for JPY).
pub fn micros_per_minor(minor_decimals: u32) -> i64 {
    10_i64.pow(6_u32.saturating_sub(minor_decimals.min(6)))
}

/// A sum of micros as minor units, rounded half up.
pub fn micros_to_minor(micros: i128, minor_decimals: u32) -> i64 {
    let minor = div_round_half_up(micros, i128::from(micros_per_minor(minor_decimals)));
    i64::try_from(minor).unwrap_or(if minor < 0 { i64::MIN } else { i64::MAX })
}

/// Seconds of `[started_at, ended_at)` (open-ended when `None`) that fall in
/// the hour starting at `hour`.
pub fn overlap_seconds(
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    hour: DateTime<Utc>,
) -> i64 {
    let hour_end = hour + Duration::seconds(SECONDS_PER_HOUR);
    let from = started_at.max(hour);
    let to = ended_at.map_or(hour_end, |end| end.min(hour_end));
    // Whole seconds: both ends are floored from the same origin, so the
    // pieces of one interval across consecutive hours add up to its length.
    (to.timestamp() - from.timestamp()).max(0)
}

/// The start of the hour `instant` is in.
pub fn hour_floor(instant: DateTime<Utc>) -> DateTime<Utc> {
    let seconds = instant.timestamp().div_euclid(SECONDS_PER_HOUR) * SECONDS_PER_HOUR;
    Utc.timestamp_opt(seconds, 0).single().unwrap_or(instant)
}

/// A calendar month in UTC. Usage belongs to the month its hour starts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Month {
    pub year: i32,
    pub month: u32,
}

impl Month {
    pub fn of(instant: DateTime<Utc>) -> Self {
        Self {
            year: instant.year(),
            month: instant.month(),
        }
    }

    /// Parses `YYYY-MM`.
    pub fn parse(text: &str) -> Option<Self> {
        let (year, month) = text.split_once('-')?;
        if year.len() != 4 || month.len() != 2 {
            return None;
        }
        let month = Self {
            year: year.parse().ok()?,
            month: month.parse().ok()?,
        };
        ((2000..=9999).contains(&month.year) && (1..=12).contains(&month.month)).then_some(month)
    }

    pub fn first_day(self) -> NaiveDate {
        NaiveDate::from_ymd_opt(self.year, self.month, 1).unwrap_or_default()
    }

    /// First instant of the month.
    pub fn start(self) -> DateTime<Utc> {
        Utc.from_utc_datetime(&self.first_day().and_hms_opt(0, 0, 0).unwrap_or_default())
    }

    pub fn next(self) -> Self {
        if self.month == 12 {
            Self {
                year: self.year + 1,
                month: 1,
            }
        } else {
            Self {
                year: self.year,
                month: self.month + 1,
            }
        }
    }

    /// First instant after the month.
    pub fn end(self) -> DateTime<Utc> {
        self.next().start()
    }
}

impl std::fmt::Display for Month {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}", self.year, self.month)
    }
}

/// CPU limit, in thousandths of a CPU, that goes with `units` units: the
/// per-unit share within the range a container limit accepts. Migration
/// 0026's trigger applies the same rule.
pub fn cpu_millis_for_units(units: u32, cpu_millis_per_unit: u32) -> u32 {
    units.saturating_mul(cpu_millis_per_unit).clamp(100, 64_000)
}

/// What an account owes: its usage (micros, rounded once) plus fixed fees,
/// minus recorded credits, in minor units. Negative means credit is left.
pub fn outstanding_minor(
    usage_micros: i128,
    fees_minor: i64,
    credits_minor: i64,
    minor_decimals: u32,
) -> i64 {
    micros_to_minor(usage_micros, minor_decimals)
        .saturating_add(fees_minor)
        .saturating_sub(credits_minor)
}

/// Whether new reservations are refused: only with a credit limit, and only
/// once the account owes more than it.
pub fn over_credit_limit(outstanding_minor: i64, credit_limit_minor: Option<i64>) -> bool {
    credit_limit_minor.is_some_and(|limit| outstanding_minor > limit)
}

/// Names of pools and plans: 1–60 characters, no control characters.
pub fn is_valid_label(name: &str) -> bool {
    let name = name.trim();
    (1..=60).contains(&name.chars().count()) && !name.chars().any(char::is_control)
}

pub fn validate_price_micros(price: i64) -> Result<(), String> {
    if (0..=MAX_UNIT_PRICE_MICROS).contains(&price) {
        Ok(())
    } else {
        Err(format!(
            "a unit price is 0..={MAX_UNIT_PRICE_MICROS} micros per unit-hour"
        ))
    }
}

pub fn validate_amount_minor(amount: i64) -> Result<(), String> {
    if (0..=MAX_AMOUNT_MINOR).contains(&amount) {
        Ok(())
    } else {
        Err(format!("an amount is 0..={MAX_AMOUNT_MINOR} minor units"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn an_hour_of_one_unit_costs_the_price() {
        assert_eq!(charge_micros(3600, 2_500), 2_500);
        assert_eq!(charge_micros(4 * 3600, 2_500), 10_000);
        assert_eq!(charge_micros(0, 2_500), 0);
        assert_eq!(charge_micros(3600, 0), 0);
        assert_eq!(charge_micros(-5, 2_500), 0);
    }

    #[test]
    fn partial_hours_round_half_up_to_a_micro() {
        // 1 second at 1 micro/hour = 1/3600 micro -> 0; 1800 s = 0.5 -> 1.
        assert_eq!(charge_micros(1, 1), 0);
        assert_eq!(charge_micros(1799, 1), 0);
        assert_eq!(charge_micros(1800, 1), 1);
        // 10 units for 90 s at 7 micros: 6300/3600 = 1.75 -> 2.
        assert_eq!(charge_micros(900, 7), 2);
        // No overflow at the largest values a row can hold.
        assert_eq!(
            charge_micros(512 * 3600, MAX_UNIT_PRICE_MICROS),
            512 * MAX_UNIT_PRICE_MICROS
        );
    }

    #[test]
    fn statements_round_once_not_per_line() {
        // 744 hours at 0.004 cents each: every line rounds to 0 cents, the
        // month is 2.976 cents -> 3.
        let line = charge_micros(3600, 40);
        assert_eq!(micros_to_minor(i128::from(line), 2), 0);
        assert_eq!(micros_to_minor(i128::from(line) * 744, 2), 3);
    }

    #[test]
    fn minor_rounding_is_half_up_for_every_currency_shape() {
        assert_eq!(micros_to_minor(4_999, 2), 0);
        assert_eq!(micros_to_minor(5_000, 2), 1);
        assert_eq!(micros_to_minor(14_999, 2), 1);
        assert_eq!(micros_to_minor(15_000, 2), 2);
        // No decimals (JPY): 1 minor unit = 1 currency unit.
        assert_eq!(micros_to_minor(499_999, 0), 0);
        assert_eq!(micros_to_minor(500_000, 0), 1);
        // Three decimals (KWD).
        assert_eq!(micros_to_minor(1_500, 3), 2);
        assert_eq!(micros_to_minor(0, 2), 0);
        // Negative sums (a refund) mirror the positive case.
        assert_eq!(micros_to_minor(-4_999, 2), 0);
        assert_eq!(micros_to_minor(-15_001, 2), -2);
        assert_eq!(micros_to_minor(-10_000, 2), -1);
    }

    #[test]
    fn an_interval_is_split_at_hour_boundaries_without_loss() {
        let start = at("2026-01-31T22:40:10Z");
        let end = at("2026-02-01T01:10:30Z");
        let hours = [
            at("2026-01-31T21:00:00Z"),
            at("2026-01-31T22:00:00Z"),
            at("2026-01-31T23:00:00Z"),
            at("2026-02-01T00:00:00Z"),
            at("2026-02-01T01:00:00Z"),
            at("2026-02-01T02:00:00Z"),
        ];
        let parts: Vec<i64> = hours
            .iter()
            .map(|hour| overlap_seconds(start, Some(end), *hour))
            .collect();
        assert_eq!(parts, vec![0, 1190, 3600, 3600, 630, 0]);
        assert_eq!(parts.iter().sum::<i64>(), (end - start).num_seconds());
        // Still open: the whole rest of each hour.
        assert_eq!(overlap_seconds(start, None, hours[1]), 1190);
        assert_eq!(overlap_seconds(start, None, hours[5]), 3600);
    }

    #[test]
    fn usage_belongs_to_the_month_its_hour_starts_in() {
        let january = Month::parse("2026-01").unwrap();
        assert_eq!(january.start(), at("2026-01-01T00:00:00Z"));
        assert_eq!(january.end(), at("2026-02-01T00:00:00Z"));
        // The last hour of January and the first of February.
        let last = hour_floor(at("2026-01-31T23:59:59Z"));
        let first = hour_floor(at("2026-02-01T00:00:00Z"));
        assert!(last >= january.start() && last < january.end());
        assert!(first >= january.end());
        assert_eq!(Month::of(last), january);
        assert_eq!(Month::of(first), january.next());
        // December rolls into the next year; February knows leap years.
        let december = Month::parse("2027-12").unwrap();
        assert_eq!(december.end(), at("2028-01-01T00:00:00Z"));
        let leap = Month::parse("2028-02").unwrap();
        assert_eq!((leap.end() - leap.start()).num_days(), 29);
        assert_eq!(january.to_string(), "2026-01");
    }

    #[test]
    fn month_text_is_strict() {
        for bad in [
            "2026-1", "26-01", "2026-13", "2026-00", "2026/01", "", "1999-12",
        ] {
            assert!(Month::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn hours_floor_to_the_hour() {
        assert_eq!(
            hour_floor(at("2026-03-05T10:59:59Z")),
            at("2026-03-05T10:00:00Z")
        );
        assert_eq!(
            hour_floor(at("2026-03-05T10:00:00Z")),
            at("2026-03-05T10:00:00Z")
        );
    }

    #[test]
    fn cpu_follows_units_within_the_limit_range() {
        assert_eq!(cpu_millis_for_units(1, 100), 100);
        assert_eq!(cpu_millis_for_units(4, 250), 1000);
        assert_eq!(cpu_millis_for_units(1, 10), 100);
        assert_eq!(cpu_millis_for_units(512, 4000), 64_000);
    }

    #[test]
    fn credit_limit_blocks_only_when_exceeded() {
        // 12.345 currency units of usage + 5.00 fee - 10.00 credit = 7.35.
        let owed = outstanding_minor(12_345_000, 500, 1000, 2);
        assert_eq!(owed, 735);
        assert!(!over_credit_limit(owed, None));
        assert!(!over_credit_limit(owed, Some(735)));
        assert!(over_credit_limit(owed, Some(734)));
        assert!(!over_credit_limit(-50, Some(0)));
        assert!(over_credit_limit(1, Some(0)));
    }

    #[test]
    fn inputs_are_bounded() {
        assert!(validate_price_micros(0).is_ok());
        assert!(validate_price_micros(MAX_UNIT_PRICE_MICROS).is_ok());
        assert!(validate_price_micros(-1).is_err());
        assert!(validate_price_micros(MAX_UNIT_PRICE_MICROS + 1).is_err());
        assert!(validate_amount_minor(-1).is_err());
        assert!(is_valid_label("EU West"));
        assert!(!is_valid_label("  "));
        assert!(!is_valid_label("a\nb"));
        assert!(!is_valid_label(&"x".repeat(61)));
    }
}
