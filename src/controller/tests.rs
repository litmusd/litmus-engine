use super::*;
use litmus_engine::runtime::OperationRequest;

#[test]
fn reads_public_info_fixture() {
    let (mut client, mut server) = UnixStream::pair().unwrap();
    client.write_all(&[4, 0, 0, 0, 8, 42, 0x1a, 0]).unwrap();
    let req = read_request(&mut server).unwrap();
    assert_eq!(req.request_id, 42);
    assert!(matches!(req.call, Some(Call::GetEngineInfo(_))));
}

#[test]
fn rejects_wrong_token_before_dispatch() {
    let (mut client, server) = UnixStream::pair().unwrap();
    let (tx, rx) = mpsc::sync_channel(1);
    let req = Request {
        request_id: 8,
        call: Some(Call::Authenticate("wrong".into())),
    }
    .encode_to_vec();
    client.write_all(&(req.len() as u32).to_le_bytes()).unwrap();
    client.write_all(&req).unwrap();
    connection(server, "expected", &tx, &Events::default()).unwrap();
    let mut data = vec![];
    client.read_to_end(&mut data).unwrap();
    assert_eq!(
        u32::from_le_bytes(data[..4].try_into().unwrap()) as usize,
        data.len() - 4
    );
    let r = Response::decode(&data[4..]).unwrap();
    assert_eq!(r.request_id, 8);
    assert!(matches!(r.body,Some(Body::Error(e)) if e.code=="unauthorized"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn oversized_frames_are_rejected_before_payload_read() {
    let (mut client, mut server) = UnixStream::pair().unwrap();
    client.write_all(&u32::MAX.to_le_bytes()).unwrap();
    assert!(read_request(&mut server).is_err());
}

#[test]
fn oversized_reply_preserves_request_id_and_next_frame() {
    let (mut client, mut server) = UnixStream::pair().unwrap();
    for (request_id, body) in [
        (
            12,
            Body::Bot(pb::Bot {
                name: "a".repeat(MAX_FRAME),
                ..Default::default()
            }),
        ),
        (13, Body::Ok(pb::Empty {})),
    ] {
        write_response(
            &mut server,
            Response {
                request_id,
                body: Some(body),
            },
        )
        .unwrap();
        let mut size = [0; 4];
        client.read_exact(&mut size).unwrap();
        let mut data = vec![0; u32::from_le_bytes(size) as usize];
        client.read_exact(&mut data).unwrap();
        let reply = Response::decode(&data[..]).unwrap();
        assert_eq!(reply.request_id, request_id);
        assert!(matches!(
            (request_id, reply.body),
            (12, Some(Body::Error(_))) | (13, Some(Body::Ok(_)))
        ));
    }
}

#[test]
fn movement_uses_the_walking_profile_and_explicit_water_policy() {
    for allow_water in [false, true] {
        let m = pb::MoveTo {
            x: 1,
            y: 64,
            z: 3,
            allow_water,
        };
        let op = api::operation(Some(pb::start::Operation::MoveTo(m))).unwrap();
        let OperationRequest::MoveTo(req) = op else {
            panic!()
        };
        assert_eq!(req.profile.allow_water, allow_water);
        assert!(!req.profile.allow_break && !req.profile.allow_place);
    }
    assert!(api::operation(Some(pb::start::Operation::Scan("typo".into()))).is_err());
}
