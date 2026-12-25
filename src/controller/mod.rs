//! One local controller. Socket threads never own actors or block the event drain.
mod api;
mod view;
mod pb {
    include!(concat!(env!("OUT_DIR"), "/litmus.engine.v1.rs"));
}

use super::CliArgs;
use litmus_engine::engine::{BotManager, DisconnectReason, EngineEvent, Gateway};
use pb::{Request, Response, request::Call, response::Body};
use prost::Message;
use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    mpsc::{self, SyncSender},
};
use std::thread;
use std::time::{Duration, Instant};

const MAX_FRAME: usize = 1 << 20;
type Job = (Request, SyncSender<Response>);

pub(super) struct Listener {
    path: PathBuf,
    requests: mpsc::Receiver<Job>,
    pub events: Events,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Clone, Default)]
pub(super) struct Events(Arc<Mutex<Option<SyncSender<Response>>>>);

impl Events {
    pub fn publish(&self, event: EngineEvent) {
        let guard = self.0.lock().unwrap();
        let Some(out) = guard.as_ref() else { return };
        for ev in view::events(event) {
            if out
                .try_send(Response {
                    request_id: 0,
                    body: Some(Body::Event(ev)),
                })
                .is_err()
            {
                eprintln!("[controller] live notification dropped: writer unavailable");
            }
        }
    }
}

pub(super) fn listen(path: &Path) -> io::Result<Listener> {
    let token = std::env::var("LITMUS_CONTROLLER_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| io::Error::other("set LITMUS_CONTROLLER_TOKEN for --controller-socket"))?;
    let socket = UnixListener::bind(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    let (tx, requests) = mpsc::sync_channel(32);
    let events = Events::default();
    let sink = events.clone();
    thread::Builder::new()
        .name("controller".into())
        .spawn(move || {
            for stream in socket.incoming() {
                let Ok(stream) = stream else { break };
                if let Err(err) = connection(stream, &token, &tx, &sink) {
                    eprintln!("[controller] {err}");
                }
                sink.0.lock().unwrap().take();
            }
        })?;
    Ok(Listener {
        path: path.to_owned(),
        requests,
        events,
    })
}

fn read_request(stream: &mut UnixStream) -> io::Result<Request> {
    let mut len = [0; 4];
    stream.read_exact(&mut len)?;
    let size = u32::from_le_bytes(len) as usize;
    if !(1..=MAX_FRAME).contains(&size) {
        return Err(io::Error::other("invalid controller frame length"));
    }
    let mut data = vec![0; size];
    stream.read_exact(&mut data)?;
    let req = Request::decode(&data[..])?;
    if req.request_id == 0 || req.call.is_none() {
        return Err(io::Error::other("missing controller request ID or call"));
    }
    Ok(req)
}

fn write_response(stream: &mut UnixStream, mut res: Response) -> io::Result<()> {
    if res.encoded_len() > MAX_FRAME {
        if res.request_id == 0 {
            eprintln!("[controller] oversized live notification dropped");
            return Ok(());
        }
        res.body = Some(Body::Error(api::error(
            "upstream",
            "response exceeds frame limit",
        )));
    }
    let data = res.encode_to_vec();
    stream.write_all(&(data.len() as u32).to_le_bytes())?;
    stream.write_all(&data)
}

fn connection(
    mut stream: UnixStream,
    token: &str,
    tx: &SyncSender<Job>,
    sink: &Events,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let req = read_request(&mut stream)?;
    let valid = matches!(req.call, Some(Call::Authenticate(ref t)) if t == token);
    let body = if valid {
        Body::Ok(pb::Empty {})
    } else {
        Body::Error(api::error("unauthorized", "authentication required"))
    };
    write_response(
        &mut stream,
        Response {
            request_id: req.request_id,
            body: Some(body),
        },
    )?;
    if !valid {
        return Ok(());
    }
    stream.set_read_timeout(None)?;
    let mut writer = stream.try_clone()?;
    let (out, rx) = mpsc::sync_channel(256);
    thread::spawn(move || {
        for res in rx {
            if write_response(&mut writer, res).is_err() {
                let _ = writer.shutdown(std::net::Shutdown::Both);
                break;
            }
        }
    });
    *sink.0.lock().unwrap() = Some(out.clone());
    loop {
        let req = read_request(&mut stream)?;
        tx.send((req, out.clone()))
            .map_err(|_| io::Error::other("engine stopped"))?;
    }
}

impl Listener {
    // Only the existing session owner mutates the manager or the attached bot list.
    pub fn serve(
        &self,
        cfg: &CliArgs,
        gw: &Gateway,
        mgr: &mut BotManager,
        names: &mut BTreeMap<u32, String>,
    ) -> DisconnectReason {
        let mut last = Instant::now();
        loop {
            match gw.disconnect_rx().try_recv() {
                Ok(reason) => return reason,
                Err(mpsc::TryRecvError::Disconnected) => return DisconnectReason::Closed,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            if cfg.diagnostics && last.elapsed() >= Duration::from_secs(10) {
                eprintln!("[engine] workers={:?}", mgr.worker_stats());
                last = Instant::now();
            }
            match self.requests.recv_timeout(Duration::from_millis(100)) {
                Ok((req, out)) => {
                    let body = api::dispatch(req.call.unwrap(), cfg, gw, mgr, names)
                        .unwrap_or_else(Body::Error);
                    let _ = out.send(Response {
                        request_id: req.request_id,
                        body: Some(body),
                    });
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return DisconnectReason::Closed,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;
