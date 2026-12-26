#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoorState {
    Open,
    Closed,
    Stopped,
    Opening,
    Closing,
}

impl DoorState {
    pub fn from_status(argument: u8) -> Option<Self> {
        match argument {
            1 => Some(Self::Open),
            2 => Some(Self::Closed),
            3 => Some(Self::Stopped),
            4 => Some(Self::Opening),
            5 => Some(Self::Closing),
            _ => None,
        }
    }

    pub fn moving(self) -> bool {
        matches!(self, Self::Opening | Self::Closing)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoorRequest {
    Open,
    Close,
    Stop,
    Toggle,
    Position(u8),
    StopAt(DoorState),
}

impl DoorRequest {
    pub fn can_use_observed_state(
        self,
        state: Option<DoorState>,
        position: Option<u8>,
        recent: bool,
        moving_press: bool,
    ) -> bool {
        match (self, state) {
            (Self::Stop, _) if moving_press => true,
            (_, None) => false,
            (Self::Close, Some(DoorState::Open | DoorState::Stopped))
            | (Self::Toggle, Some(DoorState::Open))
            | (Self::StopAt(_), _) => recent,
            (Self::Position(target), _) => recent || position.is_some_and(|at| at <= target),
            _ => true,
        }
    }

    pub fn continues_to_endpoint(self, state: DoorState) -> bool {
        matches!(
            (self, state),
            (Self::Open, DoorState::Opening) | (Self::Close, DoorState::Closing)
        )
    }

    pub fn action(self, state: DoorState, obstruction: Option<bool>) -> Option<u8> {
        use DoorState::*;
        match (self, state) {
            (Self::Open, Closed | Stopped) | (Self::Toggle, Closed) => Some(1),
            (Self::Close, Open | Stopped) | (Self::Toggle, Open) if obstruction == Some(false) => {
                Some(0)
            }
            (Self::Stop | Self::Toggle, Opening | Closing) => Some(3),
            (Self::StopAt(direction), Opening | Closing) if state == direction => Some(3),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DoorAnswer {
    Opening,
    Closing,
    Stopping,
}

impl DoorAnswer {
    pub fn direction(self) -> Option<DoorState> {
        match self {
            Self::Opening => Some(DoorState::Opening),
            Self::Closing => Some(DoorState::Closing),
            Self::Stopping => None,
        }
    }

    pub fn after_action(action: u8) -> Option<Self> {
        match action {
            0 => Some(Self::Closing),
            1 => Some(Self::Opening),
            3 => Some(Self::Stopping),
            _ => None,
        }
    }

    pub const fn wait_ms(self) -> u64 {
        match self {
            Self::Stopping => 3_000,
            _ => 2_500,
        }
    }

    pub fn accepts(self, state: DoorState, before: Option<DoorState>) -> bool {
        match self {
            Self::Opening => matches!(state, DoorState::Opening | DoorState::Open),
            Self::Closing => matches!(state, DoorState::Closing | DoorState::Closed),
            Self::Stopping => !state.moving() && Some(state) != before,
        }
    }
}

pub struct PendingDoor<T> {
    pub command: T,
    pub deadline_ms: u64,
    queried: bool,
}

impl<T> PendingDoor<T> {
    pub fn new(command: T, deadline_ms: u64) -> Self {
        Self {
            command,
            deadline_ms,
            queried: false,
        }
    }

    pub fn queried(&mut self) {
        self.queried = true;
    }

    pub fn expired(&self, now_ms: u64) -> bool {
        now_ms >= self.deadline_ms
    }

    pub fn accepts_status(&self, now_ms: u64) -> bool {
        self.queried && !self.expired(now_ms)
    }
}

pub fn obstructed(bus: Option<bool>, beam: Option<bool>) -> Option<bool> {
    if bus == Some(true) || beam == Some(true) {
        Some(true)
    } else {
        beam.or(bus)
    }
}

#[derive(Default)]
pub struct DoorFeedback {
    pub position: Option<u8>,
    failures: u32,
}

impl DoorFeedback {
    pub fn observe(&mut self, position: Option<u8>, failures: u32) -> Option<u8> {
        self.position = position.or(self.position);
        let failed = self.failures != failures;
        self.failures = failures;
        if failed { self.position } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_reported_state_selects_the_expected_operations() {
        use DoorRequest::{Close, Stop, Toggle};
        use DoorState::*;
        let cases = [
            (1, Open, [None, Some(0), None, Some(0)]),
            (2, Closed, [Some(1), None, None, Some(1)]),
            (3, Stopped, [Some(1), Some(0), None, None]),
            (4, Opening, [None, None, Some(3), Some(3)]),
            (5, Closing, [None, None, Some(3), Some(3)]),
        ];
        for (argument, state, expected) in cases {
            assert_eq!(DoorState::from_status(argument), Some(state));
            assert_eq!(
                [DoorRequest::Open, Close, Stop, Toggle]
                    .map(|request| request.action(state, Some(false))),
                expected,
            );
        }
        assert_eq!(DoorState::from_status(0), None);
        assert_eq!(DoorState::from_status(15), None);
    }

    #[test]
    fn post_command_status_has_to_match_the_sent_action() {
        use DoorState::*;
        let open = DoorAnswer::after_action(1).unwrap();
        assert!(open.accepts(Opening, None) && open.accepts(Open, None));
        assert!(!open.accepts(Closed, None) && !open.accepts(Closing, None));
        let close = DoorAnswer::after_action(0).unwrap();
        assert!(close.accepts(Closing, None) && close.accepts(Closed, None));
        assert!(!close.accepts(Open, None) && !close.accepts(Opening, None));
        let stop = DoorAnswer::after_action(3).unwrap();
        assert!(stop.accepts(Stopped, None) && stop.accepts(Closed, None));
        assert!(!stop.accepts(Opening, None) && !stop.accepts(Closing, None));
        assert!(!stop.accepts(Closed, Some(Closed)));
        assert!(stop.accepts(Stopped, Some(Closed)));
        assert_eq!(stop.wait_ms(), 3_000);
    }

    #[test]
    fn failed_request_repeats_the_last_position_once_even_if_status_is_lost() {
        let mut feedback = DoorFeedback::default();
        assert_eq!(feedback.observe(Some(0), 0), None);
        assert_eq!(feedback.observe(None, 1), Some(0));
        assert_eq!(feedback.observe(None, 1), None);
        assert_eq!(feedback.observe(Some(40), 2), Some(40));
        assert_eq!(DoorFeedback::default().observe(None, 1), None);
    }

    #[test]
    fn command_requires_a_query_and_expires_at_its_deadline() {
        let mut pending = PendingDoor::new(DoorRequest::Close, 2_000);
        assert!(!pending.accepts_status(1));
        pending.queried();
        assert!(pending.accepts_status(1_999));
        assert!(!pending.accepts_status(2_000));
    }

    #[test]
    fn known_state_allows_an_explicit_open_without_a_status_round_trip() {
        use DoorRequest::*;
        let closed = Some(DoorState::Closed);
        let open = Some(DoorState::Open);
        assert!(Open.can_use_observed_state(closed, Some(0), false, false));
        assert!(Toggle.can_use_observed_state(closed, Some(0), false, false));
        assert!(!Open.can_use_observed_state(None, None, false, false));
        assert!(!Close.can_use_observed_state(open, Some(100), false, false));
        assert!(!Toggle.can_use_observed_state(open, Some(100), false, false));
        assert!(Close.can_use_observed_state(open, Some(100), true, false));
        assert!(Stop.can_use_observed_state(closed, Some(0), false, true));
        assert!(!StopAt(DoorState::Opening).can_use_observed_state(closed, Some(0), false, true));
        assert!(Position(50).can_use_observed_state(closed, Some(0), false, false));
        assert!(!Position(50).can_use_observed_state(open, Some(100), false, false));
    }

    #[test]
    fn asking_for_the_endpoint_while_moving_cancels_only_the_matching_target() {
        use DoorState::*;
        assert!(DoorRequest::Open.continues_to_endpoint(Opening));
        assert!(DoorRequest::Close.continues_to_endpoint(Closing));
        assert!(!DoorRequest::Open.continues_to_endpoint(Closing));
        assert!(!DoorRequest::Close.continues_to_endpoint(Opening));
        assert!(!DoorRequest::Stop.continues_to_endpoint(Opening));
    }

    #[test]
    fn motion_commands_require_the_expected_door_state() {
        use DoorState::*;
        assert_eq!(DoorRequest::Open.action(Closed, None), Some(1));
        assert_eq!(DoorRequest::Open.action(Closing, Some(false)), None);
        assert_eq!(DoorRequest::Close.action(Opening, Some(false)), None);
        assert_eq!(DoorRequest::Stop.action(Closing, Some(true)), Some(3));
        assert_eq!(DoorRequest::Stop.action(Closed, None), None);
        assert_eq!(DoorRequest::Toggle.action(Stopped, Some(false)), None);
        assert_eq!(DoorRequest::Toggle.action(Opening, None), Some(3));
    }

    #[test]
    fn timed_stop_does_not_act_after_arrival_or_a_reversal() {
        use DoorState::*;
        let stop = DoorRequest::StopAt(Closing);
        assert_eq!(stop.action(Closing, Some(true)), Some(3));
        for state in [Closed, Open, Stopped, Opening] {
            assert_eq!(stop.action(state, Some(false)), None);
        }
    }

    #[test]
    fn closing_requires_confirmed_clearance() {
        for state in [DoorState::Open, DoorState::Stopped] {
            assert_eq!(DoorRequest::Close.action(state, None), None);
            assert_eq!(DoorRequest::Close.action(state, Some(true)), None);
            assert_eq!(DoorRequest::Close.action(state, Some(false)), Some(0));
        }
        assert_eq!(DoorRequest::Toggle.action(DoorState::Open, None), None);
    }

    #[test]
    fn close_requires_a_clear_observation_without_a_conflicting_obstruction() {
        for bus in [None, Some(false), Some(true)] {
            assert_eq!(obstructed(bus, Some(true)), Some(true));
            assert_eq!(obstructed(bus, None), bus);
        }
        assert_eq!(obstructed(Some(true), Some(false)), Some(true));
        assert_eq!(obstructed(None, Some(false)), Some(false));
    }
}
