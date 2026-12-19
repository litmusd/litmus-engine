use super::*;
use crate::ipc::proto::v1::InventoryState;

#[test]
fn inventory_is_carried_only_with_a_matching_nonzero_hash() {
    let mut actor = BotActor::new(BotId(1));
    let hits = floor();
    for (tick, hash, payload, expected) in [
        (1, 10, Some(2), Some(2)),
        (2, 10, None, Some(2)),
        (2, 20, Some(4), Some(2)), // stale
        (3, 20, None, None),       // missing delta
        (4, 10, None, None),       // don't resurrect discarded snapshots
        (5, 20, Some(3), Some(3)),
        (6, 0, None, None), // disabled
        (7, 20, Some(5), Some(5)),
    ] {
        let mut input = view(tick, 0, &hits);
        input.state.inventory_hash = hash;
        input.state.inventory = payload.map(|selected_slot| InventoryState {
            selected_slot,
            ..Default::default()
        });
        actor.tick(input);
        let state = actor.observation().unwrap().state;
        assert_eq!(
            state.inventory.as_ref().map(|inv| inv.selected_slot),
            expected
        );
    }
    actor.reset();
    assert!(actor.observation().is_none() && actor.perception_debug().is_none());
    let mut input = view(1, 0, &hits);
    input.state.inventory_hash = 20;
    actor.tick(input);
    assert!(actor.observation().unwrap().state.inventory.is_none());
}

#[test]
fn dead_observations_cannot_see_learn_or_carry_inventory_across_lives() {
    let mut actor = ready();
    let hits = floor();
    let mut live = view(11, 0, &hits);
    live.state.inventory_hash = 7;
    live.state.inventory = Some(InventoryState::default());
    actor.tick(live);
    let mut dead = view(12, 10, &hits);
    dead.state.is_alive = false;
    dead.state.inventory_hash = 7;
    dead.state.raycast = Some(Default::default());
    actor.tick(dead);
    let obs = actor.observation().unwrap();
    assert!(obs.state.inventory.is_none() && obs.state.raycast.is_none());
    assert!(obs.visible_entities.is_empty());
    let debug = actor.perception_debug().unwrap();
    assert!(!debug.visibility.is_current(obs.state));
    assert!(!debug.hits.get(0, 0).hit);
    assert!(debug.fog.is_standable(0, 64, 2));
    assert!(!debug.fog.is_standable(0, 64, 10));
    let mut respawn = view(13, 0, &hits);
    respawn.state.inventory_hash = 7;
    actor.tick(respawn);
    assert!(actor.observation().unwrap().state.inventory.is_none());
    actor
        .start_operation(actor.control_epoch(), request())
        .unwrap();
}

#[test]
fn borrowed_views_reflect_latest_observation_and_command_state() {
    let mut actor = ready();
    let id = actor
        .start_operation(actor.control_epoch(), request())
        .unwrap();
    let obs = actor.observation().unwrap();
    assert_eq!(obs.server_tick, 10);
    assert_eq!(obs.bot_id, actor.id());
    assert_eq!(obs.active_execution, Some(id));
    let debug = actor.perception_debug().unwrap();
    assert!(debug.visibility.is_current(obs.state));
    assert!(debug.hits.get(0, 0).hit && debug.fog.is_standable(0, 64, 2));
    actor.cancel_operation(obs.control_epoch, id).unwrap();
    assert!(actor.observation().unwrap().active_execution.is_none());
}
