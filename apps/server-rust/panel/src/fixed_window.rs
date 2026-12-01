use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

pub(crate) struct FixedWindow {
    state: Mutex<(Instant, u32)>,
    limit: u32,
    interval: Duration,
}

impl FixedWindow {
    pub(crate) fn new(limit: u32, interval: Duration) -> Self {
        Self {
            state: Mutex::new((Instant::now(), 0)),
            limit,
            interval,
        }
    }

    pub(crate) fn take(&self) -> Result<(), u64> {
        let mut state = self.state.lock().unwrap();
        let elapsed = state.0.elapsed();
        if elapsed >= self.interval {
            *state = (Instant::now(), 0);
        } else if state.1 >= self.limit {
            let remaining = self.interval - elapsed;
            return Err(remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0));
        }
        state.1 += 1;
        Ok(())
    }
}
