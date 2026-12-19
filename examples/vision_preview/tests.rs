use super::*;
use litmus_engine::nav::BlockPos;
use litmus_engine::runtime::{Advancement, Observation};
use litmus_engine::vision::NavCell;
use navigation::TickGate;

fn ground(x: i32, z: i32) -> [(BlockPos, NavCell); 3] {
    [
        (BlockPos::new(x, 63, z), NavCell::Solid),
        (BlockPos::new(x, 64, z), NavCell::Passable),
        (BlockPos::new(x, 65, z), NavCell::Passable),
    ]
}

impl Navigation {
    fn observe(
        &mut self,
        state: Box<v1::BotTickState>,
        hits: &HitGrid,
        advancement: Advancement,
    ) -> Option<v1::BotActionFrame> {
        self.observe_cells(state, hits, advancement, &[])
    }
    fn observe_cells(
        &mut self,
        state: Box<v1::BotTickState>,
        hits: &HitGrid,
        advancement: Advancement,
        cells: &[(BlockPos, NavCell)],
    ) -> Option<v1::BotActionFrame> {
        let out = self.actor.tick(Observation {
            state,
            hits,
            cells,
            advancement,
        });
        self.display_output(out)
    }
}

fn bot(tick: u64, z: i32) -> Box<v1::BotTickState> {
    Box::new(v1::BotTickState {
        bot_id: 7,
        server_tick: tick,
        x: 0.5,
        y: 64.0,
        z: z as f64 + 0.5,
        is_alive: true,
        on_ground: true,
        health: 20.0,
        air: 300,
        ..Default::default()
    })
}

fn floor() -> HitGrid {
    let mut grid = HitGrid::new(4, 4);
    grid.as_mut_slice()[10] = RayHit {
        hit: true,
        block_x: 0,
        block_y: 63,
        block_z: 2,
        face: BlockFace::PosY,
        ..RayHit::miss(4.0)
    };
    grid
}

fn preview() -> (Navigation, HitGrid) {
    let mut nav = Navigation::new(7, 64.0);
    let grid = floor();
    let cells: Vec<_> = (0..=2).flat_map(|z| ground(0, z)).collect();
    nav.observe_cells(bot(1, 0), &grid, Advancement::Realtime, &cells);
    nav.input(false, [Command::Select, Command::Plan].into_iter());
    assert_eq!(nav.preview.as_ref().unwrap().steps.len(), 2);
    (nav, grid)
}

#[test]
fn exit_waits_for_server_tick_and_requires_matching_despawn_confirmation() {
    use litmus_engine::ipc::{Frame, MessageType, read_frame, write_frame};
    use prost::Message;
    use std::os::unix::net::UnixListener;

    let path = std::env::temp_dir().join(format!("preview-exit-{}.sock", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let auth = read_frame(&mut stream).unwrap();
        write_frame(
            &mut stream,
            &Frame::response(MessageType::AuthOk, auth.seq_id, vec![]),
        )
        .unwrap();
        for (bot_id, removed) in [(7, true), (8, true), (7, false)] {
            let req = read_frame(&mut stream).unwrap();
            assert_eq!(req.msg_type, MessageType::BotDespawn);
            std::thread::sleep(Duration::from_millis(50));
            let body = v1::BotDespawnResponse { bot_id, removed };
            write_frame(
                &mut stream,
                &Frame::response(req.msg_type, req.seq_id, body.encode_to_vec()),
            )
            .unwrap();
        }
    });
    let (mut client, _) = LitmusClient::connect_and_auth(&path, "test", "preview", false).unwrap();
    std::fs::remove_file(path).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    despawn_on_exit(&mut client, 7).unwrap();
    assert!(despawn_on_exit(&mut client, 7).is_err());
    assert!(despawn_on_exit(&mut client, 7).is_err());
    server.join().unwrap();
}

#[test]
fn stationary_keys_use_actor_progress_and_manual_takeover() {
    for (key, label) in [
        (KeyCode::Char('o'), "LookAt"),
        (KeyCode::F(1), "Horizon"),
        (KeyCode::F(2), "Ground"),
        (KeyCode::F(3), "Surroundings"),
        (KeyCode::F(4), "Wait"),
    ] {
        let (mut nav, grid) = preview();
        let mut input = SimInput::new(true);
        input.handle_key(KeyEvent::new(key, KeyModifiers::NONE), Instant::now());
        nav.input(false, input.nav_commands.drain(..));
        assert!(
            nav.active() && nav.message.contains(label),
            "{}",
            nav.message
        );
        assert!(nav.preview.is_none());
        let frame = nav
            .observe(bot(2, 0), &grid, Advancement::Realtime)
            .unwrap();
        assert_eq!(frame.has_look, label != "Wait");
        let stop = nav.input(true, [Command::Wait].into_iter()).unwrap();
        assert!(!stop.has_look && !nav.active());
        assert!(
            nav.observe(bot(3, 0), &grid, Advancement::Realtime)
                .is_none()
        );
    }
}

#[test]
fn look_reacquires_selected_point_without_admitting_hidden_walk() {
    let (mut nav, _) = preview();
    let blank = HitGrid::new(4, 4);
    nav.observe(bot(2, 0), &blank, Advancement::Realtime);
    nav.input(false, [Command::Look].into_iter());
    let frame = nav
        .observe(bot(3, 0), &blank, Advancement::Realtime)
        .unwrap();
    let mut turned = bot(4, 0);
    turned.yaw = frame.yaw;
    turned.pitch = frame.pitch;
    nav.observe(turned, &blank, Advancement::Realtime);
    assert!(nav.message.contains("Completed"));
    nav.input(false, [Command::Dynamic].into_iter());
    assert!(nav.message.contains("TargetNotVisible"));
}

#[test]
fn key_sequence_runs_once_and_keeps_following_out_of_view() {
    let (mut nav, grid) = preview();
    let mut keys = SimInput::new(true);
    for code in [
        KeyCode::Char('t'),
        KeyCode::Char('y'),
        KeyCode::Tab,
        KeyCode::Enter,
    ] {
        keys.handle_key(KeyEvent::new(code, KeyModifiers::NONE), Instant::now());
    }
    assert!(nav.input(false, keys.nav_commands.drain(..)).is_none());
    assert!(nav.show_map && nav.active());
    assert_eq!(nav.target, Some(BlockPos::new(0, 64, 2)));
    assert!(
        nav.observe(bot(2, 0), &grid, Advancement::Realtime)
            .unwrap()
            .forward
            > 0.0
    );
    let blank = HitGrid::new(4, 4);
    assert_eq!(
        nav.observe(bot(3, 1), &blank, Advancement::Realtime)
            .unwrap()
            .forward,
        0.0
    );
    assert_eq!(nav.cursor(), 1);
    assert!(
        nav.observe(bot(4, 1), &blank, Advancement::Realtime)
            .unwrap()
            .forward
            > 0.0
    );
    assert_eq!(
        nav.observe(bot(5, 2), &blank, Advancement::Realtime)
            .unwrap()
            .forward,
        0.0
    );
    assert_eq!(nav.message, "Arrived");
    assert!(!nav.active());
    assert!(
        nav.observe(bot(6, 2), &grid, Advancement::Realtime)
            .is_none()
    );
}

#[test]
fn explicit_stop_and_manual_override_preempt_movement() {
    for manual in [true, false] {
        let (mut nav, grid) = preview();
        nav.input(false, [Command::Execute].into_iter());
        nav.observe(bot(2, 0), &grid, Advancement::Realtime);
        let command = if manual {
            Command::Execute
        } else {
            Command::Cancel
        };
        let frame = nav.input(manual, [command].into_iter()).unwrap();
        assert!(frame.has_movement && frame.forward == 0.0 && !frame.jump);
        assert!(!nav.active());
        assert!(
            nav.observe(bot(3, 0), &grid, Advancement::Realtime)
                .is_none()
        );
    }
}

#[test]
fn manual_takeover_releases_unspecified_channels_in_one_frame() {
    let (mut nav, grid) = preview();
    nav.input(false, [Command::Dynamic].into_iter());
    nav.observe(bot(2, 0), &grid, Advancement::Realtime);
    let stop = nav.input(true, std::iter::empty()).unwrap();
    let look = manual_frame(BotActionBuilder::new(7).turn(10.0, 0.0), Some(stop.clone()));
    assert!(look.has_look && look.has_movement && look.forward == 0.0);
    assert_eq!(look.attack_mode, v1::HeldActionMode::HeldActionNone as i32);
    assert_eq!(look.use_mode, v1::HeldActionMode::HeldActionNone as i32);
    let manual = BotActionBuilder::new(7)
        .movement(MovementInput {
            forward: 1.0,
            ..Default::default()
        })
        .use_item(HeldAction::Once);
    let frame = manual_frame(manual, Some(stop));
    assert_eq!(frame.forward, 1.0);
    assert_eq!(frame.use_mode, v1::HeldActionMode::HeldActionOnce as i32);
    assert_eq!(frame.attack_mode, v1::HeldActionMode::HeldActionNone as i32);
}

#[test]
fn stale_start_hidden_goal_and_wrong_dimension_invalidate_preview() {
    let (mut nav, grid) = preview();
    nav.observe(bot(2, 1), &grid, Advancement::Realtime);
    assert!(nav.preview.is_none());
    assert!(nav.message.contains("Start changed"));
    let (mut nav, _) = preview();
    nav.input(false, [Command::Execute].into_iter());
    assert!(
        nav.observe(bot(2, 0), &HitGrid::new(4, 4), Advancement::Realtime)
            .is_none()
    );
    assert!(nav.message.contains("TargetNotVisible"));
    assert!(!nav.active());
    let (mut nav, grid) = preview();
    let mut changed = bot(2, 0);
    changed.dimension = "another".into();
    nav.observe(changed, &grid, Advancement::Realtime);
    assert!(nav.target.is_none() && nav.preview.is_none());
    assert_eq!(nav.fog().get(0, 63, 2), NavCell::Unknown);
}

#[test]
fn any_face_selects_the_same_top_without_rejecting_the_selection() {
    let (mut nav, mut grid) = preview();
    for (tick, face) in [
        BlockFace::PosY,
        BlockFace::NegY,
        BlockFace::PosX,
        BlockFace::NegX,
        BlockFace::PosZ,
        BlockFace::NegZ,
    ]
    .into_iter()
    .enumerate()
    {
        grid.as_mut_slice()[10].face = face;
        nav.observe(bot(tick as u64 + 2, 0), &grid, Advancement::Realtime);
        nav.input(false, [Command::Select].into_iter());
        assert_eq!(nav.target, Some(BlockPos::new(0, 64, 2)));
        assert!(nav.message.starts_with("Selected"));
        assert!(nav.preview.is_none());
    }
    // Selection doesn't invent a visible top; a later scan can reveal it without reselecting.
    nav.input(false, [Command::Plan].into_iter());
    assert!(nav.message.contains("TargetNotVisible"));
    grid.as_mut_slice()[9] = floor().as_slice()[10];
    nav.observe(bot(8, 0), &grid, Advancement::Realtime);
    nav.input(false, [Command::Plan].into_iter());
    assert!(nav.preview.is_some());
}

#[test]
fn sky_clears_selection_and_unknown_corridor_still_blocks_planning() {
    let (mut nav, grid) = preview();
    nav.observe(bot(2, 0), &HitGrid::new(4, 4), Advancement::Realtime);
    nav.input(false, [Command::Select].into_iter());
    assert!(nav.target.is_none() && nav.preview.is_none());
    assert!(nav.message.contains("No block"));
    nav.observe_cells(
        bot(3, 0),
        &grid,
        Advancement::Realtime,
        &[(BlockPos::new(0, 63, 1), NavCell::Unknown)],
    );
    nav.input(false, [Command::Select, Command::Plan].into_iter());
    assert!(nav.message.contains("Unreachable"));
    assert!(nav.preview.is_none());
}

#[test]
fn partial_preview_never_reports_arrival() {
    let (mut nav, grid) = preview();
    let plan = nav.preview.as_mut().unwrap();
    plan.partial = true;
    plan.steps.truncate(1);
    nav.input(false, [Command::Execute].into_iter());
    nav.observe(bot(2, 0), &grid, Advancement::Realtime);
    nav.observe(bot(3, 1), &grid, Advancement::Realtime);
    assert!(nav.message.starts_with("Partial path ended"));
    assert!(!nav.active());
}

#[test]
fn paused_ticks_do_not_consume_action_budget() {
    let (mut nav, grid) = preview();
    nav.input(false, [Command::Execute].into_iter());
    let mut gate = TickGate::default();
    gate.update(true, Some(4));
    for n in 2..=60 {
        let frame = nav.observe(bot(n, 0), &grid, gate.advance(n));
        assert_eq!(frame.is_some(), n == 4);
    }
    gate.update(false, None);
    assert!(
        nav.observe(bot(61, 0), &grid, gate.advance(61))
            .unwrap()
            .forward
            > 0.0
    );
}

#[test]
fn enter_stops_but_b_replaces_a_blocked_route() {
    for dynamic in [false, true] {
        let (mut nav, grid) = preview();
        let detour: Vec<_> = (0..=2).flat_map(|z| ground(1, z)).collect();
        let mut input = SimInput::new(true);
        let key = if dynamic {
            KeyCode::Char('b')
        } else {
            KeyCode::Enter
        };
        input.handle_key(KeyEvent::new(key, KeyModifiers::NONE), Instant::now());
        nav.input(false, input.nav_commands.drain(..));
        assert!(
            nav.observe_cells(bot(2, 0), &grid, Advancement::Realtime, &detour)
                .unwrap()
                .forward
                > 0.0
        );
        let stop = nav
            .observe_cells(
                bot(3, 0),
                &grid,
                Advancement::Realtime,
                &[(BlockPos::new(0, 65, 1), NavCell::Solid)],
            )
            .unwrap();
        assert!(stop.has_movement && stop.forward == 0.0);
        assert!(nav.message.contains("BodyBlocked"));
        assert_eq!(nav.active(), dynamic);
        if dynamic {
            assert!(nav.route().is_empty());
            assert!(
                nav.observe(bot(4, 0), &grid, Advancement::Realtime)
                    .unwrap()
                    .forward
                    > 0.0
            );
            assert_eq!(nav.route()[0].end_pos().x, 1);
            assert!(nav.message.contains("replans=1"));
            let stop = nav.input(true, std::iter::empty()).unwrap();
            assert_eq!(stop.forward, 0.0);
            assert!(!nav.active());
        }
    }
}

#[test]
fn dynamic_does_not_require_preview_or_spend_paused_ticks() {
    let (mut nav, grid) = preview();
    nav.input(false, [Command::Select, Command::Dynamic].into_iter());
    assert!(nav.preview.is_none());
    nav.observe(bot(2, 0), &grid, Advancement::Realtime);
    assert!(
        nav.observe(bot(700, 0), &grid, Advancement::Frozen)
            .is_none()
    );
    assert!(
        nav.observe(bot(701, 0), &grid, Advancement::Realtime)
            .unwrap()
            .forward
            > 0.0
    );
    assert!(nav.message.contains("399t left"));
    nav.observe(bot(702, 1), &grid, Advancement::Realtime);
    nav.observe(bot(703, 1), &grid, Advancement::Realtime);
    nav.observe(bot(704, 2), &grid, Advancement::Realtime);
    assert!(nav.message.contains("Arrived"));
    assert!(!nav.active());
}

#[test]
fn damage_anywhere_in_batch_interrupts_even_during_replanning() {
    use litmus_engine::operation::InterruptReason;
    use litmus_engine::reflex::OperationKind;
    for (mode, kind) in [
        (Command::Execute, OperationKind::FixedPath),
        (Command::Dynamic, OperationKind::MoveTo),
    ] {
        let (mut nav, grid) = preview();
        nav.input(false, [mode].into_iter());
        nav.observe(bot(2, 0), &grid, Advancement::Realtime);
        if matches!(mode, Command::Dynamic) {
            nav.observe_cells(
                bot(3, 0),
                &grid,
                Advancement::Realtime,
                &[(BlockPos::new(0, 65, 1), NavCell::Solid)],
            );
            assert!(nav.message.contains("Replanning"));
        }
        let batch = v1::BotEventBatch {
            bot_id: 7,
            server_tick: 4,
            events: vec![
                v1::BotEvent {
                    r#type: v1::BotEventType::BotEventDamageTaken as i32,
                    ..Default::default()
                },
                v1::BotEvent {
                    r#type: v1::BotEventType::BotEventChatReceived as i32,
                    ..Default::default()
                },
            ],
        };
        nav.actor.ingest_events(&batch);
        let stop = nav
            .observe(bot(4, 0), &grid, Advancement::Realtime)
            .unwrap();
        assert!(stop.has_movement && stop.forward == 0.0 && !stop.jump);
        assert_eq!(nav.history[0].reason, InterruptReason::DamageTaken);
        assert_eq!(nav.history[0].operation, Some(kind));
        assert!(!nav.active() && nav.route().is_empty());
        nav.actor.ingest_events(&batch);
        assert!(
            nav.observe(bot(5, 0), &grid, Advancement::Realtime)
                .is_none()
        );
        assert_eq!(nav.history.len(), 1);
    }
}

#[test]
fn surfacing_owns_controls_and_never_resumes_the_old_route() {
    let (mut nav, grid) = preview();
    nav.input(false, [Command::Dynamic].into_iter());
    nav.observe(bot(2, 0), &grid, Advancement::Realtime);
    let mut wet = bot(3, 0);
    wet.in_water = true;
    wet.air = 20;
    let frame = nav
        .observe(wet.clone(), &grid, Advancement::Realtime)
        .unwrap();
    assert!(frame.jump && frame.forward == 0.0);
    assert!(!nav.active() && nav.actor.navigation_blocked());
    nav.input(false, [Command::Dynamic].into_iter());
    assert!(!nav.active());
    wet.server_tick = 400;
    nav.observe(wet, &grid, Advancement::Frozen);
    assert!(nav.history.is_empty());
    let stop = nav
        .observe(bot(401, 0), &grid, Advancement::Realtime)
        .unwrap();
    assert!(!stop.jump && stop.forward == 0.0);
    assert_eq!(nav.history.len(), 1);
    assert_eq!(
        nav.history[0].outcome,
        litmus_engine::reflex::RecoveryOutcome::Recovered
    );
    assert!(
        nav.observe(bot(402, 0), &grid, Advancement::Realtime)
            .is_none()
    );
}

#[test]
fn death_disarms_pending_request_and_clears_target() {
    let (mut nav, grid) = preview();
    nav.input(false, [Command::Dynamic].into_iter());
    let mut dead = bot(2, 0);
    dead.is_alive = false;
    let frame = nav.observe(dead, &grid, Advancement::Realtime).unwrap();
    assert!(!frame.jump && frame.forward == 0.0);
    assert!(!nav.active() && nav.target.is_none());
    assert!(
        nav.observe(bot(3, 0), &grid, Advancement::Realtime)
            .is_some()
    );
    assert!(
        nav.observe(bot(4, 0), &grid, Advancement::Realtime)
            .is_none()
    );
}

#[test]
fn diagonal_surface_route_does_not_replan_on_every_riverbed_tick() {
    let mut nav = Navigation::new(7, 64.0);
    let mut grid = floor();
    let goal = 6;
    grid.as_mut_slice()[10].block_x = goal;
    grid.as_mut_slice()[10].block_z = goal;
    let mut cells = Vec::new();
    for x in 0..=goal {
        for z in 0..=goal {
            cells.extend(ground(x, z));
            if (x, z) != (0, 0) && (x, z) != (goal, goal) {
                cells.push((BlockPos::new(x, 63, z), NavCell::Water));
                cells.push((BlockPos::new(x, 62, z), NavCell::Solid));
            }
        }
    }
    nav.observe_cells(bot(1, 0), &grid, Advancement::Realtime, &cells);
    nav.input(false, [Command::Select, Command::Dynamic].into_iter());
    let mut p = 0.5;
    for tick in 2..90 {
        let mut state = bot(tick, 0);
        state.x = p;
        state.z = p;
        if (1.0..6.0).contains(&p) {
            state.y = 63.0;
            state.in_water = true;
        }
        let frame = nav.observe(state, &grid, Advancement::Realtime).unwrap();
        if !nav.active() {
            break;
        }
        if frame.forward > 0.0 {
            p += 0.15;
        }
    }
    assert!(nav.message.contains("Arrived"), "p={p} {}", nav.message);
    assert!(nav.message.contains("replans=0"), "{}", nav.message);
}

#[test]
fn shallow_water_entry_does_not_exhaust_replans() {
    let (mut nav, mut grid) = preview();
    let mut cells = Vec::new();
    for z in 1..=5 {
        cells.extend(ground(0, z));
        cells.push((BlockPos::new(0, 63, z), NavCell::Water));
        cells.push((BlockPos::new(0, 62, z), NavCell::Solid));
    }
    cells.extend(ground(0, 6));
    grid.as_mut_slice()[10].block_z = 6;
    nav.observe_cells(bot(2, 0), &grid, Advancement::Realtime, &cells);
    nav.input(false, [Command::Select, Command::Dynamic].into_iter());
    let mut z = 0.5;
    for tick in 3..80 {
        let mut state = bot(tick, 0);
        state.z = z;
        if (1.0..6.0).contains(&z) {
            // Server reports both flags while walking along a shallow riverbed.
            state.y = 63.0;
            state.in_water = true;
        }
        let frame = nav.observe(state, &grid, Advancement::Realtime).unwrap();
        if !nav.active() {
            break;
        }
        if frame.forward > 0.0 {
            z += 0.2;
        }
    }
    assert!(nav.message.contains("Arrived"), "z={z} {}", nav.message);
    assert!(nav.message.contains("replans=0"), "{}", nav.message);
}

#[test]
fn water_toggle_controls_preview_and_both_runs_cross_to_dry_ground() {
    for mode in [Command::Execute, Command::Dynamic] {
        let (mut nav, grid) = preview();
        nav.observe_cells(
            bot(2, 0),
            &grid,
            Advancement::Realtime,
            &[(BlockPos::new(0, 63, 1), NavCell::Water)],
        );
        let mut input = SimInput::new(true);
        input.handle_key(
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE),
            Instant::now(),
        );
        nav.input(false, input.nav_commands.drain(..));
        assert!(!nav.profile().allow_water && nav.preview.is_none());
        nav.input(false, [Command::Plan].into_iter());
        assert!(nav.message.contains("Unreachable"));
        nav.input(
            false,
            [Command::ToggleWater, Command::Plan, mode].into_iter(),
        );
        assert!(nav.profile().allow_water);
        let enter = nav
            .observe(bot(3, 0), &grid, Advancement::Realtime)
            .unwrap();
        // Approach the first swim waypoint from dry land without launching over it.
        assert!(enter.forward > 0.0 && !enter.jump);
        let mut floating = bot(4, 1);
        floating.y = 62.75;
        floating.in_water = true;
        floating.on_ground = false;
        assert_eq!(
            nav.observe(floating.clone(), &grid, Advancement::Realtime)
                .unwrap()
                .forward,
            0.0
        );
        floating.server_tick += 1;
        let exit = nav.observe(floating, &grid, Advancement::Realtime).unwrap();
        assert!(exit.forward > 0.0 && exit.jump);
        nav.observe(bot(6, 2), &grid, Advancement::Realtime);
        assert!(!nav.active() && nav.message.contains("Arrived"));
    }
}

#[test]
fn demo_rays_feed_real_visibility_fog_and_planner() {
    let slab = build_demo_slab().unwrap();
    let arena = ShmArena::open(&slab.path).unwrap();
    let mut mirror = WorldMirror::new();
    mirror.sync_from_arena(&arena);
    let grid = LocalChunkGrid::snapshot(&mirror, &arena, 0, 0.5, 0.5);
    let mut nav = Navigation::new(7, 32.0);
    let table = RetinaTable::default();
    for (n, pitch) in [52.0, 18.0].into_iter().enumerate() {
        let mut state = bot(n as u64, 0);
        state.pitch = pitch;
        nav.observe_world(state, &grid, &[], &table, Advancement::Realtime);
    }
    nav.input(false, [Command::Select, Command::Plan].into_iter());
    assert!(nav.preview.is_some(), "{}", nav.message);
    assert!(!nav.preview.as_ref().unwrap().steps.is_empty());
    nav.input(false, [Command::Execute].into_iter());
    let mut state = bot(2, 0);
    state.pitch = 18.0;
    let frame = nav
        .observe_world(state, &grid, &[], &table, Advancement::Realtime)
        .unwrap();
    assert!(frame.forward > 0.0);
    assert_eq!(nav.actor.active_execution().unwrap().sequence(), 1);
    let stop = nav.input(true, std::iter::empty()).unwrap();
    assert_eq!(stop.forward, 0.0);
    assert_eq!(nav.actor.control_epoch().generation(), 1);
    nav.input(false, [Command::Dynamic].into_iter());
    let mut state = bot(3, 0);
    state.pitch = 18.0;
    assert!(
        nav.observe_world(state, &grid, &[], &table, Advancement::Realtime)
            .unwrap()
            .forward
            > 0.0
    );
    assert_eq!(nav.actor.active_execution().unwrap().sequence(), 2);
}
