//! When a series kept as iCalendar repeats, for a provider that hands out the rule and not its
//! instances (iCloud): `RRULE` in full but for `BYWEEKNO` and rules within a day, `RDATE` and
//! `EXDATE` (RFC 5545).

use std::collections::BTreeMap;

use icloud::content::Property;
use jiff::civil::{Date, DateTime, Weekday};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan, Zoned};

/// The most days a rule is followed through (about 100 years), so one that never matches ends.
const MAX_DAYS: i32 = 366 * 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Every {
    Day,
    Week,
    Month,
    Year,
}

#[derive(Debug, Clone)]
struct Rule {
    every: Every,
    interval: i32,
    count: Option<usize>,
    until: Option<Moment>,
    /// Each with which one of the month or year it is (`-1` for the last).
    days: Vec<(Option<i16>, Weekday)>,
    month_days: Vec<i16>,
    year_days: Vec<i16>,
    months: Vec<i8>,
    /// Which of a period's days count, from 1, or from its end when negative.
    positions: Vec<i16>,
    week_start: Weekday,
}

/// A date, or a point in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moment {
    Day(Date),
    At(Timestamp),
}

impl Moment {
    /// Reads `value`, whose time of day is in `zone` unless it's in UTC.
    fn parse(value: &str, zone: &TimeZone) -> Option<Self> {
        let value = value.trim();
        if let Some(utc) = value.strip_suffix('Z') {
            let at = DateTime::strptime("%Y%m%dT%H%M%S", utc).ok()?;
            return Some(Self::At(at.to_zoned(TimeZone::UTC).ok()?.timestamp()));
        }
        if value.contains('T') {
            let at = DateTime::strptime("%Y%m%dT%H%M%S", value).ok()?;
            return Some(Self::At(at.to_zoned(zone.clone()).ok()?.timestamp()));
        }
        Date::strptime("%Y%m%d", value).ok().map(Self::Day)
    }

    fn is(self, start: &Zoned) -> bool {
        match self {
            Self::Day(day) => start.date() == day,
            Self::At(at) => start.timestamp() == at,
        }
    }
}

/// The starts before `end` of the series that starts at `first` and repeats as `lines` say
/// (`RRULE:…`, `EXDATE;TZID=…:…`), in order. A rule that can't be followed leaves the first.
pub(crate) fn starts(lines: &[String], first: &Zoned, all_day: bool, end: Timestamp) -> Vec<Zoned> {
    let mut found: BTreeMap<Timestamp, Zoned> = BTreeMap::new();
    // The first is one of them whatever the rule says.
    if first.timestamp() < end {
        found.insert(first.timestamp(), first.clone());
    }
    let mut without = Vec::new();
    for line in lines {
        let Some(property) = Property::parse(line) else {
            continue;
        };
        match property.name.as_str() {
            "RRULE" => match Rule::parse(&property.value, first.time_zone()) {
                Some(rule) => {
                    for start in rule.starts(first, end) {
                        found.insert(start.timestamp(), start);
                    }
                }
                None => log::info!("an event repeats in a way Exo doesn't follow: {line}"),
            },
            "RDATE" => {
                for moment in moments(&property, first.time_zone()) {
                    let start = match moment {
                        Moment::Day(day) => day
                            .to_datetime(first.time())
                            .to_zoned(first.time_zone().clone()),
                        Moment::At(at) => Ok(at.to_zoned(first.time_zone().clone())),
                    };
                    if let Ok(start) = start
                        && start.timestamp() < end
                    {
                        found.insert(start.timestamp(), start);
                    }
                }
            }
            "EXDATE" => without.extend(moments(&property, first.time_zone())),
            _ => {}
        }
    }
    found
        .into_values()
        .filter(|start| {
            !without.iter().any(|gone| match gone {
                // An all-day series can leave out a day by its midnight.
                Moment::At(at) if all_day => {
                    let at = at.to_zoned(first.time_zone().clone()).date();
                    start.date() == at
                }
                gone => gone.is(start),
            })
        })
        .collect()
}

/// The dates or times `property` lists.
fn moments(property: &Property, zone: &TimeZone) -> Vec<Moment> {
    let zone = property
        .param("TZID")
        .and_then(gmail::ics::resolve_timezone)
        .unwrap_or_else(|| zone.clone());
    property
        .value
        .split(',')
        // A period's start is all that's needed of it.
        .filter_map(|value| Moment::parse(value.split('/').next()?, &zone))
        .collect()
}

impl Rule {
    fn parse(value: &str, zone: &TimeZone) -> Option<Self> {
        fn numbers<T: std::str::FromStr>(value: &str) -> Option<Vec<T>> {
            value
                .split(',')
                .map(|number| number.trim().parse().ok())
                .collect()
        }
        let mut rule = Self {
            every: Every::Day,
            interval: 1,
            count: None,
            until: None,
            days: Vec::new(),
            month_days: Vec::new(),
            year_days: Vec::new(),
            months: Vec::new(),
            positions: Vec::new(),
            week_start: Weekday::Monday,
        };
        let mut every = None;
        for part in value.trim().split(';').filter(|part| !part.is_empty()) {
            let (name, value) = part.split_once('=')?;
            match name.to_ascii_uppercase().as_str() {
                "FREQ" => {
                    every = Some(match value.to_ascii_uppercase().as_str() {
                        "DAILY" => Every::Day,
                        "WEEKLY" => Every::Week,
                        "MONTHLY" => Every::Month,
                        "YEARLY" => Every::Year,
                        _ => return None,
                    });
                }
                "INTERVAL" => rule.interval = value.parse().ok().filter(|every| *every > 0)?,
                "COUNT" => rule.count = Some(value.parse().ok()?),
                "UNTIL" => rule.until = Some(Moment::parse(value, zone)?),
                "BYDAY" => rule.days = value.split(',').map(weekday).collect::<Option<_>>()?,
                "BYMONTHDAY" => rule.month_days = numbers(value)?,
                "BYYEARDAY" => rule.year_days = numbers(value)?,
                "BYMONTH" => rule.months = numbers(value)?,
                "BYSETPOS" => rule.positions = numbers(value)?,
                "WKST" => rule.week_start = weekday(value)?.1,
                "BYWEEKNO" => return None,
                // The time of day is the start's.
                _ => {}
            }
        }
        rule.every = every?;
        Some(rule)
    }

    /// The rule's starts before `end`, at `first`'s time of day in its zone.
    fn starts(&self, first: &Zoned, end: Timestamp) -> Vec<Zoned> {
        let (zone, time, from) = (first.time_zone(), first.time(), first.date());
        let mut found = Vec::new();
        let mut period: Option<(Date, Vec<Date>)> = None;
        for offset in 0..MAX_DAYS {
            if self.count.is_some_and(|count| found.len() >= count) {
                break;
            }
            let Ok(date) = from.checked_add(offset.days()) else {
                break;
            };
            if !self.takes(date, from, &mut period) {
                // Nothing on this day, and past the end there's nothing at all.
                if date
                    .to_zoned(zone.clone())
                    .is_ok_and(|day| day.timestamp() >= end)
                {
                    break;
                }
                continue;
            }
            let Ok(start) = date.to_datetime(time).to_zoned(zone.clone()) else {
                break;
            };
            let over = match self.until {
                Some(Moment::Day(last)) => date > last,
                Some(Moment::At(last)) => start.timestamp() > last,
                None => false,
            };
            if over || start.timestamp() >= end {
                break;
            }
            found.push(start);
        }
        found
    }

    /// Whether the rule, for a series from `first` on, has `date`. `period` keeps the days of
    /// the month or year being gone through, for a rule that counts them.
    fn takes(&self, date: Date, first: Date, period: &mut Option<(Date, Vec<Date>)>) -> bool {
        let since = match self.every {
            Every::Day => (date - first).get_days(),
            Every::Week => (self.week(date) - self.week(first)).get_days() / 7,
            Every::Month => {
                i32::from(date.year() - first.year()) * 12 + i32::from(date.month() - first.month())
            }
            Every::Year => i32::from(date.year() - first.year()),
        };
        if since % self.interval != 0 {
            return false;
        }
        let (start, end) = match self.every {
            _ if self.positions.is_empty() => return self.falls_on(date, first),
            Every::Day => return self.falls_on(date, first),
            Every::Week => {
                let start = self.week(date);
                (start, start.saturating_add(6.days()))
            }
            Every::Month => (date.first_of_month(), date.last_of_month()),
            Every::Year => (date.first_of_year(), date.last_of_year()),
        };
        if period.as_ref().is_none_or(|(known, _)| *known != start) {
            let days: Vec<Date> = start
                .series(1.day())
                .take_while(|day| *day <= end)
                .filter(|day| self.falls_on(*day, first))
                .collect();
            let kept = self
                .positions
                .iter()
                .filter_map(|position| pick(&days, *position))
                .collect();
            *period = Some((start, kept));
        }
        period
            .as_ref()
            .is_some_and(|(_, kept)| kept.contains(&date))
    }

    /// Whether `date` is on one of the rule's days, whichever period it's in.
    fn falls_on(&self, date: Date, first: Date) -> bool {
        let among = |numbers: &[i16], at: i16, of: i16| {
            numbers
                .iter()
                .any(|number| *number == at || *number == at - of - 1)
        };
        if !self.months.is_empty() && !self.months.contains(&date.month())
            || !self.month_days.is_empty()
                && !among(
                    &self.month_days,
                    i16::from(date.day()),
                    i16::from(date.days_in_month()),
                )
            || !self.year_days.is_empty()
                && !among(&self.year_days, date.day_of_year(), date.days_in_year())
        {
            return false;
        }
        if !self.days.is_empty() {
            // Which Monday of the month (or year) it is, from the start and from the end.
            let (at, of) = if self.every == Every::Year && self.months.is_empty() {
                (date.day_of_year(), date.days_in_year())
            } else {
                (i16::from(date.day()), i16::from(date.days_in_month()))
            };
            let (nth, last) = ((at - 1) / 7 + 1, -((of - at) / 7 + 1));
            let counts = matches!(self.every, Every::Month | Every::Year);
            return self.days.iter().any(|(which, day)| {
                date.weekday() == *day
                    && which.is_none_or(|which| !counts || which == nth || which == last)
            });
        }
        // What the rule leaves out is as the first one was.
        let dated = !self.month_days.is_empty() || !self.year_days.is_empty();
        match self.every {
            Every::Day => true,
            Every::Week => date.weekday() == first.weekday(),
            Every::Month => dated || date.day() == first.day(),
            Every::Year => {
                dated
                    || date.day() == first.day()
                        && (!self.months.is_empty() || date.month() == first.month())
            }
        }
    }

    /// The first day of `date`'s week.
    fn week(&self, date: Date) -> Date {
        let into = i32::from(date.weekday().since(self.week_start));
        date.saturating_sub(into.days())
    }
}

/// The one at `position` in `days`, from 1, or from the end when negative.
fn pick(days: &[Date], position: i16) -> Option<Date> {
    let at = usize::from(position.unsigned_abs()).checked_sub(1)?;
    if position > 0 {
        days.get(at).copied()
    } else {
        days.iter().rev().nth(at).copied()
    }
}

/// A weekday as a rule writes it (`MO`, `-1FR`).
fn weekday(text: &str) -> Option<(Option<i16>, Weekday)> {
    let text = text.trim();
    let (which, day) = text.split_at_checked(text.len().checked_sub(2)?)?;
    let day = match day.to_ascii_uppercase().as_str() {
        "MO" => Weekday::Monday,
        "TU" => Weekday::Tuesday,
        "WE" => Weekday::Wednesday,
        "TH" => Weekday::Thursday,
        "FR" => Weekday::Friday,
        "SA" => Weekday::Saturday,
        "SU" => Weekday::Sunday,
        _ => return None,
    };
    let which = match which {
        "" => None,
        which => Some(which.parse().ok().filter(|which| *which != 0)?),
    };
    Some((which, day))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dates of the series from `first` that `lines` make, up to `end` (`YYYYMMDD`).
    fn dates(first: &str, end: &str, lines: &[&str]) -> Vec<String> {
        let zone = TimeZone::get("Europe/Paris").unwrap();
        let first = DateTime::strptime("%Y%m%dT%H%M%S", first)
            .unwrap()
            .to_zoned(zone.clone())
            .unwrap();
        let end = Date::strptime("%Y%m%d", end)
            .unwrap()
            .to_zoned(zone)
            .unwrap();
        let lines: Vec<String> = lines.iter().map(|line| (*line).to_owned()).collect();
        starts(&lines, &first, false, end.timestamp())
            .iter()
            .map(|start| start.strftime("%m%d").to_string())
            .collect()
    }

    #[test]
    fn a_weekly_rule_keeps_its_time_of_day_across_a_clock_change() {
        let zone = TimeZone::get("Europe/Paris").unwrap();
        let first = "2026-03-22T09:00[Europe/Paris]".parse::<Zoned>().unwrap();
        let end = "2026-04-06T00:00[Europe/Paris]".parse::<Zoned>().unwrap();
        let found = starts(
            &["RRULE:FREQ=WEEKLY".into()],
            &first,
            false,
            end.timestamp(),
        );
        assert_eq!(found.len(), 3);
        assert!(found.iter().all(|start| start.hour() == 9));
        assert!(found.iter().all(|start| start.time_zone() == &zone));
    }

    #[test]
    fn weeks_count_from_their_own_first_day() {
        // RFC 5545's own example: the week's start changes which days are in every other week.
        let days = |start: &str| {
            let rule = format!("RRULE:FREQ=WEEKLY;INTERVAL=2;COUNT=4;BYDAY=TU,SU;WKST={start}");
            dates("19970805T090000", "19971231", &[&rule])
        };
        assert_eq!(days("MO"), ["0805", "0810", "0819", "0824"]);
        assert_eq!(days("SU"), ["0805", "0817", "0819", "0831"]);
    }

    #[test]
    fn a_monthly_rule_finds_days_from_either_end() {
        let last_friday = ["RRULE:FREQ=MONTHLY;BYDAY=-1FR"];
        assert_eq!(
            dates("20260130T090000", "20260501", &last_friday),
            ["0130", "0227", "0327", "0424"]
        );
        let last_day = ["RRULE:FREQ=MONTHLY;BYMONTHDAY=-1"];
        assert_eq!(
            dates("20260131T090000", "20260501", &last_day),
            ["0131", "0228", "0331", "0430"]
        );
        let last_workday = ["RRULE:FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1"];
        assert_eq!(
            dates("20260130T090000", "20260601", &last_workday),
            ["0130", "0227", "0331", "0430", "0529"]
        );
        // A month without a 31st is skipped.
        assert_eq!(
            dates("20260131T090000", "20260601", &["RRULE:FREQ=MONTHLY"]),
            ["0131", "0331", "0531"]
        );
    }

    #[test]
    fn a_yearly_rule_takes_months_and_leap_days() {
        assert_eq!(
            dates("20240229T090000", "20320301", &["RRULE:FREQ=YEARLY"]),
            ["0229", "0229", "0229"]
        );
        let thanksgiving = ["RRULE:FREQ=YEARLY;BYMONTH=11;BYDAY=4TH"];
        assert_eq!(
            dates("20261126T090000", "20281231", &thanksgiving),
            ["1126", "1125", "1123"]
        );
    }

    #[test]
    fn exceptions_leave_and_extra_dates_join() {
        let lines = [
            "RRULE:FREQ=DAILY;COUNT=5",
            "EXDATE;TZID=Europe/Paris:20260102T090000,20260103T090000",
            "EXDATE:20260104T080000Z",
            "RDATE;TZID=Europe/Paris:20260110T090000",
        ];
        assert_eq!(
            dates("20260101T090000", "20260201", &lines),
            ["0101", "0105", "0110"]
        );
    }

    #[test]
    fn a_rule_ends_when_it_says() {
        let until = |until: &str| {
            let rule = format!("RRULE:FREQ=DAILY;UNTIL={until}");
            dates("20260101T090000", "20260201", &[&rule]).len()
        };
        assert_eq!(until("20260103"), 3);
        assert_eq!(until("20260103T080000Z"), 3);
        assert_eq!(until("20260103T075959Z"), 2);
    }

    #[test]
    fn a_rule_exo_does_not_follow_leaves_the_first() {
        for rule in [
            "RRULE:FREQ=HOURLY",
            "RRULE:FREQ=YEARLY;BYWEEKNO=20",
            "RRULE:x",
        ] {
            assert_eq!(dates("20260101T090000", "20270101", &[rule]), ["0101"]);
        }
    }
}
