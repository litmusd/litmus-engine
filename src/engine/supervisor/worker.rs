//! In-process owner boundary. No supervisor reference or shared mutable actor handles.
use super::{ActorSlot, BotId, EngineConfig, Error, InputRoute, Registration};
use std::collections::{HashMap, hash_map::Entry};
use std::num::NonZeroU64;

pub(super) struct Creation {
    pub registration: Registration,
    pub accepted: bool,
}

struct Owned {
    slot: ActorSlot,
    generation: NonZeroU64,
}

pub(super) struct Owners {
    workers: Vec<HashMap<BotId, Owned>>,
    #[cfg(test)]
    pub refuse_creation: bool,
}

impl Owners {
    pub fn new(config: &EngineConfig) -> Self {
        Self {
            workers: (0..config.worker_count()).map(|_| HashMap::new()).collect(),
            #[cfg(test)]
            refuse_creation: false,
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

    pub fn input(&mut self, route: InputRoute) -> Result<&mut ActorSlot, Error> {
        let owned = self.owned(route.registration)?;
        if owned.generation != route.generation {
            return Err(Error::StaleInput);
        }
        Ok(&mut owned.slot)
    }
}
