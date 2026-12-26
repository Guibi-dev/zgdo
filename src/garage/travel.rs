use crate::garage::target::{DoorRequest, DoorState};

const TRAVEL_RANGE: core::ops::RangeInclusive<u32> = 2_000..=120_000;

#[derive(Default)]
pub struct DoorTravel {
    from: Option<(u8, u64)>,
    up_ms: Option<u32>,
    down_ms: Option<u32>,
}

impl DoorTravel {
    pub fn move_to_position(
        &self,
        state: DoorState,
        obstruction: Option<bool>,
        position: Option<u8>,
        target: u8,
    ) -> Option<(u8, DoorState, u64)> {
        let position = position?;
        if !(1..=99).contains(&target) || position == target {
            return None;
        }
        let (request, direction) = if target > position {
            (DoorRequest::Open, DoorState::Opening)
        } else {
            (DoorRequest::Close, DoorState::Closing)
        };
        let action = request.action(state, obstruction)?;
        let duration =
            u64::from(self.duration_ms(direction)?) * u64::from(target.abs_diff(position)) / 100;
        // Short moves could time out before the opener takes the press.
        (duration >= 1_000).then_some((action, direction, duration))
    }

    pub fn duration_ms(&self, direction: DoorState) -> Option<u32> {
        match direction {
            DoorState::Opening => self.up_ms,
            DoorState::Closing => self.down_ms,
            _ => None,
        }
    }

    pub fn from_record(record: [u8; 8]) -> Self {
        let [up @ .., a, b, c, d] = record;
        let duration = |bytes| {
            let ms = u32::from_le_bytes(bytes);
            TRAVEL_RANGE.contains(&ms).then_some(ms)
        };
        Self {
            from: None,
            up_ms: duration(up),
            down_ms: duration([a, b, c, d]),
        }
    }

    pub fn record(&self) -> [u8; 8] {
        let mut record = [0; 8];
        record[..4].copy_from_slice(&self.up_ms.unwrap_or(0).to_le_bytes());
        record[4..].copy_from_slice(&self.down_ms.unwrap_or(0).to_le_bytes());
        record
    }

    pub fn estimate(&self, state: Option<DoorState>, now_ms: u64) -> Option<u8> {
        let (start, since) = self.from?;
        let (total, opening) = match state? {
            DoorState::Opening => (self.up_ms?, true),
            DoorState::Closing => (self.down_ms?, false),
            _ => return None,
        };
        let elapsed = (now_ms - since).min(u64::from(total));
        let progress = (elapsed * 100 / u64::from(total)) as u8;
        let position = if opening {
            start.saturating_add(progress)
        } else {
            start.saturating_sub(progress)
        };
        Some(position.clamp(1, 99))
    }

    pub fn observe(
        &mut self,
        prior: Option<DoorState>,
        next: Option<DoorState>,
        position: Option<u8>,
        now_ms: u64,
    ) -> Option<u8> {
        use DoorState::*;
        let previous = self.estimate(prior, now_ms).or(position);
        if prior != next {
            if let Some((start, since)) = self.from
                && let Ok(elapsed) = u32::try_from(now_ms - since)
                && TRAVEL_RANGE.contains(&elapsed)
            {
                let duration = match (prior, next, start) {
                    (Some(Opening), Some(Open), 0) => Some(&mut self.up_ms),
                    (Some(Closing), Some(Closed), 100) => Some(&mut self.down_ms),
                    _ => None,
                };
                if let Some(duration) = duration
                    && duration.is_none_or(|old| old.abs_diff(elapsed) >= 500)
                {
                    *duration = Some(elapsed);
                }
            }
            self.from = if next.is_some_and(DoorState::moving) {
                previous.map(|start| (start, now_ms))
            } else {
                None
            };
        }
        match next {
            Some(Closed) => Some(0),
            Some(Open) => Some(100),
            Some(Stopped) => previous,
            _ => self.estimate(next, now_ms),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DoorState::*;

    #[test]
    fn partial_moves_use_the_calibrated_direction_and_require_a_safe_start() {
        let travel = DoorTravel::from_record([16, 39, 0, 0, 64, 31, 0, 0]);
        assert_eq!(
            travel.move_to_position(Closed, None, Some(0), 40),
            Some((1, Opening, 4_000))
        );
        assert_eq!(
            travel.move_to_position(Stopped, Some(false), Some(75), 25),
            Some((0, Closing, 4_000))
        );
        assert_eq!(travel.move_to_position(Stopped, None, Some(75), 25), None);
        assert_eq!(
            travel.move_to_position(Opening, Some(false), Some(20), 70),
            None
        );
        assert_eq!(travel.move_to_position(Stopped, None, Some(40), 45), None);
        assert_eq!(travel.move_to_position(Stopped, None, None, 45), None);
        assert_eq!(
            DoorTravel::default().move_to_position(Closed, None, Some(0), 40),
            None
        );
    }

    #[test]
    fn full_travel_calibrates_and_interrupted_travel_holds_its_position() {
        let mut travel = DoorTravel::default();
        assert_eq!(
            travel.observe(Some(Closed), Some(Opening), Some(0), 0),
            None
        );
        assert_eq!(
            travel.observe(Some(Opening), Some(Open), None, 10_000),
            Some(100)
        );
        travel.observe(Some(Open), Some(Closing), Some(100), 11_000);
        travel.observe(Some(Closing), Some(Closed), None, 19_000);

        let mut travel = DoorTravel::from_record(travel.record());
        travel.observe(Some(Closed), Some(Opening), Some(0), 20_000);
        assert_eq!(
            travel.observe(Some(Opening), Some(Stopped), None, 24_000),
            Some(40)
        );
        assert_eq!(
            travel.observe(Some(Stopped), Some(Stopped), Some(40), 27_000),
            Some(40)
        );
        travel.observe(Some(Stopped), Some(Closing), Some(40), 28_000);
        assert_eq!(travel.estimate(Some(Closing), 29_600), Some(20));
    }

    #[test]
    fn missing_status_invalidates_the_motion_start() {
        let mut travel = DoorTravel::from_record([16, 39, 0, 0, 16, 39, 0, 0]);
        travel.observe(Some(Closed), Some(Opening), Some(0), 0);
        assert_eq!(travel.estimate(Some(Opening), 15_000), Some(99));
        travel.observe(Some(Opening), None, Some(99), 16_000);
        assert_eq!(travel.observe(None, Some(Stopped), None, 17_000), None);
    }
}
