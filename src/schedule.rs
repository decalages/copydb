//! When a job runs by itself.

use chrono::{DateTime, Datelike as _, Days, Duration, Local, NaiveDate, NaiveTime, TimeZone as _, Weekday};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Schedule {
    #[default]
    Manual,
    Every {
        minutes: u32,
    },
    Daily {
        time: NaiveTime,
    },
    /// Monday to Friday.
    Weekdays {
        time: NaiveTime,
    },
    Weekly {
        day: Weekday,
        time: NaiveTime,
    },
}

impl Schedule {
    /// The first run strictly after `after`.
    pub fn next_after(&self, after: DateTime<Local>) -> Option<DateTime<Local>> {
        match *self {
            Schedule::Manual => None,
            Schedule::Every { minutes } => Some(after + Duration::minutes(minutes.max(1) as i64)),
            Schedule::Daily { time } => next_matching(after, time, |_| true),
            Schedule::Weekdays { time } => {
                next_matching(after, time, |date| date.weekday().number_from_monday() <= 5)
            }
            Schedule::Weekly { day, time } => next_matching(after, time, |date| date.weekday() == day),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Schedule::Manual => "Manual only".into(),
            Schedule::Every { minutes: 60 } => "Every hour".into(),
            Schedule::Every { minutes } if minutes % 60 == 0 => format!("Every {} hours", minutes / 60),
            Schedule::Every { minutes: 1 } => "Every minute".into(),
            Schedule::Every { minutes } => format!("Every {minutes} minutes"),
            Schedule::Daily { time } => format!("Every day at {}", time.format("%H:%M")),
            Schedule::Weekdays { time } => format!("Monday to Friday at {}", time.format("%H:%M")),
            Schedule::Weekly { day, time } => {
                format!("Every {} at {}", day_name(*day), time.format("%H:%M"))
            }
        }
    }
}

pub fn day_name(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "Monday",
        Weekday::Tue => "Tuesday",
        Weekday::Wed => "Wednesday",
        Weekday::Thu => "Thursday",
        Weekday::Fri => "Friday",
        Weekday::Sat => "Saturday",
        Weekday::Sun => "Sunday",
    }
}

fn next_matching(
    after: DateTime<Local>,
    time: NaiveTime,
    matches: impl Fn(NaiveDate) -> bool,
) -> Option<DateTime<Local>> {
    let today = after.date_naive();
    (0..=8)
        .filter_map(|days| today.checked_add_days(Days::new(days)))
        .filter(|date| matches(*date))
        .filter_map(|date| at_local(date, time))
        .find(|candidate| *candidate > after)
}

/// A time skipped by a daylight saving change moves to an hour later.
fn at_local(date: NaiveDate, time: NaiveTime) -> Option<DateTime<Local>> {
    let naive = date.and_time(time);
    Local
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| Local.from_local_datetime(&(naive + Duration::hours(1))).earliest())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Local> {
        let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap();
        Local.from_local_datetime(&naive).earliest().unwrap()
    }

    fn time(hour: u32, minute: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(hour, minute, 0).unwrap()
    }

    #[test]
    fn daily_runs_today_or_tomorrow() {
        let schedule = Schedule::Daily { time: time(6, 30) };
        assert_eq!(schedule.next_after(at("2026-12-23 05:00")), Some(at("2026-12-23 06:30")));
        assert_eq!(schedule.next_after(at("2026-12-23 06:30")), Some(at("2026-12-24 06:30")));
    }

    #[test]
    fn weekdays_skip_the_weekend() {
        let schedule = Schedule::Weekdays { time: time(7, 0) };
        // 2026-12-25 is a Friday.
        assert_eq!(schedule.next_after(at("2026-12-25 08:00")), Some(at("2026-12-28 07:00")));
    }

    #[test]
    fn weekly_waits_a_full_week_after_running() {
        let schedule = Schedule::Weekly { day: Weekday::Wed, time: time(7, 0) };
        assert_eq!(schedule.next_after(at("2026-12-23 07:00")), Some(at("2026-12-30 07:00")));
    }

    #[test]
    fn manual_never_runs_by_itself() {
        assert_eq!(Schedule::Manual.next_after(at("2026-12-23 07:00")), None);
    }
}
