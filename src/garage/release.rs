use crate::garage::bus::codec::FRAME_LEN;

pub struct ButtonRelease {
    pub frame: [u8; FRAME_LEN],
    pub due_ms: u64,
}

impl ButtonRelease {
    pub fn after_press(frame: [u8; FRAME_LEN], now_ms: u64) -> Self {
        Self {
            frame,
            due_ms: now_ms + 150,
        }
    }

    pub fn retry(&mut self, now_ms: u64) {
        self.due_ms = now_ms + 100;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_bus_retries_the_same_release() {
        let frame = [0x55; FRAME_LEN];
        let mut release = ButtonRelease::after_press(frame, 10);
        assert_eq!(release.due_ms, 160);
        release.retry(260);
        assert_eq!(release.due_ms, 360);
        assert_eq!(release.frame, frame);
    }
}
