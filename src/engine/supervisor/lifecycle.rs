use super::{ActorKey, Error, Lifecycle, Owners, RoutedOutput, Supervisor};

/// Receipt for the synchronous handoff, not an assertion of Minecraft delivery.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Stop {
    HandedOff,
    SessionInvalid,
    Failed(Error),
}

#[derive(Debug)]
#[must_use]
pub(super) struct FinalOutput {
    pub output: RoutedOutput,
    pub stop: Stop,
}

/// A failed retirement must not discard an already produced final result.
#[derive(Debug)]
#[must_use]
pub(super) struct Removal {
    pub final_output: Option<FinalOutput>,
    pub retired: Result<(), Error>,
}

impl Supervisor {
    fn barrier(
        &mut self,
        owners: &mut Owners,
        key: ActorKey,
        to: Lifecycle,
        connected: bool,
    ) -> Result<FinalOutput, Error> {
        let record = self.registry.checked(key)?;
        if matches!(record.state, Lifecycle::Creating | Lifecycle::Removing) {
            return Err(Error::TransitionInProgress);
        }
        let route = record.input_route();
        let reply = owners.reset(route)?;
        // Each successful reset consumes exactly one input generation. A delayed
        // acknowledgement can never commit the same transition twice.
        self.registry.acknowledge_reset(reply.previous, to)?;
        let mut output = reply.output;
        // Only the reset's own stop can use this path, not arbitrary pending frames.
        let stop = match output.control.take() {
            None => Stop::Failed(Error::OwnerFailure),
            Some(_) if !connected => Stop::SessionInvalid,
            Some(frame) => match owners.slot(route.registration).and_then(|slot| {
                frame
                    .validate_for_dispatch(Some(slot))
                    .map_err(Error::Dispatch)
            }) {
                Ok(frame) => owners.handoff(frame),
                Err(error) => Stop::Failed(error),
            },
        };
        Ok(FinalOutput { output, stop })
    }

    pub(super) fn suspend(
        &mut self,
        owners: &mut Owners,
        key: ActorKey,
    ) -> Result<Option<FinalOutput>, Error> {
        self.admit()?;
        if self.registry.checked(key)?.state == Lifecycle::Suspended {
            return Ok(None);
        }
        self.barrier(owners, key, Lifecycle::Suspended, true)
            .map(Some)
    }

    pub(super) fn resume(&mut self, key: ActorKey) -> Result<(), Error> {
        self.admit()?;
        self.registry
            .transition(key, Lifecycle::Suspended, Lifecycle::AwaitingObservation)
    }

    pub(super) fn reset(
        &mut self,
        owners: &mut Owners,
        key: ActorKey,
    ) -> Result<FinalOutput, Error> {
        self.admit()?;
        let to = match self.registry.checked(key)?.state {
            Lifecycle::Suspended => Lifecycle::Suspended,
            _ => Lifecycle::AwaitingObservation,
        };
        self.barrier(owners, key, to, true)
    }

    pub(super) fn remove(&mut self, owners: &mut Owners, key: ActorKey) -> Result<Removal, Error> {
        self.admit()?;
        self.retire(owners, key, true)
    }

    pub(super) fn retire(
        &mut self,
        owners: &mut Owners,
        key: ActorKey,
        connected: bool,
    ) -> Result<Removal, Error> {
        let final_output = match self.registry.checked(key)?.state {
            Lifecycle::Creating => return Err(Error::TransitionInProgress),
            Lifecycle::Removing => None, // retry only the unacknowledged retirement
            _ => Some(self.barrier(owners, key, Lifecycle::Removing, connected)?),
        };
        let route = self.registry.checked(key)?.input_route();
        let retired = owners.retire(route).and_then(|reply| {
            if reply != route {
                return Err(Error::StaleReply);
            }
            self.registry.release(key, Lifecycle::Removing)
        });
        Ok(Removal {
            final_output,
            retired,
        })
    }
}
