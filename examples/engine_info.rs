//! Query any Engine v1 endpoint; do not run alongside another controller.
use litmus_engine::engine_v1::{Empty, Request, Response, request::Call, response::Body};
use prost::Message;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn call(socket: &mut UnixStream, request_id: u64, call: Call) -> io::Result<Body> {
    let data = Request {
        request_id,
        call: Some(call),
    }
    .encode_to_vec();
    if data.len() > 1 << 20 {
        return Err(io::Error::other("request too large"));
    }
    socket.write_all(&(data.len() as u32).to_le_bytes())?;
    socket.write_all(&data)?;
    loop {
        let mut header = [0; 4];
        socket.read_exact(&mut header)?;
        let size = u32::from_le_bytes(header) as usize;
        if !(1..=1 << 20).contains(&size) {
            return Err(io::Error::other("invalid frame size"));
        }
        let mut bytes = vec![0; size];
        socket.read_exact(&mut bytes)?;
        let reply = Response::decode(&bytes[..])?;
        if reply.request_id == 0 {
            continue; // Unsolicited event, not a reply.
        }
        if reply.request_id != request_id {
            return Err(io::Error::other("unexpected reply ID"));
        }
        return match reply.body {
            Some(Body::Error(e)) => Err(io::Error::other(format!("{}: {}", e.code, e.message))),
            Some(body) => Ok(body),
            None => Err(io::Error::other("missing reply body")),
        };
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let token = std::env::var("LITMUS_CONTROLLER_TOKEN")?;
    let mut socket = UnixStream::connect(std::env::var("LITMUS_ENGINE_SOCKET")?)?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    socket.set_write_timeout(Some(Duration::from_secs(5)))?;
    if !matches!(
        call(&mut socket, 1, Call::Authenticate(token))?,
        Body::Ok(_)
    ) {
        return Err("expected authentication acknowledgement".into());
    }
    let Body::Info(info) = call(&mut socket, 42, Call::GetEngineInfo(Empty {}))? else {
        return Err("expected engine info".into());
    };
    println!("{}: {:?}", info.version, info.capabilities);
    Ok(())
}
