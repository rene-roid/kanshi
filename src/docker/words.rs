//! Says what state a container is in the way `docker ps` does.
//!
//! Asking the daemon for that text means listing every container, which is by
//! far the most expensive question it can be asked. Everything the text is
//! made of comes with a container's own details, which only have to be read
//! when it changes.

use super::State;

impl State {
    /// `docker ps`'s STATUS column.
    pub fn status(&self, now: i64) -> String {
        let since = |t: Option<i64>| duration((now - t.unwrap_or(now)).max(0));
        match self.status.as_str() {
            "running" => match self.health() {
                Some(h) => format!("Up {} ({h})", since(self.started())),
                None => format!("Up {}", since(self.started())),
            },
            "paused" => format!("Up {} (Paused)", since(self.started())),
            "restarting" => format!("Restarting ({}) {} ago", self.exit_code, since(self.finished())),
            "removing" => "Removal In Progress".into(),
            "dead" => "Dead".into(),
            "created" => "Created".into(),
            _ => match self.finished() {
                Some(t) => format!("Exited ({}) {} ago", self.exit_code, since(Some(t))),
                None => String::new(),
            },
        }
    }

    /// The outcome of the health check, for a running container that has one.
    pub fn health(&self) -> Option<&'static str> {
        if self.status != "running" {
            return None;
        }
        match self.health.as_ref()?.status.as_str() {
            "healthy" => Some("healthy"),
            "unhealthy" => Some("unhealthy"),
            "starting" => Some("health: starting"),
            _ => None,
        }
    }

    fn started(&self) -> Option<i64> {
        parse_time(&self.started_at)
    }
    fn finished(&self) -> Option<i64> {
        parse_time(&self.finished_at)
    }
}

/// Docker's own rounding: "About an hour", "3 weeks".
fn duration(secs: i64) -> String {
    let (minutes, hours) = (secs / 60, (secs + 1800) / 3600);
    match () {
        _ if secs < 1 => "Less than a second".into(),
        _ if secs == 1 => "1 second".into(),
        _ if secs < 60 => format!("{secs} seconds"),
        _ if minutes == 1 => "About a minute".into(),
        _ if minutes < 60 => format!("{minutes} minutes"),
        _ if hours == 1 => "About an hour".into(),
        _ if hours < 48 => format!("{hours} hours"),
        _ if hours < 24 * 7 * 2 => format!("{} days", hours / 24),
        _ if hours < 24 * 30 * 2 => format!("{} weeks", hours / 24 / 7),
        _ if hours < 24 * 365 * 2 => format!("{} months", hours / 24 / 30),
        _ => format!("{} years", secs / 3600 / 24 / 365),
    }
}

/// Unix seconds of a time such as "2026-11-28T21:19:03.462991296Z". None for
/// Docker's "never", which is the year 1.
fn parse_time(s: &str) -> Option<i64> {
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    if y < 1970 {
        return None;
    }
    // Days since 1970, counting years from March so the leap day comes last.
    let (y, m) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + d - 1 - 719_468;
    Some(days * 86_400 + n(11..13)? * 3600 + n(14..16)? * 60 + n(17..19)?)
}

#[cfg(test)]
mod tests {
    use super::super::Health;
    use super::*;

    #[test]
    fn durations_read_like_dockers() {
        for (secs, want) in [
            (0, "Less than a second"),
            (1, "1 second"),
            (59, "59 seconds"),
            (119, "About a minute"),
            (120, "2 minutes"),
            (3599, "59 minutes"),
            (3600, "About an hour"),
            (5399, "About an hour"),
            (5400, "2 hours"),
            (47 * 3600, "47 hours"),
            (48 * 3600, "2 days"),
            (14 * 86400, "2 weeks"),
            (60 * 86400, "2 months"),
            (800 * 86400, "2 years"),
        ] {
            assert_eq!(duration(secs), want, "{secs}");
        }
    }

    #[test]
    fn times_parse() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2024-02-29T12:30:15.123456789Z"), Some(1709209815));
        assert_eq!(parse_time("2026-12-24T11:31:24Z"), Some(1798111884));
        assert_eq!(parse_time("0001-01-01T00:00:00Z"), None);
        assert_eq!(parse_time(""), None);
    }

    #[test]
    fn states_read_like_docker_ps() {
        let state = |status: &str, health: &str| State {
            status: status.into(),
            exit_code: 137,
            started_at: "2024-01-01T00:00:00Z".into(),
            finished_at: "2024-01-01T02:00:00Z".into(),
            health: (!health.is_empty()).then(|| Health { status: health.into(), failing_streak: 0 }),
            ..State::default()
        };
        let now = parse_time("2024-01-01T05:00:00Z").unwrap();
        for (s, want) in [
            (state("running", ""), "Up 5 hours"),
            (state("running", "none"), "Up 5 hours"),
            (state("running", "healthy"), "Up 5 hours (healthy)"),
            (state("running", "starting"), "Up 5 hours (health: starting)"),
            (state("paused", "healthy"), "Up 5 hours (Paused)"),
            (state("restarting", ""), "Restarting (137) 3 hours ago"),
            (state("exited", "unhealthy"), "Exited (137) 3 hours ago"),
            (state("created", ""), "Created"),
            (state("dead", ""), "Dead"),
        ] {
            assert_eq!(s.status(now), want);
        }
        assert_eq!(state("exited", "unhealthy").health(), None);
    }
}
