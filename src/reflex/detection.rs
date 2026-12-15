//! Fold the server's per-bot events into the next matching (or coalesced) state.
use std::collections::VecDeque;

use crate::ipc::proto::v1::{BotEventBatch, BotEventType, BotTickState};
use crate::operation::InterruptReason;

#[derive(Default)]
struct Signals {
    damage: bool,
    death: bool,
    respawn: bool,
}

#[derive(Default)]
pub(super) struct Detector {
    events: VecDeque<(u64, Signals)>,
    last_tick: Option<u64>,
    last_health: f32,
    last_hurt: i32,
    dimension: String,
    dead: bool,
}

impl Detector {
    pub fn push(&mut self, batch: &BotEventBatch) {
        if self.last_tick.is_some_and(|tick| batch.server_tick <= tick) {
            return;
        }
        let mut signals = Signals::default();
        for event in &batch.events {
            match BotEventType::try_from(event.r#type) {
                Ok(BotEventType::BotEventDamageTaken) => signals.damage = true,
                Ok(BotEventType::BotEventDeath) => signals.death = true,
                Ok(BotEventType::BotEventRespawn) => signals.respawn = true,
                _ => {}
            }
        }
        if signals.damage || signals.death || signals.respawn {
            // Server pushes are ordered. Only keep signals, never event payloads.
            self.events.push_back((batch.server_tick, signals));
        }
    }

    pub fn stale(&self, tick: u64) -> bool {
        self.last_tick.is_some_and(|last| tick <= last)
    }

    pub fn detect(&mut self, state: &BotTickState) -> Option<InterruptReason> {
        let mut signals = Signals::default();
        while let Some((_, batch)) = self
            .events
            .pop_front_if(|(tick, _)| *tick <= state.server_tick)
        {
            signals.damage |= batch.damage;
            signals.death |= batch.death;
            signals.respawn |= batch.respawn;
        }
        let changed = self.last_tick.is_some() && self.dimension != state.dimension;
        let died = !self.dead && (signals.death || !state.is_alive);
        let respawned = signals.respawn || (self.dead && state.is_alive);
        let damaged = signals.damage
            || (self.last_tick.is_some()
                && !self.dead
                && (state.health < self.last_health || state.hurt_time > self.last_hurt));
        self.dimension.clone_from(&state.dimension);
        self.last_health = state.health;
        self.last_hurt = state.hurt_time;
        self.last_tick = Some(state.server_tick);
        self.dead = !state.is_alive;

        use InterruptReason::*;
        if died {
            Some(Death)
        } else if changed {
            Some(DimensionChanged)
        } else if respawned {
            Some(Respawned)
        } else if self.dead {
            None
        } else if state.in_lava {
            Some(InLava)
        } else if state.in_water && state.air <= super::LOW_AIR {
            Some(LowAir)
        } else if damaged {
            Some(DamageTaken)
        } else {
            None
        }
    }
}
