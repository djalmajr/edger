//! The five-field cron expressions of the manifest `cron[]` (EDG-100): the
//! grammar and the results of the `saffron` 0.1.0 crate, which this module
//! replaced, so that no installed app changes its schedule. That includes
//! what looks odd: see [`Field::mask`] and [`Cron::matches_today`].
//!
//! Grammar, with the values in the ranges of the [`Field`] constants:
//!
//! - every field: `*`, or a list of `a`, `a-b`, `a/step`, `a-b/step` and
//!   `*/step`; after the first item, a `*` that is not followed by `/` is the
//!   lowest value, also in `*-b`;
//! - months and days of the week also take the English names of three
//!   letters, in any case;
//! - day of the month: `L`, `L-n`, `LW`, `L-nW` and `nW`, alone;
//! - day of the week (1 is Sunday here; `cron.rs` maps the usual numbers):
//!   `L` (Saturday), `dL` and `d#n`, alone.
//!
//! A day has to match both day fields when one of them is `*`, and any of
//! them otherwise.
//!
//! The instants are seconds since the Unix epoch, in UTC, and the calendar
//! is computed here: the search goes past the year 9999, where the date
//! type of `jiff` ends.

/// The last year of the search, the same as before EDG-100.
const MAX_YEAR: i64 = 262_142;

/// The Gregorian calendar repeats, weekdays included, every 400 years: an
/// expression without a match in that time never has one.
const CALENDAR_CYCLE_YEARS: i64 = 400;

const DAYS_PER_CALENDAR_CYCLE: i64 = 146_097;
const MINUTES_PER_HOUR: u32 = 60;
const MINUTES_PER_DAY: i64 = 1440;
const SECONDS_PER_MINUTE: i64 = 60;

const SUNDAY: u32 = 0;
const MONDAY: u32 = 1;
const SATURDAY: u32 = 6;

/// The values that one field takes.
struct Field {
    min: u8,
    max: u8,
    /// The name of `min`, of `min + 1` and so on.
    names: &'static [&'static str],
}

const MINUTE: Field = Field {
    min: 0,
    max: 59,
    names: &[],
};
const HOUR: Field = Field {
    min: 0,
    max: 23,
    names: &[],
};
const DAY_OF_MONTH: Field = Field {
    min: 1,
    max: 31,
    names: &[],
};
const MONTH: Field = Field {
    min: 1,
    max: 12,
    names: &[
        "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
    ],
};
const DAY_OF_WEEK: Field = Field {
    min: 1,
    max: 7,
    names: &["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"],
};

impl Field {
    /// A number or a name, as the distance from `min`.
    fn value(&self, text: &str) -> Option<u8> {
        if let Some(value) = number(text, self.min, self.max) {
            return Some(value - self.min);
        }
        self.names
            .iter()
            .position(|name| name.eq_ignore_ascii_case(text))
            .and_then(|index| u8::try_from(index).ok())
    }

    /// `*` or a list, with one bit for each value, `min` in bit 0.
    fn parse(&self, text: &str) -> Option<u64> {
        if text == "*" {
            return Some(self.mask(0, self.max - self.min, 1));
        }
        text.split(',')
            .enumerate()
            .try_fold(0, |mask, (index, item)| {
                Some(mask | self.item(item, index == 0)?)
            })
    }

    fn item(&self, item: &str, first: bool) -> Option<u64> {
        let last = self.max - self.min;
        let (values, step) = match item.split_once('/') {
            Some((values, step)) => (values, Some(number(step, 1, last)?)),
            None => (item, None),
        };
        // Only `*/step` can open a list with a `*`.
        let star = |opens_with_step: bool| (!first || opens_with_step).then_some(0);
        let (start, end) = match values.split_once('-') {
            Some(("*", end)) => (star(false)?, self.value(end)?),
            Some((start, end)) => (self.value(start)?, self.value(end)?),
            None => {
                let start = match values {
                    "*" => star(step.is_some())?,
                    value => self.value(value)?,
                };
                (start, if step.is_some() { last } else { start })
            }
        };
        Some(self.mask(start, end, step.unwrap_or(1)))
    }

    /// The bits of a range. One that ends before it starts goes round the
    /// end of the field, with two oddities of `saffron`, kept. With a step
    /// of 1 it ALSO has the value before its start (`FRI-SUN` has Thursday).
    /// With another step, and in a field that starts at 1, the count takes
    /// one value more after the last one and skips the first one: `10-3/2`
    /// is October, December and then February, but `11-3/2` is November and
    /// March, with a "month 13" between them that matches nothing.
    fn mask(&self, start: u8, end: u8, step: u8) -> u64 {
        let last = self.max - self.min;
        let bits = |values: &mut dyn Iterator<Item = u8>| {
            values
                .step_by(usize::from(step))
                .filter(|value| *value <= last)
                .fold(0, |mask, value| mask | 1 << value)
        };
        if start <= end {
            bits(&mut (start..=end))
        } else if step == 1 {
            bits(&mut (start - 1..=last).chain(0..=end))
        } else {
            bits(&mut (start..=self.max).chain(self.min..=end))
        }
    }
}

/// Decimal digits only: no sign and no space.
fn number(text: &str, min: u8, max: u8) -> Option<u8> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse()
        .ok()
        .filter(|value| (min..=max).contains(value))
}

/// The days are counted from 0.
#[derive(Clone, Debug)]
enum DaysOfMonth {
    Any,
    Set(u64),
    /// `L` and `L-n`.
    Last {
        offset: u32,
    },
    /// `LW` and `L-nW`.
    LastWeekday {
        offset: u32,
    },
    /// `nW`.
    ClosestWeekday(u32),
}

impl DaysOfMonth {
    fn parse(text: &str) -> Option<Self> {
        if text == "*" {
            return Some(Self::Any);
        }
        if let Some(last) = text.strip_prefix('L') {
            let (offset, weekday) = match last.strip_suffix('W') {
                Some(offset) => (offset, true),
                None => (last, false),
            };
            let offset = match offset {
                "" => 0,
                offset => u32::from(number(offset.strip_prefix('-')?, 1, 30)?),
            };
            return Some(if weekday {
                Self::LastWeekday { offset }
            } else {
                Self::Last { offset }
            });
        }
        if let Some(day) = text.strip_suffix('W') {
            return Some(Self::ClosestWeekday(u32::from(DAY_OF_MONTH.value(day)?)));
        }
        DAY_OF_MONTH.parse(text).map(Self::Set)
    }

    fn matches(&self, month: &Month, day: u32) -> bool {
        match *self {
            Self::Any => true,
            Self::Set(days) => days & (1 << day) != 0,
            Self::Last { offset } => day + offset == month.last_day(),
            Self::LastWeekday { offset } => month
                .last_day()
                .checked_sub(offset)
                .is_some_and(|target| month.closest_weekday(target) == day),
            Self::ClosestWeekday(target) => month.closest_weekday(target) == day,
        }
    }
}

/// The weekdays are counted from Sunday, 0.
#[derive(Clone, Debug)]
enum DaysOfWeek {
    Any,
    Set(u64),
    /// `dL`: the last one of the month.
    Last(u32),
    /// `d#n`, with `n` counted from 0.
    Nth(u32, u32),
}

impl DaysOfWeek {
    fn parse(text: &str) -> Option<Self> {
        if text == "*" {
            return Some(Self::Any);
        }
        if text == "L" {
            return Some(Self::Set(1 << SATURDAY));
        }
        if let Some(day) = text.strip_suffix('L') {
            return Some(Self::Last(u32::from(DAY_OF_WEEK.value(day)?)));
        }
        if let Some((day, nth)) = text.split_once('#') {
            return Some(Self::Nth(
                u32::from(DAY_OF_WEEK.value(day)?),
                u32::from(number(nth, 1, 5)? - 1),
            ));
        }
        DAY_OF_WEEK.parse(text).map(Self::Set)
    }

    fn matches(&self, month: &Month, day: u32) -> bool {
        let weekday = month.weekday(day);
        match *self {
            Self::Any => true,
            Self::Set(days) => days & (1 << weekday) != 0,
            Self::Last(expected) => weekday == expected && day + 7 > month.last_day(),
            Self::Nth(expected, nth) => weekday == expected && day / 7 == nth,
        }
    }
}

/// One month of the calendar. Months and days are counted from 0.
struct Month {
    year: i64,
    month: u32,
    days: u32,
    /// The weekday of the first day.
    first_weekday: u32,
}

impl Month {
    fn new(year: i64, month: u32) -> Self {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = match month {
            1 if leap => 29,
            1 => 28,
            3 | 5 | 8 | 10 => 30,
            _ => 31,
        };
        // 1970-01-01 was a Thursday.
        let first_weekday = (days_from_epoch(year, month, 0) + 4).rem_euclid(7) as u32;
        Self {
            year,
            month,
            days,
            first_weekday,
        }
    }

    fn next(&self) -> Self {
        if self.month == 11 {
            Self::new(self.year + 1, 0)
        } else {
            Self::new(self.year, self.month + 1)
        }
    }

    fn last_day(&self) -> u32 {
        self.days - 1
    }

    fn weekday(&self, day: u32) -> u32 {
        (self.first_weekday + day) % 7
    }

    /// The day from Monday to Friday that is the closest to `day` without
    /// leaving the month. `day` can be past the end of the month (`31W` in
    /// June), and so can the result, which then is no day at all.
    fn closest_weekday(&self, day: u32) -> u32 {
        match self.weekday(day) {
            SATURDAY if day == 0 => 2,
            SATURDAY => day - 1,
            SUNDAY if day == self.last_day() => day - 2,
            SUNDAY => day + 1,
            _ => day,
        }
    }
}

/// Days from 1970-01-01, with the years counted from March so that the leap
/// day is the last one.
fn days_from_epoch(year: i64, month: u32, day: u32) -> i64 {
    let year = if month < 2 { year - 1 } else { year };
    let month_from_march = i64::from((month + 10) % 12);
    let cycle = year.div_euclid(CALENDAR_CYCLE_YEARS);
    let year_of_cycle = year.rem_euclid(CALENDAR_CYCLE_YEARS);
    let day_of_year = (153 * month_from_march + 2) / 5 + i64::from(day);
    let day_of_cycle = year_of_cycle * 365 + year_of_cycle / 4 - year_of_cycle / 100 + day_of_year;
    // 719,468 days from 0000-03-01 to 1970-01-01.
    cycle * DAYS_PER_CALENDAR_CYCLE + day_of_cycle - 719_468
}

/// The inverse of [`days_from_epoch`]: the month and the day in it.
fn month_of_day(days: i64) -> (Month, u32) {
    let days = days + 719_468;
    let cycle = days.div_euclid(DAYS_PER_CALENDAR_CYCLE);
    let day_of_cycle = days.rem_euclid(DAYS_PER_CALENDAR_CYCLE);
    let year_of_cycle =
        (day_of_cycle - day_of_cycle / 1460 + day_of_cycle / 36_524 - day_of_cycle / 146_096) / 365;
    let day_of_year =
        day_of_cycle - (365 * year_of_cycle + year_of_cycle / 4 - year_of_cycle / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_from_march + 2) / 5) as u32;
    let month = ((month_from_march + 2) % 12) as u32;
    let year = cycle * CALENDAR_CYCLE_YEARS + year_of_cycle + i64::from(month < 2);
    (Month::new(year, month), day)
}

/// A parsed expression.
#[derive(Clone, Debug)]
pub(crate) struct Cron {
    minutes: u64,
    hours: u64,
    days_of_month: DaysOfMonth,
    months: u64,
    days_of_week: DaysOfWeek,
}

impl Cron {
    /// `None` for what is not in the grammar. An expression that is, but
    /// that never has a match (`0 0 31 2 *`), is found by
    /// [`Cron::next_after`].
    pub(crate) fn parse(expression: &str) -> Option<Self> {
        let blank = [' ', '\t'];
        if expression.starts_with(blank) || expression.ends_with(blank) {
            return None;
        }
        let mut fields = expression.split(blank).filter(|field| !field.is_empty());
        let cron = Self {
            minutes: MINUTE.parse(fields.next()?)?,
            hours: HOUR.parse(fields.next()?)?,
            days_of_month: DaysOfMonth::parse(fields.next()?)?,
            months: MONTH.parse(fields.next()?)?,
            days_of_week: DaysOfWeek::parse(fields.next()?)?,
        };
        fields.next().is_none().then_some(cron)
    }

    /// The first matching minute after the minute of `now`, both in seconds
    /// since the Unix epoch. The search has an end, so an expression without
    /// a match costs at most one calendar cycle.
    pub(crate) fn next_after(&self, now: i64) -> Option<i64> {
        let minute = now.div_euclid(SECONDS_PER_MINUTE);
        let today = minute.div_euclid(MINUTES_PER_DAY);
        let (mut month, day) = month_of_day(today);

        if self.matches_today(&month, day) {
            let next_minute = minute.rem_euclid(MINUTES_PER_DAY) as u32 + 1;
            if let Some(time) = self.next_time(next_minute) {
                return Some(instant(today, time));
            }
        }

        let last_year = MAX_YEAR.min(month.year + CALENDAR_CYCLE_YEARS + 1);
        let mut first_day = day + 1;
        while month.year <= last_year {
            if let Some(day) = (first_day..month.days).find(|day| self.matches_day(&month, *day)) {
                let days = days_from_epoch(month.year, month.month, day);
                return Some(instant(days, self.next_time(0)?));
            }
            month = month.next();
            first_day = 0;
        }
        None
    }

    fn matches_day(&self, month: &Month, day: u32) -> bool {
        if self.months & (1 << month.month) == 0 {
            return false;
        }
        let of_month = self.days_of_month.matches(month, day);
        let of_week = self.days_of_week.matches(month, day);
        match (&self.days_of_month, &self.days_of_week) {
            (DaysOfMonth::Any, _) | (_, DaysOfWeek::Any) => of_month && of_week,
            _ => of_month || of_week,
        }
    }

    /// [`Cron::matches_day`] for the day of `now`. `saffron` had another
    /// rule there, with one difference, kept: a Monday also matches `L-nW`
    /// when the day `L-n` is the Saturday or the Sunday before it, even
    /// where the closest weekday is the Friday or `L-n` is not in the month.
    /// It does not when no month of the expression ever has the day `L-n`:
    /// without days of the week, that expression never has a match.
    fn matches_today(&self, month: &Month, day: u32) -> bool {
        if self.matches_day(month, day) {
            return true;
        }
        match self.days_of_month {
            DaysOfMonth::LastWeekday { offset } if offset > 0 => {
                self.months & (1 << month.month) != 0
                    && (offset < self.longest_month()
                        || !matches!(self.days_of_week, DaysOfWeek::Any))
                    && month.weekday(day) == MONDAY
                    && (1..=2).any(|after| day + offset == month.last_day() + after)
            }
            _ => false,
        }
    }

    /// The days of the longest month of the expression, in a leap year.
    fn longest_month(&self) -> u32 {
        (0..12)
            .filter(|month| self.months & (1 << month) != 0)
            .map(|month| Month::new(2000, month).days)
            .max()
            .unwrap_or(0)
    }

    /// The first matching minute of a day, from the given one on.
    fn next_time(&self, from: u32) -> Option<u32> {
        (from..MINUTES_PER_DAY as u32).find(|time| {
            self.hours & (1 << (time / MINUTES_PER_HOUR)) != 0
                && self.minutes & (1 << (time % MINUTES_PER_HOUR)) != 0
        })
    }
}

fn instant(days: i64, minute: u32) -> i64 {
    (days * MINUTES_PER_DAY + i64::from(minute)) * SECONDS_PER_MINUTE
}
