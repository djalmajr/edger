//! The cron expressions that workerd runs (EDG-153): five fields in UTC, in the
//! dialect of Cloudflare, where the weekdays go from 1 (Sunday) to 7. workerd
//! only writes a line in its log about one that it cannot read and serves the
//! app without any schedule, so EdgeR refuses it first.

struct Field {
    name: &'static str,
    min: u32,
    max: u32,
    names: &'static [&'static str],
}

const MINUTE: Field = Field {
    name: "minute",
    min: 0,
    max: 59,
    names: &[],
};
const HOUR: Field = Field {
    name: "hour",
    min: 0,
    max: 23,
    names: &[],
};
const DAY_OF_MONTH: Field = Field {
    name: "day of month",
    min: 1,
    max: 31,
    names: &[],
};
const MONTH: Field = Field {
    name: "month",
    min: 1,
    max: 12,
    names: &[
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ],
};
const DAY_OF_WEEK: Field = Field {
    name: "day of week",
    min: 1,
    max: 7,
    names: &["sun", "mon", "tue", "wed", "thu", "fri", "sat"],
};
const LONGEST_MONTH: [u32; 12] = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

fn digits(text: &str) -> Option<u32> {
    let all = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    all.then(|| text.parse().ok()).flatten()
}

impl Field {
    fn value(&self, text: &str) -> Result<u32, String> {
        let named = self
            .names
            .iter()
            .position(|name| text.eq_ignore_ascii_case(name))
            .map(|at| self.min + at as u32);
        named
            .or_else(|| digits(text))
            .filter(|value| (self.min..=self.max).contains(value))
            .ok_or_else(|| format!("the {} field is not valid", self.name))
    }

    /// A list of values, ranges and steps, as the values it names.
    fn list(&self, text: &str) -> Result<Vec<u32>, String> {
        let bad = || format!("the {} field is not valid", self.name);
        let items: Vec<_> = text.split(',').collect();
        let mut values = Vec::new();
        for item in &items {
            if *item == "*" && items.len() > 1 {
                return Err(bad());
            }
            let (spec, step) = match item.split_once('/') {
                Some((spec, step)) => (spec, Some(digits(step).ok_or_else(bad)?)),
                None => (*item, None),
            };
            if step.is_some_and(|step| !(1..=self.max - self.min).contains(&step)) {
                return Err(bad());
            }
            let (first, last) = match spec.split_once('-') {
                _ if spec == "*" => (self.min, self.max),
                Some((from, to)) => (self.value(from)?, self.value(to)?),
                None => {
                    let first = self.value(spec)?;
                    (first, if step.is_some() { self.max } else { first })
                }
            };
            if first > last {
                return Err(bad());
            }
            values.extend((first..=last).step_by(step.unwrap_or(1) as usize));
        }
        Ok(values)
    }
}

/// How many days a month needs to have for the field to match in it. `None` for
/// `*`.
fn shortest_month(text: &str) -> Result<Option<u32>, String> {
    let bad = || "the day of month field is not valid".to_owned();
    if text == "*" {
        return Ok(None);
    }
    if text == "L" || text == "LW" {
        return Ok(Some(1));
    }
    if let Some(offset) = text.strip_prefix("L-") {
        let days = digits(offset.strip_suffix('W').unwrap_or(offset))
            .filter(|days| (1..=30).contains(days))
            .ok_or_else(bad)?;
        return Ok(Some(days + 1));
    }
    if let Some(day) = text.strip_suffix('W') {
        return DAY_OF_MONTH.value(day).map(Some);
    }
    Ok(DAY_OF_MONTH.list(text)?.into_iter().min())
}

fn check_day_of_week(text: &str) -> Result<(), String> {
    let bad = || "the day of week field is not valid".to_owned();
    if text == "*" || text == "L" {
        return Ok(());
    }
    if let Some(day) = text.strip_suffix('L') {
        return DAY_OF_WEEK.value(day).map(|_| ());
    }
    if let Some((day, nth)) = text.split_once('#') {
        DAY_OF_WEEK.value(day)?;
        return match digits(nth) {
            Some(1..=5) => Ok(()),
            _ => Err(bad()),
        };
    }
    DAY_OF_WEEK.list(text).map(|_| ())
}

/// Why workerd would not run `expression`.
pub(super) fn check(expression: &str) -> Result<(), String> {
    let fields: Vec<_> = expression.split_whitespace().collect();
    let [minute, hour, day, month, weekday] = fields.as_slice() else {
        return Err(format!("it has {} fields, and not 5", fields.len()));
    };
    MINUTE.list(minute)?;
    HOUR.list(hour)?;
    let needs = shortest_month(day)?;
    let months = MONTH.list(month)?;
    check_day_of_week(weekday)?;
    // With both day fields restricted, any of the two is enough.
    let matches = |month: &u32| needs.is_none_or(|days| days <= LONGEST_MONTH[*month as usize - 1]);
    if *weekday == "*" && !months.iter().any(matches) {
        return Err("it never matches".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn the_dialect_of_cloudflare_is_accepted() {
        for expression in [
            "* * * * *",
            "*/5 1-3 * * MON",
            "0,30 */2 1,15 jan-MAR *",
            "10/20 0 L * *",
            "0 0 LW 2 *",
            "0 0 L-3W * *",
            "0 0 15W * *",
            "0 0 29 2 *",
            "0 0 * * 6L",
            "0 0 * * tue#5",
            "  0   0 * *  L ",
            // The weekday matches, even when the day never does.
            "0 0 31 2 1",
        ] {
            assert_eq!(check(expression), Ok(()), "{expression:?}");
        }
    }

    #[test]
    fn what_workerd_does_not_run_is_refused() {
        for expression in [
            "",
            "bad",
            "@every 5s",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 0",
            "* * * * 8",
            "*/0 * * * *",
            "*/60 * * * *",
            "5-1 * * * *",
            "*,1 * * * *",
            "1-2-3 * * * *",
            "+1 * * * *",
            "1, * * * *",
            "* * L-31 * *",
            "* * * * 2#6",
            "0 0 31 2 *",
            "0 0 31 4,6 *",
            "0 0 L-29 2 *",
        ] {
            assert!(check(expression).is_err(), "{expression:?}");
        }
    }
}
