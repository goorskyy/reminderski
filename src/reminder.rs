//! A reminder, and the Slack-style time expressions that schedule one.

use std::fmt;
use std::mem;
use std::ptr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;

/// Where `tomorrow` lands when no clock time is given, matching Slack.
const DEFAULT_MORNING: u32 = 9 * 3600;

const DAY: u32 = 24 * 3600;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Pending,
    Done,
    /// Kept in the file only so that a later sync can tell the reminder went, rather than
    /// that it is missing. To everything else it is gone.
    Deleted,
}

/// What a reminder is known by, for as long as it exists.
///
/// Random rather than counted, so that two devices adding reminders apart can never hand out
/// the same one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Id(u128);

impl Id {
    pub fn random() -> Self {
        Self(random())
    }

    /// Reads the 32 hexadecimal digits the ID is written as.
    pub fn parse(text: &str) -> Option<Self> {
        // from_str_radix alone would also take a leading sign.
        if text.len() != 32 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        u128::from_str_radix(text, 16).ok().map(Self)
    }
}

impl fmt::Display for Id {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(formatter, "{:032x}", self.0)
    }
}

/// 128 bits from the system's random number generator.
pub fn random() -> u128 {
    let mut bytes = [0u8; 16];
    // With the system's preferred generator and a valid buffer, this fails only for a
    // programming error, never because of the machine it runs on.
    let status = unsafe {
        BCryptGenRandom(
            ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    assert!(status == 0, "BCryptGenRandom failed: {status:#x}");
    u128::from_le_bytes(bytes)
}

/// How a recurring reminder comes back once answered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Repeat {
    /// Repeats after a fixed number of seconds (always non-zero).
    Every(u64),
    /// Every day at this many seconds since midnight.
    Daily(u32),
    /// Monday through Friday at this many seconds since midnight.
    Weekdays(u32),
    /// Once a week on `weekday` (0 = Sunday .. 6 = Saturday) at `clock` seconds since midnight.
    Weekly { weekday: u16, clock: u32 },
}

impl Repeat {
    /// Plain-text form written into the reminder file.
    pub fn encode(self) -> String {
        match self {
            Repeat::Every(seconds) => format!("every:{seconds}"),
            Repeat::Daily(clock) => format!("daily:{}", format_clock(clock)),
            Repeat::Weekdays(clock) => format!("weekdays:{}", format_clock(clock)),
            Repeat::Weekly { weekday, clock } => {
                format!("weekly:{}:{}", weekday_short(weekday), format_clock(clock))
            }
        }
    }

    /// Reads back what [`Self::encode`] wrote.
    pub fn decode(text: &str) -> Option<Self> {
        let (kind, rest) = text.split_once(':')?;
        match kind {
            "every" => {
                let seconds: u64 = rest.parse().ok()?;
                (seconds > 0).then_some(Repeat::Every(seconds))
            }
            "daily" => Some(Repeat::Daily(parse_clock_24(rest)?)),
            "weekdays" => Some(Repeat::Weekdays(parse_clock_24(rest)?)),
            "weekly" => {
                let (day, clock) = rest.split_once(':')?;
                Some(Repeat::Weekly {
                    weekday: weekday_number(day)?,
                    clock: parse_clock_24(clock)?,
                })
            }
            _ => None,
        }
    }

    /// How the schedule reads to a person, e.g. `every day at 09:00` or `every 2h`.
    pub fn describe(self) -> String {
        match self {
            Repeat::Every(seconds) => describe_interval(seconds),
            Repeat::Daily(clock) => format!("every day at {}", format_clock(clock)),
            Repeat::Weekdays(clock) => format!("every weekday at {}", format_clock(clock)),
            Repeat::Weekly { weekday, clock } => {
                format!("every {} at {}", weekday_name(weekday), format_clock(clock))
            }
        }
    }

    /// How long from `(now, today)` until the next occurrence strictly after `now`.
    fn next_delay(self, now: u32, today: u16) -> Duration {
        match self {
            Repeat::Every(seconds) => Duration::from_secs(seconds),
            Repeat::Daily(clock) => delay_until(clock, now, false),
            Repeat::Weekdays(clock) => delay_until_workday(clock, today, now),
            Repeat::Weekly { weekday, clock } => {
                delay_until_weekday(weekday, clock, today, now, false)
            }
        }
    }
}

/// What a `when` expression means: how long until the reminder first falls due, and how it
/// repeats afterwards if it does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Schedule {
    pub delay: Duration,
    pub repeat: Option<Repeat>,
}

pub struct Reminder {
    pub id: Id,
    /// Seconds since the Unix epoch. Stored as an instant rather than a delay so that a
    /// reminder written before a restart still comes due at the time the user asked for.
    pub due_unix: u64,
    pub state: State,
    /// How many times it has been pushed back. The character has opinions about this.
    pub snoozes: u32,
    pub repeat: Option<Repeat>,
    pub text: String,
}

impl Reminder {
    #[cfg(test)]
    pub fn due_in(delay: Duration, text: String) -> Self {
        Self::scheduled(delay, None, text)
    }

    pub fn scheduled(delay: Duration, repeat: Option<Repeat>, text: String) -> Self {
        Self {
            id: Id::random(),
            due_unix: now_unix() + delay.as_secs(),
            state: State::Pending,
            snoozes: 0,
            repeat,
            text,
        }
    }

    pub fn is_due(&self, now: u64) -> bool {
        self.state == State::Pending && self.due_unix <= now
    }

    /// Marks the reminder answered. A one-off reminder is finished; a recurring one moves to its
    /// next occurrence with its snooze count cleared.
    pub fn complete(&mut self) {
        self.complete_at(now_unix(), local_time_of_day(), local_weekday());
    }

    fn complete_at(&mut self, now_unix: u64, now_tod: u32, today: u16) {
        match self.repeat {
            None => self.state = State::Done,
            Some(repeat) => {
                // If finished early from the dashboard, advance past the upcoming occurrence
                // rather than landing back on it. If overdue, advance past now so missed runs do
                // not pile up.
                let anchor = now_unix.max(self.due_unix);
                let total = u64::from(now_tod) + (anchor - now_unix);
                let anchor_tod = (total % u64::from(DAY)) as u32;
                let anchor_weekday = ((u64::from(today) + total / u64::from(DAY)) % 7) as u16;
                self.due_unix = anchor + repeat.next_delay(anchor_tod, anchor_weekday).as_secs();
                self.state = State::Pending;
                self.snoozes = 0;
            }
        }
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Reads a time expression and answers how long from now it means.
///
/// Relative: `in 40m`, `2h`, `1h30m`, `3 days`. The leading `in` is optional and units may
/// repeat.
///
/// Absolute: `at 15:00`, `at 3pm`, `at 9`, `tomorrow`, `tomorrow at 9:30`. A clock time that has
/// already passed today means tomorrow, and a bare `tomorrow` means 09:00.
///
/// By day name: `friday`, `fri`, `friday at 15:00`, `next tuesday`. A day name means the next
/// one to come round, which is today only when the time has not yet passed. Writing `next` in
/// front of it rules today out and changes nothing else.
///
/// Absolute times are resolved against the local clock as a plain offset from now, so a
/// reminder that crosses a daylight-saving change arrives an hour off. Reminders live for hours
/// rather than months, which makes that rare enough not to carry a time zone library for.
/// Reads a time expression and answers when it first falls due and whether it repeats.
///
/// Accepts everything [`parse_when`] does, plus recurring schedules:
/// - `every day [at <time>]` or `daily [at <time>]`
/// - `every weekday [at <time>]` or `weekdays [at <time>]`
/// - `every <day> [at <time>]` (e.g. `every friday at 15:00`, `every mon 9am`)
/// - `every <duration>` (e.g. `every 30m`, `every 2h`, `every 3 days`, `every hour`)
pub fn parse_schedule(input: &str) -> Option<Schedule> {
    parse_schedule_at(input, local_time_of_day(), local_weekday())
}

pub fn parse_when(input: &str) -> Option<Duration> {
    parse_when_at(input, local_time_of_day(), local_weekday())
}

/// The same, with the current local time of day and weekday supplied, which is what the tests
/// exercise.
/// How to say when a reminder will arrive, given the delay the form worked out.
///
/// Arithmetic on the time of day rather than on a date. A reminder is set for hours or a few days
/// ahead and then answered, so the clock and how many sleeps away it is say everything somebody
/// wants read back to them, and no month lengths have to be known to work it out.
pub fn describe_due(delay: Duration) -> String {
    describe_due_at(delay, local_time_of_day())
}

fn describe_due_at(delay: Duration, now: u32) -> String {
    const DAY: u64 = 24 * 60 * 60;

    let target = u64::from(now) + delay.as_secs();
    let days = target / DAY;
    let clock = target % DAY;
    let hours = clock / 3600;
    let minutes = (clock % 3600) / 60;

    match days {
        0 => format!("at {hours:02}:{minutes:02}"),
        1 => format!("tomorrow at {hours:02}:{minutes:02}"),
        _ => format!("in {days} days, at {hours:02}:{minutes:02}"),
    }
}

fn parse_schedule_at(input: &str, now: u32, today: u16) -> Option<Schedule> {
    let lowered = input.trim().to_ascii_lowercase();
    if let Some(repeat) = parse_repeat(&lowered) {
        return Some(Schedule {
            delay: repeat.next_delay(now, today),
            repeat: Some(repeat),
        });
    }
    Some(Schedule {
        delay: parse_when_at(&lowered, now, today)?,
        repeat: None,
    })
}

fn parse_repeat(lowered: &str) -> Option<Repeat> {
    if let Some(rest) = lowered.strip_prefix("daily")
        && (rest.is_empty() || rest.starts_with(' '))
    {
        return Some(Repeat::Daily(clock_after_day_word(rest)?));
    }
    if let Some(rest) = lowered.strip_prefix("weekdays")
        && (rest.is_empty() || rest.starts_with(' '))
    {
        return Some(Repeat::Weekdays(clock_after_day_word(rest)?));
    }

    let rest = lowered.strip_prefix("every ")?.trim_start();
    if rest.is_empty() {
        return None;
    }

    let (word, tail) = split_first_word(rest);
    match word {
        "day" => return Some(Repeat::Daily(clock_after_day_word(tail)?)),
        "weekday" | "weekdays" => return Some(Repeat::Weekdays(clock_after_day_word(tail)?)),
        "minute" if tail.trim().is_empty() => return Some(Repeat::Every(60)),
        "hour" if tail.trim().is_empty() => return Some(Repeat::Every(3600)),
        "week" if tail.trim().is_empty() => return Some(Repeat::Every(7 * u64::from(DAY))),
        _ => {}
    }
    if let Some(weekday) = weekday_number(word) {
        return Some(Repeat::Weekly {
            weekday,
            clock: clock_after_day_word(tail)?,
        });
    }

    // Reject `every in 2h` and zero-length intervals like `every 0m`.
    if rest.starts_with("in ") {
        return None;
    }
    let duration = parse_duration(rest)?;
    (duration.as_secs() > 0).then_some(Repeat::Every(duration.as_secs()))
}

fn parse_when_at(input: &str, now: u32, today: u16) -> Option<Duration> {
    let lowered = input.trim().to_ascii_lowercase();

    if let Some(rest) = lowered.strip_prefix("tomorrow") {
        return Some(delay_until(clock_after_day_word(rest)?, now, true));
    }
    if let Some(rest) = lowered.strip_prefix("today") {
        return Some(delay_until(clock_after_day_word(rest)?, now, false));
    }

    // `next friday` and `friday` take the same clock time after them as `tomorrow` does.
    let (after_next, not_today) = match lowered.strip_prefix("next ") {
        Some(rest) => (rest.trim_start(), true),
        None => (lowered.as_str(), false),
    };
    let (word, rest) = split_first_word(after_next);
    if let Some(wanted) = weekday_number(word) {
        let clock = clock_after_day_word(rest)?;
        return Some(delay_until_weekday(wanted, clock, today, now, not_today));
    }

    if let Some(rest) = lowered.strip_prefix("at ") {
        return Some(delay_until(parse_clock(rest.trim())?, now, false));
    }
    parse_duration(&lowered)
}

/// How long from `now` until `target`, rolling over to the next day when the time has passed.
fn delay_until(target: u32, now: u32, next_day: bool) -> Duration {
    let mut seconds = i64::from(target) - i64::from(now);
    if next_day || seconds <= 0 {
        seconds += i64::from(DAY);
    }
    Duration::from_secs(seconds as u64)
}

/// How long from now until `clock` on the next `wanted` weekday.
///
/// Today counts when the time has not yet passed, which is the same rule a bare clock time
/// follows. `next` rules today out and does nothing else: it never pushes the reminder a further
/// week. The two readings of "next friday" cannot both be served, and of the two mistakes, being
/// reminded a week early is one you can see and snooze, while being reminded a week late is one
/// you cannot.
fn delay_until_weekday(wanted: u16, clock: u32, today: u16, now: u32, not_today: bool) -> Duration {
    let mut days = u32::from((wanted + 7 - today) % 7);
    if days == 0 && (not_today || clock <= now) {
        days = 7;
    }
    let seconds = i64::from(days) * i64::from(DAY) + i64::from(clock) - i64::from(now);
    Duration::from_secs(seconds as u64)
}

/// How long from now until `clock` on the next weekday (Monday through Friday).
fn delay_until_workday(clock: u32, today: u16, now: u32) -> Duration {
    let days = match today {
        // Sunday: tomorrow is Monday.
        0 => 1,
        // Saturday: two days to Monday.
        6 => 2,
        // Friday past the clock jumps over the weekend to Monday.
        5 if clock <= now => 3,
        1..=5 => u32::from(clock <= now),
        _ => 1,
    };
    let seconds = i64::from(days) * i64::from(DAY) + i64::from(clock) - i64::from(now);
    Duration::from_secs(seconds as u64)
}

fn format_clock(clock: u32) -> String {
    let hours = clock / 3600;
    let minutes = (clock % 3600) / 60;
    format!("{hours:02}:{minutes:02}")
}

/// Strict `HH:MM` 24-hour clock used in the reminder file.
fn parse_clock_24(text: &str) -> Option<u32> {
    let (hours, minutes) = text.split_once(':')?;
    if hours.len() != 2 || minutes.len() != 2 {
        return None;
    }
    let hour: u32 = hours.parse().ok()?;
    let minute: u32 = minutes.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some(hour * 3600 + minute * 60)
}

fn weekday_short(weekday: u16) -> &'static str {
    match weekday {
        0 => "sun",
        1 => "mon",
        2 => "tue",
        3 => "wed",
        4 => "thu",
        5 => "fri",
        6 => "sat",
        _ => "sun",
    }
}

fn weekday_name(weekday: u16) -> &'static str {
    match weekday {
        0 => "sunday",
        1 => "monday",
        2 => "tuesday",
        3 => "wednesday",
        4 => "thursday",
        5 => "friday",
        6 => "saturday",
        _ => "sunday",
    }
}

fn describe_interval(mut seconds: u64) -> String {
    let mut parts = Vec::new();
    for (unit, size) in [("d", 86400), ("h", 3600), ("m", 60), ("s", 1)] {
        if seconds >= size {
            parts.push(format!("{}{unit}", seconds / size));
            seconds %= size;
        }
    }
    format!("every {}", parts.join(" "))
}

/// Sunday is 0, matching the weekday Windows reports in SYSTEMTIME.
fn weekday_number(word: &str) -> Option<u16> {
    Some(match word {
        "sunday" | "sun" => 0,
        "monday" | "mon" => 1,
        "tuesday" | "tue" | "tues" => 2,
        "wednesday" | "wed" => 3,
        "thursday" | "thu" | "thur" | "thurs" => 4,
        "friday" | "fri" => 5,
        "saturday" | "sat" => 6,
        _ => return None,
    })
}

fn split_first_word(text: &str) -> (&str, &str) {
    match text.split_once(' ') {
        Some((word, rest)) => (word, rest),
        None => (text, ""),
    }
}

/// The clock time following `tomorrow` or `today`, which may be absent, bare, or after `at`.
fn clock_after_day_word(rest: &str) -> Option<u32> {
    let rest = rest.trim();
    if rest.is_empty() {
        return Some(DEFAULT_MORNING);
    }
    let clock = rest.strip_prefix("at").unwrap_or(rest).trim();
    parse_clock(clock)
}

/// Seconds since midnight for `15:00`, `3pm`, `3:30 pm` or `9`.
fn parse_clock(text: &str) -> Option<u32> {
    let (digits, afternoon) = match text.strip_suffix("pm") {
        Some(rest) => (rest.trim_end(), Some(true)),
        None => match text.strip_suffix("am") {
            Some(rest) => (rest.trim_end(), Some(false)),
            None => (text, None),
        },
    };

    let (hours, minutes) = match digits.split_once(':') {
        Some((hours, minutes)) => (hours.trim(), minutes.trim()),
        None => (digits.trim(), "0"),
    };
    let hour: u32 = hours.parse().ok()?;
    let minute: u32 = minutes.parse().ok()?;
    if minute > 59 {
        return None;
    }

    let hour = match afternoon {
        // On a 12 hour clock noon and midnight are both written 12.
        Some(true) if hour == 12 => 12,
        Some(true) if hour < 12 => hour + 12,
        Some(false) if hour == 12 => 0,
        Some(false) if hour < 12 => hour,
        None if hour < 24 => hour,
        _ => return None,
    };
    Some(hour * 3600 + minute * 60)
}

/// Reads one or more `<amount><unit>` groups, such as `40m` or `1h 30m`.
fn parse_duration(input: &str) -> Option<Duration> {
    let expression = input.strip_prefix("in ").unwrap_or(input).trim_start();

    let bytes = expression.as_bytes();
    let mut position = 0;
    let mut seconds: u64 = 0;
    let mut read_a_group = false;

    while position < bytes.len() {
        position = skip_spaces(bytes, position);
        if position == bytes.len() {
            break;
        }

        let amount_start = position;
        while position < bytes.len() && bytes[position].is_ascii_digit() {
            position += 1;
        }
        let amount: u64 = expression[amount_start..position].parse().ok()?;

        position = skip_spaces(bytes, position);
        let unit_start = position;
        while position < bytes.len() && bytes[position].is_ascii_alphabetic() {
            position += 1;
        }

        // An empty unit fails here, so a bare number is rejected rather than guessed at.
        seconds = seconds
            .checked_add(amount.checked_mul(unit_seconds(&expression[unit_start..position])?)?)?;
        read_a_group = true;
    }

    read_a_group.then(|| Duration::from_secs(seconds))
}

fn skip_spaces(bytes: &[u8], mut position: usize) -> usize {
    while position < bytes.len() && bytes[position] == b' ' {
        position += 1;
    }
    position
}

fn unit_seconds(unit: &str) -> Option<u64> {
    Some(match unit {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => 86400,
        _ => return None,
    })
}

/// The local wall clock, which is what the user set their reminder against.
pub fn local_now() -> SYSTEMTIME {
    let mut now: SYSTEMTIME = unsafe { mem::zeroed() };
    unsafe { GetLocalTime(&mut now) };
    now
}

fn local_time_of_day() -> u32 {
    let now = local_now();
    u32::from(now.wHour) * 3600 + u32::from(now.wMinute) * 60 + u32::from(now.wSecond)
}

fn local_weekday() -> u16 {
    local_now().wDayOfWeek
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seconds into the day, so the cases below read as clock times.
    fn at(hour: u32, minute: u32) -> u32 {
        hour * 3600 + minute * 60
    }

    #[test]
    fn a_reminder_later_today_is_named_by_the_clock() {
        let described = describe_due_at(Duration::from_secs(40 * 60), at(12, 0));
        assert_eq!(described, "at 12:40");
    }

    #[test]
    fn crossing_midnight_is_tomorrow_rather_than_a_late_hour() {
        let described = describe_due_at(Duration::from_secs(2 * 3600), at(23, 30));
        assert_eq!(described, "tomorrow at 01:30");
    }

    #[test]
    fn further_out_is_counted_in_days() {
        let described = describe_due_at(Duration::from_secs(3 * 24 * 3600), at(9, 15));
        assert_eq!(described, "in 3 days, at 09:15");
    }

    #[test]
    fn the_clock_is_written_the_way_the_windows_write_it() {
        let described = describe_due_at(Duration::from_secs(45 * 60), at(8, 20));
        assert_eq!(described, "at 09:05");
    }

    /// 10:00 on a Wednesday, the reference "now" for the absolute cases. Midweek, so that a day
    /// name can be tested in both directions.
    const TEN: u32 = 10 * 3600;
    const WEDNESDAY: u16 = 3;

    fn seconds(input: &str) -> Option<u64> {
        parse_when_at(input, TEN, WEDNESDAY).map(|delay| delay.as_secs())
    }

    #[test]
    fn reads_the_headline_expression() {
        assert_eq!(seconds("in 40m"), Some(40 * 60));
    }

    #[test]
    fn the_leading_in_and_the_spacing_are_optional() {
        assert_eq!(seconds("40m"), Some(40 * 60));
        assert_eq!(seconds("  IN   40 minutes "), Some(40 * 60));
    }

    #[test]
    fn adds_up_repeated_units() {
        assert_eq!(seconds("in 1h30m"), Some(90 * 60));
        assert_eq!(seconds("2 days 3 hours"), Some(2 * 86400 + 3 * 3600));
    }

    #[test]
    fn accepts_every_unit_spelling() {
        assert_eq!(seconds("90s"), Some(90));
        assert_eq!(seconds("2hrs"), Some(2 * 3600));
        assert_eq!(seconds("3 days"), Some(3 * 86400));
    }

    #[test]
    fn reads_a_clock_time_later_today() {
        assert_eq!(seconds("at 15:00"), Some(5 * 3600));
        assert_eq!(seconds("at 15"), Some(5 * 3600));
        assert_eq!(seconds("AT 3PM"), Some(5 * 3600));
        assert_eq!(seconds("at 3:30 pm"), Some(5 * 3600 + 30 * 60));
    }

    #[test]
    fn a_clock_time_already_past_means_tomorrow() {
        assert_eq!(seconds("at 9:00"), Some(23 * 3600));
        assert_eq!(seconds("at 10:00"), Some(24 * 3600));
    }

    #[test]
    fn midnight_and_noon_are_both_written_twelve() {
        assert_eq!(seconds("at 12am"), Some(14 * 3600));
        assert_eq!(seconds("at 12pm"), Some(2 * 3600));
    }

    #[test]
    fn tomorrow_defaults_to_the_morning() {
        assert_eq!(seconds("tomorrow"), Some(23 * 3600));
        assert_eq!(seconds("tomorrow at 9:30"), Some(23 * 3600 + 30 * 60));
        assert_eq!(seconds("tomorrow 15:00"), Some(29 * 3600));
    }

    #[test]
    fn today_stays_on_the_same_day_unless_it_has_passed() {
        assert_eq!(seconds("today at 15:00"), Some(5 * 3600));
        assert_eq!(seconds("today at 9:00"), Some(23 * 3600));
    }

    /// From Wednesday: Friday is two days off, Tuesday is six, because a day name always looks
    /// forward. A bare one means the morning, as `tomorrow` does.
    #[test]
    fn a_day_name_means_the_next_one_to_come_round() {
        assert_eq!(seconds("friday"), Some(2 * 86400 - 3600));
        assert_eq!(seconds("tuesday"), Some(6 * 86400 - 3600));
        assert_eq!(seconds("friday at 15:00"), Some(2 * 86400 + 5 * 3600));
        assert_eq!(seconds("friday 15:00"), Some(2 * 86400 + 5 * 3600));
    }

    #[test]
    fn a_day_name_may_be_written_short() {
        assert_eq!(seconds("fri"), seconds("friday"));
        assert_eq!(seconds("TUES"), seconds("tuesday"));
        assert_eq!(seconds("sun"), seconds("sunday"));
    }

    /// Today's own name is today while the time is still ahead, and a week off once it is not,
    /// which is the rule a bare clock time already follows.
    #[test]
    fn todays_name_stays_today_until_the_time_has_passed() {
        assert_eq!(seconds("wednesday at 15:00"), Some(5 * 3600));
        assert_eq!(seconds("wednesday at 9:00"), Some(7 * 86400 - 3600));
        assert_eq!(seconds("wednesday"), Some(7 * 86400 - 3600));
    }

    /// `next` rules today out. It does not push the reminder a further week, so from Wednesday
    /// `next friday` is the same Friday as `friday`.
    #[test]
    fn next_only_rules_out_today() {
        assert_eq!(
            seconds("next wednesday at 15:00"),
            Some(7 * 86400 + 5 * 3600)
        );
        assert_eq!(seconds("next friday"), seconds("friday"));
        assert_eq!(seconds("next tuesday"), Some(6 * 86400 - 3600));
    }

    #[test]
    fn rejects_what_it_cannot_schedule() {
        assert_eq!(seconds(""), None);
        assert_eq!(seconds("in"), None);
        assert_eq!(seconds("40"), None);
        assert_eq!(seconds("in40m"), None);
        assert_eq!(seconds("40x"), None);
        assert_eq!(seconds("at"), None);
        assert_eq!(seconds("next"), None);
        assert_eq!(seconds("next someday"), None);
        assert_eq!(seconds("fridayish"), None);
        assert_eq!(seconds("friday at 25:00"), None);
        assert_eq!(seconds("at 25:00"), None);
        assert_eq!(seconds("at 12:60"), None);
        assert_eq!(seconds("at 13pm"), None);
        assert_eq!(seconds("tomorrowish"), None);
    }

    #[test]
    fn rejects_a_delay_too_large_to_represent() {
        assert_eq!(seconds("99999999999999999999d"), None);
        assert_eq!(seconds("1000000000000000d"), None);
    }

    #[test]
    fn due_in_is_the_delay_from_now() {
        let now = now_unix();
        let reminder = Reminder::due_in(Duration::from_secs(600), "tea".to_string());
        assert!(reminder.due_unix >= now + 600 && reminder.due_unix <= now + 602);
        assert!(!reminder.is_due(now));
        assert!(reminder.is_due(now + 600));
    }

    #[test]
    fn a_finished_reminder_never_comes_due_again() {
        let mut reminder = Reminder::due_in(Duration::from_secs(0), "tea".to_string());
        assert!(reminder.is_due(now_unix()));
        reminder.state = State::Done;
        assert!(!reminder.is_due(now_unix()));
    }

    #[test]
    fn every_reminder_gets_an_id_of_its_own() {
        let first = Reminder::due_in(Duration::from_secs(0), "tea".to_string());
        let second = Reminder::due_in(Duration::from_secs(0), "tea".to_string());
        assert_ne!(first.id, second.id);
    }

    #[test]
    fn an_id_reads_back_the_way_it_was_written() {
        let id = Id::random();
        let written = id.to_string();
        assert_eq!(written.len(), 32);
        assert_eq!(Id::parse(&written), Some(id));
    }

    #[test]
    fn an_id_keeps_its_leading_zeros() {
        assert_eq!(Id(1).to_string(), format!("{}1", "0".repeat(31)));
        assert_eq!(Id::parse(&Id(1).to_string()), Some(Id(1)));
    }

    #[test]
    fn refuses_anything_that_is_not_an_id() {
        assert_eq!(Id::parse(""), None);
        assert_eq!(Id::parse("3"), None);
        assert_eq!(Id::parse(&"g".repeat(32)), None);
        assert_eq!(Id::parse(&"0".repeat(33)), None);
        assert_eq!(Id::parse(&format!("+{}", "0".repeat(31))), None);
    }

    fn schedule(input: &str) -> Option<Schedule> {
        parse_schedule_at(input, TEN, WEDNESDAY)
    }

    #[test]
    fn parses_daily_and_weekday_schedules() {
        assert_eq!(
            schedule("every day"),
            Some(Schedule {
                delay: Duration::from_secs(23 * 3600),
                repeat: Some(Repeat::Daily(at(9, 0))),
            })
        );
        assert_eq!(
            schedule("daily at 15:00"),
            Some(Schedule {
                delay: Duration::from_secs(5 * 3600),
                repeat: Some(Repeat::Daily(at(15, 0))),
            })
        );
        assert_eq!(
            schedule("every weekday at 9"),
            Some(Schedule {
                delay: Duration::from_secs(23 * 3600),
                repeat: Some(Repeat::Weekdays(at(9, 0))),
            })
        );
        assert_eq!(
            schedule("weekdays 14:30"),
            Some(Schedule {
                delay: Duration::from_secs(4 * 3600 + 30 * 60),
                repeat: Some(Repeat::Weekdays(at(14, 30))),
            })
        );
    }

    #[test]
    fn weekdays_skip_the_weekend() {
        const FRIDAY: u16 = 5;
        const SATURDAY: u16 = 6;
        const SUNDAY: u16 = 0;

        // Friday past 09:00 lands on Monday 09:00 (3 days - 1 hour).
        assert_eq!(
            parse_schedule_at("every weekday at 9", TEN, FRIDAY)
                .unwrap()
                .delay,
            Duration::from_secs(3 * 86400 - 3600)
        );
        // Friday before 09:00 stays on Friday.
        assert_eq!(
            parse_schedule_at("every weekday at 9", at(8, 0), FRIDAY)
                .unwrap()
                .delay,
            Duration::from_secs(3600)
        );
        // Saturday lands on Monday (2 days - 1 hour).
        assert_eq!(
            parse_schedule_at("every weekday at 9", TEN, SATURDAY)
                .unwrap()
                .delay,
            Duration::from_secs(2 * 86400 - 3600)
        );
        // Sunday lands on Monday (1 day - 1 hour).
        assert_eq!(
            parse_schedule_at("every weekday at 9", TEN, SUNDAY)
                .unwrap()
                .delay,
            Duration::from_secs(86400 - 3600)
        );
    }

    #[test]
    fn parses_weekly_and_interval_schedules() {
        assert_eq!(
            schedule("every friday at 15:00"),
            Some(Schedule {
                delay: Duration::from_secs(2 * 86400 + 5 * 3600),
                repeat: Some(Repeat::Weekly {
                    weekday: 5,
                    clock: at(15, 0),
                }),
            })
        );
        assert_eq!(
            schedule("every mon"),
            Some(Schedule {
                delay: Duration::from_secs(5 * 86400 - 3600),
                repeat: Some(Repeat::Weekly {
                    weekday: 1,
                    clock: at(9, 0),
                }),
            })
        );
        assert_eq!(
            schedule("every 2h"),
            Some(Schedule {
                delay: Duration::from_secs(7200),
                repeat: Some(Repeat::Every(7200)),
            })
        );
        assert_eq!(
            schedule("every 3 days"),
            Some(Schedule {
                delay: Duration::from_secs(3 * 86400),
                repeat: Some(Repeat::Every(3 * 86400)),
            })
        );
        assert_eq!(
            schedule("every hour"),
            Some(Schedule {
                delay: Duration::from_secs(3600),
                repeat: Some(Repeat::Every(3600)),
            })
        );
    }

    #[test]
    fn rejects_invalid_recurrences() {
        assert_eq!(schedule("every"), None);
        assert_eq!(schedule("every "), None);
        assert_eq!(schedule("every 0m"), None);
        assert_eq!(schedule("every in 2h"), None);
        assert_eq!(schedule("every day at 25:00"), None);
        assert_eq!(schedule("dailyish"), None);
        assert_eq!(schedule("weekdaysish"), None);
        assert_eq!(schedule("every someday"), None);
    }

    #[test]
    fn repeat_encodes_and_decodes_round_trip() {
        let cases = [
            Repeat::Every(1800),
            Repeat::Daily(at(9, 30)),
            Repeat::Weekdays(at(8, 0)),
            Repeat::Weekly {
                weekday: 5,
                clock: at(15, 0),
            },
        ];
        for repeat in cases {
            assert_eq!(Repeat::decode(&repeat.encode()), Some(repeat));
        }
        assert_eq!(Repeat::decode(""), None);
        assert_eq!(Repeat::decode("every:0"), None);
        assert_eq!(Repeat::decode("daily:25:00"), None);
        assert_eq!(Repeat::decode("weekly:nope:09:00"), None);
    }

    #[test]
    fn repeat_describes_itself_in_plain_words() {
        assert_eq!(Repeat::Every(7200).describe(), "every 2h");
        assert_eq!(Repeat::Every(5400).describe(), "every 1h 30m");
        assert_eq!(Repeat::Daily(at(9, 0)).describe(), "every day at 09:00");
        assert_eq!(
            Repeat::Weekdays(at(9, 30)).describe(),
            "every weekday at 09:30"
        );
        assert_eq!(
            Repeat::Weekly {
                weekday: 5,
                clock: at(15, 0),
            }
            .describe(),
            "every friday at 15:00"
        );
    }

    #[test]
    fn completing_a_recurring_reminder_reschedules_it_and_clears_snoozes() {
        let mut reminder = Reminder {
            id: Id::random(),
            due_unix: 1000,
            state: State::Pending,
            snoozes: 3,
            repeat: Some(Repeat::Daily(at(9, 0))),
            text: "standup".to_string(),
        };

        // Answered at 10:00 (overdue): next occurrence is tomorrow at 09:00 (23h from now).
        reminder.complete_at(1000 + 3600, TEN, WEDNESDAY);
        assert!(reminder.state == State::Pending);
        assert_eq!(reminder.snoozes, 0);
        assert_eq!(reminder.due_unix, 1000 + 3600 + 23 * 3600);
    }

    #[test]
    fn completing_a_recurring_reminder_early_skips_past_the_upcoming_slot() {
        // It is Wednesday 08:30, reminder is due Wednesday 09:00 (1800s from now).
        let now = 10_000;
        let mut reminder = Reminder {
            id: Id::random(),
            due_unix: now + 1800,
            state: State::Pending,
            snoozes: 1,
            repeat: Some(Repeat::Daily(at(9, 0))),
            text: "standup".to_string(),
        };

        reminder.complete_at(now, at(8, 30), WEDNESDAY);
        assert!(reminder.state == State::Pending);
        assert_eq!(reminder.snoozes, 0);
        // Should land on Thursday 09:00 (24h after Wednesday 09:00), not Wednesday 09:00 again.
        assert_eq!(reminder.due_unix, now + 1800 + 86400);
    }
}
