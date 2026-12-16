use super::{ActorKey, Error, Owners, RouteError, SessionId, Supervisor, lifecycle::Removal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    Running,
    Invalidated,
    ShuttingDown { connected: bool },
    Stopped,
}

/// Keep partial successes and failures together. Retrying the drain visits only
/// outstanding reservations and never republishes a previous terminal result.
#[derive(Debug)]
#[must_use]
pub(super) struct Drain {
    pub outcomes: Vec<(ActorKey, Result<Removal, Error>)>,
    pub complete: bool,
}

impl Supervisor {
    pub(super) fn admit(&self) -> Result<(), Error> {
        match self.state {
            State::Running => Ok(()),
            State::Invalidated => Err(Error::NoActiveSession),
            _ => Err(Error::NotRunning),
        }
    }

    fn drain(&mut self, owners: &mut Owners, connected: bool) -> Drain {
        let outcomes = self
            .registry
            .keys()
            .into_iter()
            .map(|key| (key, self.retire(owners, key, connected)))
            .collect();
        Drain {
            outcomes,
            complete: self.registry.is_empty(),
        }
    }

    pub(super) fn invalidate_session(
        &mut self,
        owners: &mut Owners,
        session: SessionId,
    ) -> Result<Drain, Error> {
        if session != self.session {
            return Err(Error::Route(RouteError::ObsoleteSession));
        }
        self.state = match self.state {
            State::Stopped => return Err(Error::NotRunning),
            State::ShuttingDown { .. } => State::ShuttingDown { connected: false },
            _ => State::Invalidated,
        };
        let drain = self.drain(owners, false);
        if drain.complete && matches!(self.state, State::ShuttingDown { .. }) {
            self.state = State::Stopped;
        }
        Ok(drain)
    }

    pub(super) fn activate_session(&mut self) -> Result<SessionId, Error> {
        if self.state != State::Invalidated {
            return Err(Error::InvalidTransition);
        }
        if !self.registry.is_empty() {
            return Err(Error::TransitionInProgress);
        }
        self.session = self.ids.session().map_err(|_| Error::IdentityExhausted)?;
        self.state = State::Running;
        Ok(self.session)
    }

    pub(super) fn shutdown(&mut self, owners: &mut Owners) -> Drain {
        let connected = match self.state {
            State::Running => true,
            State::ShuttingDown { connected } => connected,
            State::Invalidated | State::Stopped => false,
        };
        self.state = State::ShuttingDown { connected };
        let drain = self.drain(owners, connected);
        if drain.complete {
            self.state = State::Stopped;
        }
        drain
    }
}
