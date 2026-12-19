use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use litmus_engine::engine::{
    BotManager, DisconnectReason, EngineConfig, EngineEvent, Gateway, GatewayConfig, SharedWorld,
};
use litmus_engine::ipc::proto::v1;
use litmus_engine::runtime::BotId;

struct CliArgs {
    socket: PathBuf,
    token: String,
    workers: usize,
    chunk_radius: u32,
    entity_radius: f32,
    reconnect_ms: u64,
    diagnostics: bool,
}

fn parse_args() -> Result<Option<CliArgs>, String> {
    let mut socket: Option<PathBuf> = None;
    let mut token: Option<String> = None;
    let mut workers = EngineConfig::default().workers;
    let mut chunk_radius = 4u32;
    let mut entity_radius = 64.0f32;
    let mut reconnect_ms = 1000u64;
    let mut diagnostics = false;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(None);
            }
            "--diagnostics" => diagnostics = true,
            "--socket" => {
                let v = args.next().ok_or("--socket requires a path")?;
                socket = Some(PathBuf::from(v));
            }
            "--token" => {
                let v = args.next().ok_or("--token requires a value")?;
                token = Some(v);
            }
            "--workers" => {
                let v = args.next().ok_or("--workers requires an integer")?;
                workers = v.parse().map_err(|_| format!("invalid --workers: {v}"))?;
                if workers == 0 {
                    return Err("--workers must be >= 1".to_string());
                }
            }
            "--chunk-radius" => {
                let v = args.next().ok_or("--chunk-radius requires an integer")?;
                chunk_radius = v
                    .parse()
                    .map_err(|_| format!("invalid --chunk-radius: {v}"))?;
            }
            "--entity-radius" => {
                let v = args.next().ok_or("--entity-radius requires a float")?;
                entity_radius = v
                    .parse()
                    .map_err(|_| format!("invalid --entity-radius: {v}"))?;
                if !entity_radius.is_finite() || entity_radius <= 0.0 {
                    return Err("--entity-radius must be positive and finite".to_string());
                }
            }
            "--reconnect-ms" => {
                let v = args.next().ok_or("--reconnect-ms requires an integer")?;
                reconnect_ms = v
                    .parse()
                    .map_err(|_| format!("invalid --reconnect-ms: {v}"))?;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let socket = socket.ok_or("missing required --socket <path>")?;
    let token = token
        .or_else(|| env::var("LITMUS_AUTH_TOKEN").ok())
        .ok_or("missing auth token: pass --token <token> or set LITMUS_AUTH_TOKEN")?;

    Ok(Some(CliArgs {
        socket,
        token,
        workers,
        chunk_radius,
        entity_radius,
        reconnect_ms,
        diagnostics,
    }))
}

fn print_usage() {
    println!(
        "Usage: litmus-engine --socket <path> [OPTIONS]\n\
         \n\
         Options:\n\
           --socket <path>          Unix domain socket of litmus-server (required)\n\
           --token <token>          Auth token (or set LITMUS_AUTH_TOKEN)\n\
           --workers <n>            CPU worker threads (default: 4)\n\
           --chunk-radius <n>       Subscribed chunk radius (default: 4)\n\
           --entity-radius <f>      Subscribed entity radius in blocks (default: 64.0)\n\
           --reconnect-ms <n>       Reconnect backoff in ms, 0 to exit on disconnect (default: 1000)\n\
           --diagnostics            Log cumulative worker statistics every 10s and on disconnect\n\
           -h, --help               Show this help"
    );
}

fn log_event(ev: &EngineEvent) {
    if let Some(res) = ev.result {
        eprintln!(
            "[engine] bot={} gen={} exec={} status={:?} tick={}",
            ev.bot_id.0,
            ev.actor_gen,
            res.execution_id.sequence(),
            res.status,
            res.server_tick
        );
    }
    if let Some(reason) = ev.reflex_started {
        eprintln!(
            "[engine] bot={} gen={} reflex_started={:?}",
            ev.bot_id.0, ev.actor_gen, reason
        );
    }
    if let Some(report) = ev.reflex_report {
        eprintln!(
            "[engine] bot={} gen={} reflex_report={:?} outcome={:?} ticks={}..={}",
            ev.bot_id.0,
            ev.actor_gen,
            report.reason,
            report.outcome,
            report.started_tick,
            report.finished_tick
        );
    }
}

fn attach_existing_bots(
    gw: &Gateway,
    mgr: &mut BotManager,
    cfg: &CliArgs,
) -> Result<usize, Box<dyn std::error::Error>> {
    let bots = gw.list_bots()?;
    let mut attached = 0usize;
    for bot in bots {
        if mgr.add_bot(BotId(bot.bot_id)).is_ok() {
            let reply = gw.set_observation_profile(v1::ObservationProfile {
                bot_id: bot.bot_id,
                tick_stride: 1,
                chunk_radius: cfg.chunk_radius,
                entity_radius: cfg.entity_radius,
                include_light: false,
                include_inventory: true,
                include_raycast: false,
                semantic_mask_only: false,
            })?;
            if confirm_subscription(mgr, BotId(bot.bot_id), reply)? {
                attached += 1;
            }
        }
    }
    Ok(attached)
}

fn confirm_subscription(
    manager: &mut BotManager,
    id: BotId,
    reply: v1::SetObservationProfileResponse,
) -> Result<bool, String> {
    if reply.bot_id != id.0 {
        return Err(format!(
            "unexpected subscription reply for bot {} instead of {}",
            reply.bot_id, id.0
        ));
    }
    if !reply.applied {
        // A Carpet player can disappear between BotList and SetObsProfile.
        manager
            .remove_bot(id)
            .map_err(|err| format!("failed to unroute {id:?}: {err:?}"))?;
        eprintln!("[engine] bot={} subscription declined; skipped", id.0);
    }
    Ok(reply.applied)
}

fn run(cfg: CliArgs) -> Result<(), Box<dyn std::error::Error>> {
    let world = Arc::new(SharedWorld::default());
    let (actions_tx, actions_rx) = mpsc::sync_channel(1024);
    let (events_tx, events_rx) = mpsc::sync_channel(1024);

    let mut manager = BotManager::new(
        EngineConfig {
            workers: cfg.workers,
            ..EngineConfig::default()
        },
        Arc::clone(&world),
        actions_tx,
        events_tx,
    )
    .map_err(|err| format!("failed to initialize bot manager: {err:?}"))?;

    // A worker may emit terminal events while this thread is waiting for RPCs
    // or disconnect acknowledgements. Keep draining through manager shutdown.
    let logger = thread::Builder::new()
        .name("litmus-event-log".into())
        .spawn(move || {
            for event in events_rx {
                log_event(&event);
            }
        })?;
    let result = run_sessions(&cfg, &world, actions_rx, &mut manager);
    manager.shutdown();
    logger.join().map_err(|_| "event logger panicked")?;
    result
}

fn run_sessions(
    cfg: &CliArgs,
    world: &Arc<SharedWorld>,
    actions_rx: mpsc::Receiver<litmus_engine::engine::ActionOutput>,
    manager: &mut BotManager,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut gateway = Gateway::new(
        actions_rx,
        manager.session_id(),
        Arc::clone(world),
        manager.router(),
    );
    let gw_cfg = GatewayConfig::new(&cfg.socket, &cfg.token);

    loop {
        let session = manager.current_session();
        match gateway.connect(&gw_cfg, session) {
            Ok(auth) => {
                eprintln!(
                    "[engine] connected session={} server={} mc={} dims={}",
                    session,
                    auth.server_version,
                    auth.mc_version,
                    auth.dimensions.len()
                );
                match attach_existing_bots(&gateway, manager, cfg) {
                    Ok(n) => eprintln!("[engine] attached {n} existing bot(s)"),
                    Err(err) => {
                        eprintln!("[engine] failed to attach bots: {err}");
                        let _ = gateway.disconnect_and_reset(manager);
                        if cfg.reconnect_ms == 0 {
                            return Err(err);
                        }
                        thread::sleep(Duration::from_millis(cfg.reconnect_ms));
                        continue;
                    }
                }
            }
            Err(err) => {
                eprintln!("[engine] connect failed: {err}");
                if cfg.reconnect_ms == 0 {
                    return Err(err.into());
                }
                thread::sleep(Duration::from_millis(cfg.reconnect_ms));
                continue;
            }
        }

        let reason = if cfg.diagnostics {
            loop {
                let notice = gateway
                    .disconnect_rx()
                    .recv_timeout(Duration::from_secs(10));
                for (idx, stats) in manager.worker_stats().iter().enumerate() {
                    eprintln!("[engine] worker={idx} {stats:?}");
                }
                match notice {
                    Ok(reason) => break reason,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break DisconnectReason::Closed,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        } else {
            gateway
                .disconnect_rx()
                .recv()
                .unwrap_or(DisconnectReason::Closed)
        };
        eprintln!("[engine] disconnected: {reason:?}");
        let _ = gateway.disconnect_and_reset(manager);

        if cfg.reconnect_ms == 0 || matches!(reason, DisconnectReason::ServerShutdown(_)) {
            break;
        }
        thread::sleep(Duration::from_millis(cfg.reconnect_ms));
    }

    gateway.shutdown();
    Ok(())
}

#[test]
fn declined_subscription_does_not_leave_a_phantom_route() {
    let (actions, _arx) = mpsc::sync_channel(4);
    let (events, _erx) = mpsc::sync_channel(4);
    let mut manager = BotManager::new(
        EngineConfig::default(),
        Arc::new(SharedWorld::default()),
        actions,
        events,
    )
    .unwrap();
    let id = BotId(7);
    manager.add_bot(id).unwrap();
    let mut reply = v1::SetObservationProfileResponse {
        bot_id: 7,
        applied: false,
    };
    assert!(!confirm_subscription(&mut manager, id, reply).unwrap());
    assert_eq!(manager.worker_loads().iter().sum::<usize>(), 0);
    manager.add_bot(id).unwrap();
    reply.applied = true;
    assert!(confirm_subscription(&mut manager, id, reply).unwrap());
    assert!(manager.query_epoch(id).is_ok());
    reply.bot_id = 8;
    assert!(confirm_subscription(&mut manager, id, reply).is_err());
}

fn main() -> ExitCode {
    match parse_args() {
        Ok(None) => ExitCode::SUCCESS,
        Ok(Some(cfg)) => match run(cfg) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("[engine] fatal: {err}");
                ExitCode::FAILURE
            }
        },
        Err(msg) => {
            eprintln!("error: {msg}");
            print_usage();
            ExitCode::FAILURE
        }
    }
}
