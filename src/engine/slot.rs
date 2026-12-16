use super::output::RoutedOutput;
use super::{
    ActorCommand, ActorKey, CommandError, DecisionToken, ExecutionRef, RouteError, Routed,
    StateInput,
};
use crate::ipc::proto::v1::BotEventBatch;
use crate::runtime::{BotActor, RuntimeOutput, WorldView};

pub(super) struct ActorSlot {
    key: ActorKey,
    actor: BotActor,
}

// Replies stay on the synchronous call stack; don't allocate a box for each stop.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, PartialEq)]
pub(super) enum CommandReply {
    Started(ExecutionRef),
    Output(RoutedOutput),
}

impl ActorSlot {
    pub fn new(key: ActorKey) -> Self {
        Self {
            key,
            actor: BotActor::new(key.bot()),
        }
    }

    pub fn key(&self) -> ActorKey {
        self.key
    }

    pub fn decision_token(&self) -> DecisionToken {
        DecisionToken {
            actor: self.key,
            epoch: self.actor.control_epoch(),
        }
    }

    // Always sample the epoch *after* a stop, reset or reflex transition.
    fn output(&self, output: RuntimeOutput) -> RoutedOutput {
        RoutedOutput::new(self.decision_token(), output)
    }

    pub fn command(&mut self, command: ActorCommand) -> Result<CommandReply, CommandError> {
        use ActorCommand::*;
        let (Start(token, _) | Cancel(token, _) | Abort(token)) = &command;
        self.key.check(token.actor()).map_err(CommandError::Route)?;
        let output = match command {
            Start(token, request) => {
                let execution = self
                    .actor
                    .start_operation(token.epoch(), request)
                    .map_err(CommandError::Start)?;
                return Ok(CommandReply::Started(ExecutionRef {
                    actor: self.key,
                    execution,
                }));
            }
            Cancel(token, target) => {
                self.key
                    .check(target.actor())
                    .map_err(CommandError::Route)?;
                self.actor
                    .cancel_operation(token.epoch(), target.execution())
                    .map_err(CommandError::Cancel)?
            }
            Abort(token) => self
                .actor
                .abort_control_epoch(token.epoch())
                .map_err(CommandError::Abort)?,
        };
        Ok(CommandReply::Output(self.output(output)))
    }

    /// Privileged lifecycle input, deliberately separate from ordinary commands.
    pub fn reset(&mut self, key: ActorKey) -> Result<RoutedOutput, RouteError> {
        self.key.check(key)?;
        let output = self.actor.reset();
        Ok(self.output(output))
    }

    fn check_payload(&self, key: ActorKey, bot: u32) -> Result<(), RouteError> {
        self.key.check(key)?;
        if bot != self.key.bot().0 {
            return Err(RouteError::PayloadBotMismatch);
        }
        Ok(())
    }

    pub fn ingest_events(&mut self, events: Routed<BotEventBatch>) -> Result<(), RouteError> {
        self.check_payload(events.key, events.payload.bot_id)?;
        self.actor.ingest_events(&events.payload);
        Ok(())
    }

    pub fn tick_world(
        &mut self,
        input: Routed<StateInput>,
        world: &WorldView<'_>,
    ) -> Result<RoutedOutput, RouteError> {
        self.advance(input, |actor, input| {
            actor.tick_world(input.state, world, input.advancement)
        })
    }

    fn advance(
        &mut self,
        input: Routed<StateInput>,
        tick: impl FnOnce(&mut BotActor, StateInput) -> RuntimeOutput,
    ) -> Result<RoutedOutput, RouteError> {
        self.check_payload(input.key, input.payload.state.bot_id)?;
        let output = tick(&mut self.actor, input.payload);
        Ok(self.output(output))
    }

    #[cfg(test)]
    pub fn synthetic(
        &mut self,
        input: Routed<StateInput>,
        hits: &crate::vision::HitGrid,
        cells: &[(crate::nav::BlockPos, crate::vision::NavCell)],
    ) -> Result<RoutedOutput, RouteError> {
        self.advance(input, |actor, input| {
            actor.tick(crate::runtime::Observation {
                state: input.state,
                advancement: input.advancement,
                hits,
                cells,
            })
        })
    }
}
