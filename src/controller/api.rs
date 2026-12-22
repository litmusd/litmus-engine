use super::{Body, Call, CliArgs, pb, view};
use crate::{attach_bot, v1};
use litmus_engine::engine::{
    BotCommand, BotHandle, BotManager, CommandError, CommandReply, Gateway,
};
use litmus_engine::nav::BlockPos;
use litmus_engine::operation::{
    LookAtRequest, MoveToRequest, ScanPattern, ScanRequest, WaitRequest,
};
use litmus_engine::runtime::{BotId, ControlEpoch, ExecutionId, OperationRequest, StartError};
use std::collections::BTreeMap;

type Result<T> = std::result::Result<T, pb::Error>;

pub fn error(code: &str, message: impl Into<String>) -> pb::Error {
    pb::Error {
        code: code.into(),
        message: message.into(),
    }
}
fn command_error(e: CommandError) -> pb::Error {
    let code = match e {
        CommandError::UnknownBot => "not_found",
        CommandError::Start(StartError::Rejected(_)) => "rejected",
        CommandError::Shutdown => "upstream",
        _ => "conflict",
    };
    error(code, format!("{e:?}"))
}

fn describe(id: u32, mgr: &BotManager, names: &BTreeMap<u32, String>) -> Result<pb::Bot> {
    let mut bot = mgr.inspect(BotId(id), view::bot).map_err(command_error)?;
    bot.name = names.get(&id).cloned().unwrap_or_default();
    Ok(bot)
}

// Resolve opaque actor-local runtime types without granting the wire access to
// their constructors. The worker checks them again when applying a command.
fn resolve(
    target: Option<pb::Target>,
    mgr: &BotManager,
) -> Result<(BotHandle, ControlEpoch, Option<ExecutionId>)> {
    let t = target.ok_or_else(|| error("invalid", "missing target"))?;
    let (h, epoch, active) = mgr
        .inspect(BotId(t.bot_id), |h, a, _| {
            (h, a.control_epoch(), a.active_execution())
        })
        .map_err(command_error)?;
    if h.actor_gen != t.actor_gen || epoch.generation() != t.control_epoch {
        return Err(error("conflict", "stale actor or control epoch"));
    }
    Ok((h, epoch, active))
}

pub(super) fn operation(raw: Option<pb::start::Operation>) -> Result<OperationRequest> {
    use pb::start::Operation::*;
    Ok(
        match raw.ok_or_else(|| error("invalid", "missing operation"))? {
            WaitTicks(ticks) => OperationRequest::Wait(WaitRequest { ticks }),
            LookAt(p) => OperationRequest::LookAt(LookAtRequest::point([p.x, p.y, p.z])),
            Scan(mode) => OperationRequest::Scan(ScanRequest::new(match mode.as_str() {
                "ground" => ScanPattern::Ground,
                "horizon" => ScanPattern::Horizon,
                "surroundings" => ScanPattern::Surroundings,
                _ => return Err(error("invalid", "invalid scan mode")),
            })),
            MoveTo(m) => {
                let mut req = MoveToRequest::walking(BlockPos::new(m.x, m.y, m.z));
                req.profile.allow_water = m.allow_water;
                OperationRequest::MoveTo(req)
            }
        },
    )
}

pub fn dispatch(
    call: Call,
    cfg: &CliArgs,
    gw: &Gateway,
    mgr: &mut BotManager,
    names: &mut BTreeMap<u32, String>,
) -> Result<Body> {
    let ok = Body::Ok(pb::Empty {});
    match call {
        Call::Authenticate(_) => Err(error("invalid", "already authenticated")),
        Call::GetEngineInfo(_) => Ok(Body::Info(pb::EngineInfo {
            version: env!("CARGO_PKG_VERSION").into(),
            workers: cfg.workers as u32,
            bot_count: names.len() as u32,
            capabilities: ["wait", "look_at", "scan", "move_to"]
                .map(String::from)
                .to_vec(),
        })),
        Call::ListBots(_) => Ok(Body::List(pb::BotList {
            bots: names
                .keys()
                .map(|id| describe(*id, mgr, names))
                .collect::<Result<_>>()?,
        })),
        Call::GetBot(id) => describe(id, mgr, names).map(Body::Bot),
        Call::GetObservation(id) => mgr
            .inspect(BotId(id), view::observation)
            .map_err(command_error)?
            .map(Body::Observation)
            .ok_or_else(|| error("conflict", "awaiting first observation")),
        Call::SpawnBot(spawn) => {
            let pos = spawn
                .position
                .ok_or_else(|| error("invalid", "missing spawn position"))?;
            if !(1..=16).contains(&spawn.name.len())
                || !spawn
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || ![pos.x, pos.y, pos.z]
                    .iter()
                    .all(|v| v.is_finite() && v.abs() <= 30_000_000.)
                || !spawn.yaw.is_finite()
                || !(-90.0..=90.0).contains(&spawn.pitch)
            {
                return Err(error("invalid", "invalid bot name, position or rotation"));
            }
            let bot = gw
                .spawn_bot(v1::BotSpawnRequest {
                    name: spawn.name,
                    dimension: if spawn.dimension.is_empty() {
                        "minecraft:overworld".into()
                    } else {
                        spawn.dimension
                    },
                    x: pos.x,
                    y: pos.y,
                    z: pos.z,
                    yaw: spawn.yaw,
                    pitch: spawn.pitch,
                    ..Default::default()
                })
                .map_err(|e| error("upstream", e.to_string()))?;
            let id = bot.bot_id;
            if names.contains_key(&id) {
                return Err(error("conflict", "bot already attached"));
            }
            let failure = match attach_bot(gw, mgr, cfg, id) {
                Ok(true) => {
                    names.insert(id, bot.name);
                    return describe(id, mgr, names).map(Body::Bot);
                }
                Ok(false) => "subscription declined".to_string(),
                Err(e) => e,
            };
            let removed = gw
                .despawn_bot(id, "attachment failed")
                .is_ok_and(|r| r.bot_id == id && r.removed);
            Err(error(
                "upstream",
                format!("attach bot {id}: {failure}; rollback removed={removed}"),
            ))
        }
        Call::DespawnBot(t) => {
            let (h, _, _) = resolve(Some(t), mgr)?;
            let id = h.bot_id.0;
            let res = gw
                .despawn_bot(id, "controller request")
                .map_err(|e| error("upstream", e.to_string()))?;
            if res.bot_id != id || !res.removed {
                return Err(error("upstream", "despawn not confirmed"));
            }
            // The server has removed the bot even if retiring its worker fails.
            names.remove(&id);
            mgr.remove_bot(h.bot_id)
                .map_err(|e| error("upstream", format!("retire actor: {e:?}")))?;
            Ok(ok)
        }
        Call::RespawnBot(t) => {
            let (h, epoch, _) = resolve(Some(t), mgr)?;
            mgr.request_respawn(h, epoch)
                .map_err(|e| error("conflict", format!("{e:?}")))?;
            Ok(ok)
        }
        Call::StartOperation(req) => {
            let (handle, epoch, _) = resolve(req.target, mgr)?;
            let request = operation(req.operation)?;
            let reply = mgr
                .send_command(BotCommand::Start {
                    handle,
                    epoch,
                    request,
                })
                .map_err(command_error)?;
            let CommandReply::Started { execution_id, .. } = reply else {
                unreachable!()
            };
            Ok(Body::Started(execution_id.sequence()))
        }
        Call::CancelOperation(req) => {
            let (handle, epoch, active) = resolve(req.target, mgr)?;
            let execution_id = active
                .filter(|id| id.sequence() == req.execution_id)
                .ok_or_else(|| error("conflict", "execution mismatch"))?;
            mgr.send_command(BotCommand::Cancel {
                handle,
                epoch,
                execution_id,
            })
            .map_err(command_error)?;
            Ok(ok)
        }
    }
}
