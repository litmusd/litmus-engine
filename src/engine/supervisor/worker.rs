//! In-process owner boundary. No supervisor reference or shared mutable actor handles.
use super::{ActorSlot, BotId, EngineConfig, Error, InputRoute, Registration};
use std::collections::{HashMap, hash_map::Entry};
use std::num::NonZeroU64;

pub(super) struct Creation {
    pub registration: Registration,
    pub accepted: bool,
}

pub(super) struct ResetReply {
    pub previous: InputRoute,
    pub output: super::RoutedOutput,
}

struct Owned {
    slot: ActorSlot,
    generation: NonZeroU64,
}

pub(super) struct Owners {
    workers: Vec<HashMap<BotId, Owned>>,
    #[cfg(test)]
    pub refuse_creation: bool,
    #[cfg(test)]
    pub refuse_retire: Option<BotId>,
    #[cfg(test)]
    pub stops: Vec<super::BotActionFrame>,
}

impl Owners {
    #[cfg(test)]
    pub fn loads(&self) -> Vec<usize> {
        self.workers.iter().map(HashMap::len).collect()
    }

    /// The harness is the downstream sink, never a socket writer.
    pub fn handoff(&mut self, frame: super::BotActionFrame) -> super::lifecycle::Stop {
        if !frame.has_movement
            || frame.forward != 0.0
            || frame.strafe != 0.0
            || frame.jump
            || frame.sneak
            || frame.sprint
        {
            return super::lifecycle::Stop::Failed(Error::OwnerFailure);
        }
        #[cfg(test)]
        self.stops.push(frame);
        super::lifecycle::Stop::HandedOff
    }

    pub fn new(config: &EngineConfig) -> Self {
        Self {
            workers: (0..config.worker_count()).map(|_| HashMap::new()).collect(),
            #[cfg(test)]
            refuse_creation: false,
            #[cfg(test)]
            refuse_retire: None,
            #[cfg(test)]
            stops: Vec::new(),
        }
    }

    pub fn create(&mut self, registration: Registration) -> Result<Creation, Error> {
        let worker = self
            .workers
            .get_mut(registration.worker.0)
            .ok_or(Error::OwnerFailure)?;
        let Entry::Vacant(entry) = worker.entry(registration.key.bot()) else {
            return Err(Error::OwnerFailure);
        };
        #[cfg(test)]
        if self.refuse_creation {
            return Ok(Creation {
                registration,
                accepted: false,
            });
        }
        entry.insert(Owned {
            slot: ActorSlot::new(registration.key),
            generation: NonZeroU64::MIN,
        });
        Ok(Creation {
            registration,
            accepted: true,
        })
    }

    pub fn slot(&self, target: Registration) -> Result<&ActorSlot, Error> {
        let owned = self
            .workers
            .get(target.worker.0)
            .and_then(|w| w.get(&target.key.bot()))
            .ok_or(Error::OwnerFailure)?;
        owned.slot.key().check(target.key).map_err(Error::Route)?;
        Ok(&owned.slot)
    }

    fn owned(&mut self, target: Registration) -> Result<&mut Owned, Error> {
        let owned = self
            .workers
            .get_mut(target.worker.0)
            .and_then(|w| w.get_mut(&target.key.bot()))
            .ok_or(Error::OwnerFailure)?;
        owned.slot.key().check(target.key).map_err(Error::Route)?;
        Ok(owned)
    }

    pub fn slot_mut(&mut self, target: Registration) -> Result<&mut ActorSlot, Error> {
        Ok(&mut self.owned(target)?.slot)
    }

    pub fn reset(&mut self, previous: InputRoute) -> Result<ResetReply, Error> {
        let owned = self.owned(previous.registration)?;
        if previous.generation != owned.generation {
            return Err(Error::StaleInput);
        }
        let next = previous
            .generation
            .checked_add(1)
            .ok_or(Error::IdentityExhausted)?;
        let output = owned
            .slot
            .reset(previous.registration.key)
            .map_err(Error::Route)?;
        owned.generation = next;
        Ok(ResetReply { previous, output })
    }

    pub fn retire(&mut self, route: InputRoute) -> Result<InputRoute, Error> {
        self.input(route)?;
        let bot = route.registration.key.bot();
        #[cfg(test)]
        if self.refuse_retire == Some(bot) {
            return Err(Error::OwnerFailure);
        }
        self.workers[route.registration.worker.0].remove(&bot);
        Ok(route)
    }

    pub fn input(&mut self, route: InputRoute) -> Result<&mut ActorSlot, Error> {
        let owned = self.owned(route.registration)?;
        if owned.generation != route.generation {
            return Err(Error::StaleInput);
        }
        Ok(&mut owned.slot)
    }
}
