/// How much simulation elapsed since the preceding fresh observation.
#[derive(Clone, Copy, Debug)]
pub enum Advancement {
    /// Count the entire server tick gap, even if intermediate states were coalesced.
    Realtime,
    Frozen,
    /// One simulated step, regardless of the server tick gap.
    Step,
}

#[derive(Default)]
pub(super) struct BotClock {
    last: Option<u64>,
    now: u64,
}

impl BotClock {
    /// MoveTo::start uses the admission observation's raw server tick as its origin.
    pub fn anchor(&mut self, admission_tick: u64) {
        self.now = admission_tick;
    }

    /// None means stale. Frozen observations are fresh but must not tick an operation.
    pub fn observe(&mut self, tick: u64, mode: Advancement) -> Option<u64> {
        if self.last.is_some_and(|last| tick <= last) {
            return None;
        }
        let Some(previous) = self.last.replace(tick) else {
            return Some(self.now);
        };
        self.now += match mode {
            Advancement::Realtime => tick - previous,
            Advancement::Frozen => 0,
            Advancement::Step => 1,
        };
        Some(self.now)
    }
}
