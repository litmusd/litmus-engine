//! Single-writer lifecycle metadata. Actor storage belongs to the assigned owners.
mod lifecycle;
mod registry;
mod session;
#[cfg(test)]
mod tests;
mod worker;

use super::{
    ActorCommand, ActorKey, CommandError, DecisionToken, EngineConfig, RouteError, Routed,
    SessionId, StateInput,
    identity::IdentityIssuer,
    output::{DispatchError, PendingControl, RoutedOutput},
    slot::{ActorSlot, CommandReply},
};
use crate::ipc::proto::v1::{BotActionFrame, BotEventBatch};
use crate::runtime::{BotId, WorldView};
use registry::Registry;
use worker::Owners;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WorkerId(usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Registration {
    key: ActorKey,
    worker: WorkerId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lifecycle {
    Creating,
    AwaitingObservation,
    Active,
    Suspended,
    Removing,
}

#[derive(Debug, PartialEq, Eq)]
enum Error {
    NotRunning,
    NoActiveSession,
    AlreadyRegistered,
    UnknownBot,
    Route(RouteError),
    InvalidTransition,
    OwnerFailure,
    IdentityExhausted,
    StaleReply,
    AwaitingObservation,
    Suspended,
    TransitionInProgress,
    Command(CommandError),
    Dispatch(DispatchError),
    StaleInput,
}

/// Capture at ingress, before any buffering. An actor reset invalidates old observations
/// even though the lifetime is unchanged and the actor clock has forgotten its baseline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InputRoute {
    registration: Registration,
    generation: std::num::NonZeroU64,
}

struct Supervisor {
    ids: IdentityIssuer,
    session: SessionId,
    state: session::State,
    registry: Registry,
}

impl Supervisor {
    fn new(config: &EngineConfig) -> Result<Self, Error> {
        let mut ids = IdentityIssuer::default();
        let session = ids.session().map_err(|_| Error::IdentityExhausted)?;
        Ok(Self {
            ids,
            session,
            state: session::State::Running,
            registry: Registry::new(config),
        })
    }

    fn register(&mut self, owners: &mut Owners, bot: BotId) -> Result<Registration, Error> {
        self.admit()?;
        if self.registry.lookup(bot).is_some() {
            return Err(Error::AlreadyRegistered);
        }
        let key = self
            .ids
            .actor(self.session, bot)
            .map_err(|_| Error::IdentityExhausted)?;
        let registration = self.registry.reserve(key)?;
        // Only a definitive refusal permits rollback. Unknown outcomes stay reserved.
        let reply = owners.create(registration)?;
        self.created(reply)?;
        Ok(registration)
    }

    fn created(&mut self, reply: worker::Creation) -> Result<(), Error> {
        let record = self.registry.checked(reply.registration.key)?;
        if record.registration != reply.registration || record.state != Lifecycle::Creating {
            return Err(Error::StaleReply);
        }
        if !reply.accepted {
            self.registry
                .release(reply.registration.key, Lifecycle::Creating)?;
            return Err(Error::OwnerFailure);
        }
        self.registry.transition(
            reply.registration.key,
            Lifecycle::Creating,
            Lifecycle::AwaitingObservation,
        )
    }

    fn route(&self, key: ActorKey, observation: bool) -> Result<InputRoute, Error> {
        self.admit()?;
        let record = self.registry.checked(key)?;
        match record.state {
            Lifecycle::Active => (),
            Lifecycle::AwaitingObservation if observation => (),
            Lifecycle::AwaitingObservation => return Err(Error::AwaitingObservation),
            Lifecycle::Suspended => return Err(Error::Suspended),
            _ => return Err(Error::TransitionInProgress),
        }
        Ok(record.input_route())
    }

    fn decision(&self, owners: &Owners, key: ActorKey) -> Result<DecisionToken, Error> {
        Ok(owners
            .slot(self.route(key, false)?.registration)?
            .decision_token())
    }

    fn command(&self, owners: &mut Owners, cmd: ActorCommand) -> Result<CommandReply, Error> {
        use ActorCommand::*;
        let (Start(token, _) | Cancel(token, _) | Abort(token)) = &cmd;
        let route = self.route(token.actor(), false)?;
        owners
            .slot_mut(route.registration)?
            .command(cmd)
            .map_err(Error::Command)
    }

    fn input_owner<'a>(
        &self,
        owners: &'a mut Owners,
        route: InputRoute,
    ) -> Result<&'a mut ActorSlot, Error> {
        if self.route(route.registration.key, true)? != route {
            return Err(Error::StaleInput);
        }
        owners.input(route)
    }

    fn events(
        &self,
        owners: &mut Owners,
        route: InputRoute,
        batch: BotEventBatch,
    ) -> Result<(), Error> {
        self.input_owner(owners, route)?
            .ingest_events(Routed {
                key: route.registration.key,
                payload: batch,
            })
            .map_err(Error::Route)
    }

    fn observe(
        &mut self,
        owners: &mut Owners,
        route: InputRoute,
        state: StateInput,
        world: &WorldView<'_>,
    ) -> Result<RoutedOutput, Error> {
        self.advance(owners, route, state, |slot, input| {
            slot.tick_world(input, world)
        })
    }

    fn advance(
        &mut self,
        owners: &mut Owners,
        route: InputRoute,
        state: StateInput,
        tick: impl FnOnce(&mut ActorSlot, Routed<StateInput>) -> Result<RoutedOutput, RouteError>,
    ) -> Result<RoutedOutput, Error> {
        let key = route.registration.key;
        let slot = self.input_owner(owners, route)?;
        let output = tick(
            slot,
            Routed {
                key,
                payload: state,
            },
        )
        .map_err(Error::Route)?;
        // A first correctly scoped state after creation/reset establishes the clock baseline.
        if self.registry.checked(key)?.state == Lifecycle::AwaitingObservation {
            self.registry
                .transition(key, Lifecycle::AwaitingObservation, Lifecycle::Active)?;
        }
        Ok(output)
    }

    fn dispatch(&self, owners: &Owners, pending: PendingControl) -> Result<BotActionFrame, Error> {
        let owner = owners.slot(self.route(pending.key(), false)?.registration)?;
        pending
            .validate_for_dispatch(Some(owner))
            .map_err(Error::Dispatch)
    }
}
