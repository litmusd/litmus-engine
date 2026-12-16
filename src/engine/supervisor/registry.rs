use super::{ActorKey, Error, Lifecycle, Registration, WorkerId};
use crate::runtime::BotId;
use std::collections::HashMap;

pub(super) struct Record {
    pub registration: Registration,
    pub state: Lifecycle,
    pub generation: std::num::NonZeroU64,
}

impl Record {
    pub fn input_route(&self) -> super::InputRoute {
        super::InputRoute {
            registration: self.registration,
            generation: self.generation,
        }
    }
}

pub(super) struct Registry {
    records: HashMap<BotId, Record>,
    // Reservations count until confirmed retirement or definitive creation failure.
    loads: Vec<usize>,
}

impl Registry {
    pub fn new(config: &crate::engine::EngineConfig) -> Self {
        Self {
            records: HashMap::new(),
            loads: vec![0; config.worker_count()],
        }
    }

    pub fn lookup(&self, bot: BotId) -> Option<&Record> {
        self.records.get(&bot)
    }

    pub fn keys(&self) -> Vec<ActorKey> {
        let mut keys: Vec<_> = self.records.values().map(|r| r.registration.key).collect();
        keys.sort_unstable_by_key(|key| key.bot().0);
        keys
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    #[cfg(test)]
    pub fn loads(&self) -> &[usize] {
        &self.loads
    }

    pub fn checked(&self, key: ActorKey) -> Result<&Record, Error> {
        let record = self.lookup(key.bot()).ok_or(Error::UnknownBot)?;
        record.registration.key.check(key).map_err(Error::Route)?;
        Ok(record)
    }

    pub fn reserve(&mut self, key: ActorKey) -> Result<Registration, Error> {
        if self.records.contains_key(&key.bot()) {
            return Err(Error::AlreadyRegistered);
        }
        let (index, load) = self
            .loads
            .iter_mut()
            .enumerate()
            .min_by_key(|(_, n)| **n)
            .expect("validated worker count");
        *load += 1;
        let registration = Registration {
            key,
            worker: WorkerId(index),
        };
        self.records.insert(
            key.bot(),
            Record {
                registration,
                state: Lifecycle::Creating,
                generation: std::num::NonZeroU64::MIN,
            },
        );
        Ok(registration)
    }

    pub fn transition(
        &mut self,
        key: ActorKey,
        from: Lifecycle,
        to: Lifecycle,
    ) -> Result<(), Error> {
        let record = self.records.get_mut(&key.bot()).ok_or(Error::UnknownBot)?;
        record.registration.key.check(key).map_err(Error::Route)?;
        if record.state != from {
            return Err(Error::InvalidTransition);
        }
        record.state = to;
        Ok(())
    }

    pub fn acknowledge_reset(
        &mut self,
        previous: super::InputRoute,
        to: Lifecycle,
    ) -> Result<(), Error> {
        let key = previous.registration.key;
        let record = self.records.get_mut(&key.bot()).ok_or(Error::UnknownBot)?;
        if record.input_route() != previous
            || matches!(record.state, Lifecycle::Creating | Lifecycle::Removing)
        {
            return Err(Error::StaleReply);
        }
        record.generation = previous
            .generation
            .checked_add(1)
            .ok_or(Error::IdentityExhausted)?;
        record.state = to;
        Ok(())
    }

    pub fn release(&mut self, key: ActorKey, expected: Lifecycle) -> Result<(), Error> {
        let record = self.checked(key)?;
        if record.state != expected
            || !matches!(expected, Lifecycle::Creating | Lifecycle::Removing)
        {
            return Err(Error::InvalidTransition);
        }
        let index = record.registration.worker.0;
        let load = &mut self.loads[index];
        *load = load.checked_sub(1).ok_or(Error::OwnerFailure)?;
        self.records.remove(&key.bot());
        Ok(())
    }
}

#[test]
fn static_assignment_counts_reservations_and_releases_once() {
    use crate::engine::{EngineConfig, identity::IdentityIssuer};
    use Lifecycle::*;
    let mut ids = IdentityIssuer::default();
    let session = ids.session().unwrap();
    let mut registry = Registry::new(&EngineConfig::new(3, 1, 1).unwrap());
    let keys: Vec<_> = (1..=7)
        .map(|id| ids.actor(session, BotId(id)).unwrap())
        .collect();
    for (&key, worker) in keys.iter().zip([0, 1, 2, 0, 1, 2, 0]) {
        assert_eq!(registry.reserve(key).unwrap().worker, WorkerId(worker));
        assert_eq!(registry.reserve(key), Err(Error::AlreadyRegistered));
    }
    registry
        .transition(keys[0], Creating, AwaitingObservation)
        .unwrap();
    assert_eq!(
        registry.release(keys[0], Creating),
        Err(Error::InvalidTransition)
    );
    registry
        .transition(keys[0], AwaitingObservation, Removing)
        .unwrap();
    registry.release(keys[1], Creating).unwrap();
    assert_eq!(registry.release(keys[1], Creating), Err(Error::UnknownBot));
    let new = ids.actor(session, keys[1].bot()).unwrap();
    assert_eq!(registry.reserve(new).unwrap().worker, WorkerId(1));
    assert!(registry.release(keys[1], Creating).is_err());
    registry.release(keys[0], Removing).unwrap();
    assert_eq!(registry.loads, [2, 2, 2]);
    assert_eq!(
        registry.checked(keys[6]).unwrap().registration.worker,
        WorkerId(0)
    );
}
