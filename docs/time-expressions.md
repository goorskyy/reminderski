# Time expressions

Relative: `in 40m`, `40m`, `1h30m`, `2 days 3 hours`. The leading `in` is optional.

Absolute: `at 15:00`, `at 3pm`, `at 3:30 pm`, `at 9`, `today at 18:00`, `tomorrow`,
`tomorrow at 9:30`. A clock time that has already passed means tomorrow, and a bare `tomorrow`
means 09:00.

By day name: `friday`, `fri`, `monday 14`, `friday at 3pm`, `next tuesday`. A day name means the
next one to come round, which is today only when the time has not yet passed, and a bare one
means 09:00. Writing `next` in front rules today out, so on a Wednesday `next friday` is the same
Friday as `friday`.

Recurring: `every day`, `every day at 9:30`, `daily at 18:00`, `every weekday at 9`, `weekdays`,
`every friday at 15:00`, `every 30m`, `every 2h`, `every 3 days`, `every hour`. Marking a
recurring reminder done moves it to its next occurrence and resets its snooze count; delete it
from the dashboard (or edit it to a one-off time) to stop it.
