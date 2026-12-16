use crate::runtime::{BotId, ControlEpoch, ExecutionId};
use std::num::NonZeroU64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionId(NonZeroU64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActorLifetime(NonZeroU64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActorKey {
    session: SessionId,
    bot: BotId,
    lifetime: ActorLifetime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteError {
    ObsoleteSession,
    WrongBot,
    ObsoleteActorLifetime,
    PayloadBotMismatch,
}

impl ActorKey {
    #[cfg(test)]
    pub(super) fn with_session(self, session: SessionId) -> Self {
        Self { session, ..self }
    }

    pub fn session(self) -> SessionId {
        self.session
    }
    pub fn bot(self) -> BotId {
        self.bot
    }
    pub fn lifetime(self) -> ActorLifetime {
        self.lifetime
    }

    pub fn check(self, incoming: Self) -> Result<(), RouteError> {
        if self.session != incoming.session {
            return Err(RouteError::ObsoleteSession);
        }
        if self.bot != incoming.bot {
            return Err(RouteError::WrongBot);
        }
        if self.lifetime != incoming.lifetime {
            return Err(RouteError::ObsoleteActorLifetime);
        }
        Ok(())
    }
}

/// No observation tick: ordinary observations do not revoke decisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecisionToken {
    pub(super) actor: ActorKey,
    pub(super) epoch: ControlEpoch,
}

impl DecisionToken {
    pub fn actor(self) -> ActorKey {
        self.actor
    }
    pub fn epoch(self) -> ControlEpoch {
        self.epoch
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionRef {
    pub(super) actor: ActorKey,
    pub(super) execution: ExecutionId,
}

impl ExecutionRef {
    pub fn actor(self) -> ActorKey {
        self.actor
    }
    pub fn execution(self) -> ExecutionId {
        self.execution
    }
}

// One issuer per engine, retained across session replacements. Supervisor-owned in 3.2.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Default)]
pub(super) struct IdentityIssuer {
    sessions: u64,
    lifetimes: u64,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
pub(super) struct IdentityExhausted;

#[cfg_attr(not(test), allow(dead_code))]
impl IdentityIssuer {
    fn next(last: &mut u64) -> Result<NonZeroU64, IdentityExhausted> {
        let id = last
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(IdentityExhausted)?;
        *last = id.get();
        Ok(id)
    }

    pub fn session(&mut self) -> Result<SessionId, IdentityExhausted> {
        Self::next(&mut self.sessions).map(SessionId)
    }

    pub fn actor(&mut self, session: SessionId, bot: BotId) -> Result<ActorKey, IdentityExhausted> {
        Ok(ActorKey {
            session,
            bot,
            lifetime: ActorLifetime(Self::next(&mut self.lifetimes)?),
        })
    }
}

#[test]
fn independent_routes_and_checked_exhaustion() {
    let mut ids = IdentityIssuer::default();
    let session = ids.session().unwrap();
    let first = ids.actor(session, BotId(7)).unwrap();
    assert_eq!(session.0.get(), 1);
    assert_eq!(first.lifetime.0.get(), 1);
    assert_eq!(first.check(first), Ok(()));
    assert_eq!(
        first.check(ids.actor(session, BotId(7)).unwrap()),
        Err(RouteError::ObsoleteActorLifetime)
    );
    assert_eq!(
        first.check(ActorKey {
            bot: BotId(8),
            ..first
        }),
        Err(RouteError::WrongBot)
    );
    assert_eq!(
        first.check(ActorKey {
            session: ids.session().unwrap(),
            ..first
        }),
        Err(RouteError::ObsoleteSession)
    );
    ids.sessions = u64::MAX - 1;
    assert_eq!(ids.session().unwrap().0.get(), u64::MAX);
    ids.lifetimes = u64::MAX;
    for _ in 0..2 {
        assert_eq!(ids.session(), Err(IdentityExhausted));
        assert_eq!(ids.actor(session, BotId(7)), Err(IdentityExhausted));
    }
}
