use crate::garage::bus::codec::FRAME_LEN;

const STATUS_WATCHDOG_MS: u64 = 6 * 60 * 1_000;
const WATCHDOG_POLL_MS: u64 = 60 * 1_000;

pub struct IdleStatusPoll {
    pub next_ms: u64,
    watchdog_start_ms: u64,
    startup_until_ms: u64,
    delay_ms: u64,
    tries: u8,
}

impl IdleStatusPoll {
    pub fn new(now_ms: u64) -> Self {
        Self {
            next_ms: now_ms,
            watchdog_start_ms: now_ms,
            startup_until_ms: now_ms + 30_000,
            delay_ms: 500,
            tries: 0,
        }
    }

    pub fn received(&mut self, now_ms: u64) {
        self.startup_until_ms = 0;
        self.next_ms = self.watchdog_after(now_ms);
    }

    pub fn polled(&mut self, now_ms: u64) {
        if self.startup_until_ms != 0 && now_ms <= self.startup_until_ms {
            if self.tries.is_multiple_of(3) {
                self.delay_ms += self.delay_ms / 2;
            }
            self.tries += 1;
            self.next_ms = now_ms + self.delay_ms;
        } else if self.startup_until_ms != 0 {
            self.startup_until_ms = 0;
            self.next_ms = self.watchdog_after(self.watchdog_start_ms);
        } else {
            self.next_ms = self.watchdog_after(now_ms);
        }
    }

    fn watchdog_after(&self, last_ms: u64) -> u64 {
        // ratgdo checks once per minute and only queries after strictly more than six minutes.
        let threshold_ms = last_ms - self.watchdog_start_ms + STATUS_WATCHDOG_MS;
        self.watchdog_start_ms + (threshold_ms / WATCHDOG_POLL_MS + 1) * WATCHDOG_POLL_MS
    }
}

pub fn new_wall_light_frame(
    last: &mut Option<([u8; FRAME_LEN], u64)>,
    frame: [u8; FRAME_LEN],
    now_ms: u64,
) -> bool {
    let repeated = last.is_some_and(|(previous, at)| previous == frame && now_ms - at < 500);
    *last = Some((frame, now_ms));
    !repeated
}

pub fn bus_has_been_quiet(quiet_since: &mut Option<u64>, now_us: u64, active: bool) -> bool {
    if active {
        *quiet_since = None;
        return false;
    }
    now_us - *quiet_since.get_or_insert(now_us) >= 1_300
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_status_polls_back_off_and_spontaneous_status_postpones_the_watchdog() {
        let mut poll = IdleStatusPoll::new(100);
        assert_eq!(poll.next_ms, 100);
        let mut delays = std::vec::Vec::new();
        while poll.next_ms <= 30_100 {
            let now = poll.next_ms;
            poll.polled(now);
            delays.push(poll.next_ms - now);
        }
        assert_eq!(&delays[..4], &[750, 750, 750, 1125]);
        assert_eq!(poll.next_ms, 35_453);
        let now = poll.next_ms;
        poll.polled(now);
        assert_eq!(poll.next_ms, 420_100);
        poll.polled(420_100);
        assert_eq!(poll.next_ms, 840_100);
        let mut poll = IdleStatusPoll::new(100);
        poll.received(300_000);
        assert_eq!(poll.next_ms, 660_100);
        poll.received(600_100);
        assert_eq!(poll.next_ms, 1_020_100);
    }

    #[test]
    fn wall_light_repeats_do_not_hide_distinct_presses() {
        let mut last = None;
        let first = [1; FRAME_LEN];
        let second = [2; FRAME_LEN];
        assert!(new_wall_light_frame(&mut last, first, 0));
        assert!(!new_wall_light_frame(&mut last, first, 25));
        assert!(new_wall_light_frame(&mut last, second, 50));
        assert!(!new_wall_light_frame(&mut last, second, 75));
        assert!(new_wall_light_frame(&mut last, second, 575));
    }

    #[test]
    fn quiet_window_restarts_after_activity_between_checks() {
        let mut quiet_since = None;
        assert!(!bus_has_been_quiet(&mut quiet_since, 0, false));
        assert!(!bus_has_been_quiet(&mut quiet_since, 1_299, false));
        assert!(!bus_has_been_quiet(&mut quiet_since, 1_300, true));
        assert!(!bus_has_been_quiet(&mut quiet_since, 1_352, false));
        assert!(!bus_has_been_quiet(&mut quiet_since, 2_651, false));
        assert!(bus_has_been_quiet(&mut quiet_since, 2_652, false));
    }
}
