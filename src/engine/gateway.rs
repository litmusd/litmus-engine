use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufReader, BufWriter};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use prost::Message;

use crate::ipc::frame::{
    Frame, FrameError, MessageType, PROTOCOL_VERSION, read_frame, write_frame,
};
use crate::ipc::proto::v1;
use crate::ipc::{ClientError, ServerPush};
use crate::runtime::Advancement;
use crate::vision::{ShmArena, ShmArenaDescriptor, ShmError};

use super::{ActionOutput, BotManager, Router, SharedWorld, StateInput};

#[derive(Clone)]
pub struct GatewayConfig {
    pub socket_path: PathBuf,
    pub token: String,
    pub client_name: String,
    pub write_timeout: Duration,
    pub rpc_timeout: Duration,
}

impl GatewayConfig {
    pub fn new(socket_path: impl Into<PathBuf>, token: impl Into<String>) -> Self {
        Self {
            socket_path: socket_path.into(),
            token: token.into(),
            client_name: "litmus-engine".to_string(),
            write_timeout: Duration::from_secs(2),
            rpc_timeout: Duration::from_secs(5),
        }
    }
}

impl fmt::Debug for GatewayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatewayConfig")
            .field("socket_path", &self.socket_path)
            .field("token", &"<redacted>")
            .field("client_name", &self.client_name)
            .field("write_timeout", &self.write_timeout)
            .field("rpc_timeout", &self.rpc_timeout)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisconnectReason {
    ServerShutdown(String),
    Closed,
    Error(String),
}

#[derive(Debug)]
pub enum GatewayError {
    Client(ClientError),
    Shm(ShmError),
    MissingShmArena,
    NotConnected,
    RpcTimeout,
    Disconnected,
}

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Client(err) => write!(f, "{err}"),
            Self::Shm(err) => write!(f, "SHM error: {err:?}"),
            Self::MissingShmArena => write!(f, "server did not advertise an SHM arena"),
            Self::NotConnected => write!(f, "gateway is not connected"),
            Self::RpcTimeout => write!(f, "server RPC timed out"),
            Self::Disconnected => write!(f, "server connection lost"),
        }
    }
}

impl std::error::Error for GatewayError {}

impl From<ClientError> for GatewayError {
    fn from(err: ClientError) -> Self {
        Self::Client(err)
    }
}

impl From<FrameError> for GatewayError {
    fn from(err: FrameError) -> Self {
        Self::Client(ClientError::Frame(err))
    }
}

impl From<io::Error> for GatewayError {
    fn from(err: io::Error) -> Self {
        Self::Client(ClientError::Io(err))
    }
}

impl From<prost::DecodeError> for GatewayError {
    fn from(err: prost::DecodeError) -> Self {
        Self::Client(ClientError::Decode(err))
    }
}

impl From<ShmError> for GatewayError {
    fn from(err: ShmError) -> Self {
        Self::Shm(err)
    }
}

struct ActiveWriter {
    session_id: u64,
    writer: BufWriter<UnixStream>,
}

impl ActiveWriter {
    fn shutdown_socket(&self) {
        let _ = self.writer.get_ref().shutdown(Shutdown::Both);
    }
}

type PendingRpcMap = HashMap<u32, SyncSender<Result<Frame, GatewayError>>>;

/// Split blocking UDS gateway: one persistent action-writer thread and one per-connection
/// reader thread on a cloned `UnixStream`, so stalled reads never block outgoing stops.
pub struct Gateway {
    world: Arc<SharedWorld>,
    router: Router,
    session_id: Arc<AtomicU64>,
    active_writer: Arc<Mutex<Option<ActiveWriter>>>,
    pending_rpcs: Arc<Mutex<PendingRpcMap>>,
    next_seq: Arc<AtomicU32>,
    disconnect_tx: SyncSender<DisconnectReason>,
    disconnect_rx: Receiver<DisconnectReason>,
    stop_writer: Arc<AtomicBool>,
    writer_thread: Option<JoinHandle<()>>,
    reader_thread: Option<JoinHandle<()>>,
    rpc_timeout: Duration,
}

impl Gateway {
    pub fn new(
        actions_rx: Receiver<ActionOutput>,
        session_id: Arc<AtomicU64>,
        world: Arc<SharedWorld>,
        router: Router,
    ) -> Self {
        let active_writer = Arc::new(Mutex::new(None));
        let pending_rpcs = Arc::new(Mutex::new(HashMap::new()));
        let next_seq = Arc::new(AtomicU32::new(1));
        let (disconnect_tx, disconnect_rx) = mpsc::sync_channel(16);
        let stop_writer = Arc::new(AtomicBool::new(false));

        let writer_thread = spawn_action_writer(
            actions_rx,
            Arc::clone(&session_id),
            Arc::clone(&active_writer),
            Arc::clone(&next_seq),
            Arc::clone(&stop_writer),
        );

        Self {
            world,
            router,
            session_id,
            active_writer,
            pending_rpcs,
            next_seq,
            disconnect_tx,
            disconnect_rx,
            stop_writer,
            writer_thread: Some(writer_thread),
            reader_thread: None,
            rpc_timeout: Duration::from_secs(5),
        }
    }

    pub fn disconnect_rx(&self) -> &Receiver<DisconnectReason> {
        &self.disconnect_rx
    }

    /// Connects to `cfg.socket_path`, completes `AUTH_REQ`/`AUTH_OK`, attaches the verified
    /// SHM arena to `SharedWorld`, installs the session writer, and starts the reader thread.
    pub fn connect(
        &mut self,
        cfg: &GatewayConfig,
        session_id: u64,
    ) -> Result<v1::AuthResponse, GatewayError> {
        self.close_session();
        self.rpc_timeout = cfg.rpc_timeout;

        let write_stream = UnixStream::connect(&cfg.socket_path)?;
        write_stream.set_write_timeout(Some(cfg.write_timeout))?;
        let read_stream = write_stream.try_clone()?;
        read_stream.set_read_timeout(Some(cfg.rpc_timeout))?;

        let mut writer = BufWriter::new(write_stream);
        let mut reader = BufReader::new(read_stream);

        let auth_seq = alloc_seq(&self.next_seq);
        let auth_req = v1::AuthRequest {
            protocol_version: PROTOCOL_VERSION as u32,
            token: cfg.token.clone(),
            supports_lz4: false,
            client_name: cfg.client_name.clone(),
            supports_shm: true,
        };
        let req_frame = Frame::request(MessageType::AuthReq, auth_seq, auth_req.encode_to_vec());
        write_frame(&mut writer, &req_frame)?;

        let mut buffered_pushes = Vec::new();
        let auth_resp = loop {
            let incoming = read_frame(&mut reader)?;
            if incoming.msg_type == MessageType::ServerShutdown {
                let reason = v1::ServerShutdown::decode(incoming.payload.as_slice())
                    .map(|s| s.reason)
                    .unwrap_or_else(|_| "server shutdown".to_string());
                return Err(ClientError::ServerShutdown(reason).into());
            }
            if incoming.is_response() && incoming.seq_id == auth_seq {
                let frame = check_response(incoming, MessageType::AuthOk)?;
                break v1::AuthResponse::decode(frame.payload.as_slice())?;
            }
            buffered_pushes.push(incoming);
        };

        let arena_info = auth_resp
            .shm_arena
            .as_ref()
            .ok_or(GatewayError::MissingShmArena)?;
        let arena = ShmArena::open_verified(&ShmArenaDescriptor::from(arena_info))?;
        self.world.attach_shm(arena, &auth_resp.dimensions);

        reader.get_ref().set_read_timeout(None)?;

        // Drain any stale disconnect notifications from a previous session before installing.
        while self.disconnect_rx.try_recv().is_ok() {}

        {
            let mut guard = self.active_writer.lock().expect("active writer poisoned");
            *guard = Some(ActiveWriter { session_id, writer });
        }

        let reader_thread = spawn_reader(
            session_id,
            reader,
            buffered_pushes,
            Arc::clone(&self.active_writer),
            Arc::clone(&self.pending_rpcs),
            Arc::clone(&self.world),
            self.router.clone(),
            self.disconnect_tx.clone(),
        );
        self.reader_thread = Some(reader_thread);
        Ok(auth_resp)
    }

    pub fn list_bots(&self) -> Result<Vec<v1::BotSummary>, GatewayError> {
        let resp = self.rpc(
            MessageType::BotList,
            MessageType::BotList,
            &v1::BotListRequest {},
        )?;
        Ok(v1::BotListResponse::decode(resp.payload.as_slice())?.bots)
    }

    pub fn spawn_bot(
        &self,
        req: v1::BotSpawnRequest,
    ) -> Result<v1::BotSpawnResponse, GatewayError> {
        let resp = self.rpc(MessageType::BotSpawn, MessageType::BotSpawn, &req)?;
        Ok(v1::BotSpawnResponse::decode(resp.payload.as_slice())?)
    }

    pub fn despawn_bot(
        &self,
        bot_id: u32,
        reason: impl Into<String>,
    ) -> Result<v1::BotDespawnResponse, GatewayError> {
        let req = v1::BotDespawnRequest {
            bot_id,
            reason: reason.into(),
        };
        let resp = self.rpc(MessageType::BotDespawn, MessageType::BotDespawn, &req)?;
        Ok(v1::BotDespawnResponse::decode(resp.payload.as_slice())?)
    }

    pub fn set_observation_profile(
        &self,
        profile: v1::ObservationProfile,
    ) -> Result<v1::SetObservationProfileResponse, GatewayError> {
        let req = v1::SetObservationProfileRequest {
            profile: Some(profile),
        };
        let resp = self.rpc(MessageType::SetObsProfile, MessageType::SetObsProfile, &req)?;
        Ok(v1::SetObservationProfileResponse::decode(
            resp.payload.as_slice(),
        )?)
    }

    pub fn control_tick(
        &self,
        mode: v1::TickMode,
        step_ticks: u32,
    ) -> Result<v1::TickControlResponse, GatewayError> {
        let req = v1::TickControlRequest {
            mode: mode as i32,
            step_ticks,
        };
        let resp = self.rpc(
            MessageType::TickControlReq,
            MessageType::TickControlResp,
            &req,
        )?;
        Ok(v1::TickControlResponse::decode(resp.payload.as_slice())?)
    }

    /// Tears down the current connection, joins the reader thread, resets workers for the next
    /// session, and clears the shared world mirror. Returns the new session ID.
    pub fn disconnect_and_reset(
        &mut self,
        manager: &mut BotManager,
    ) -> Result<u64, super::EngineError> {
        self.close_session();
        let next_session = manager.on_disconnect()?;
        self.world.clear();
        Ok(next_session)
    }

    pub fn shutdown(&mut self) {
        self.stop_writer.store(true, Ordering::Release);
        self.close_session();
        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }
    }

    fn close_session(&mut self) {
        if let Some(active) = self
            .active_writer
            .lock()
            .expect("active writer poisoned")
            .take()
        {
            active.shutdown_socket();
        }
        fail_pending_rpcs(&self.pending_rpcs);
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        // Keep current session visible only to matching writers.
        let _ = self.session_id.load(Ordering::Acquire);
    }

    fn rpc<M: Message>(
        &self,
        req_type: MessageType,
        expected_resp: MessageType,
        msg: &M,
    ) -> Result<Frame, GatewayError> {
        let seq_id = alloc_seq(&self.next_seq);
        let frame = Frame::request(req_type, seq_id, msg.encode_to_vec());
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending_rpcs
            .lock()
            .expect("pending RPC map poisoned")
            .insert(seq_id, tx);

        let write_result = {
            let mut guard = self.active_writer.lock().expect("active writer poisoned");
            match guard.as_mut() {
                Some(active) => match write_frame(&mut active.writer, &frame) {
                    Ok(()) => Ok(()),
                    Err(err) => {
                        if let Some(dead) = guard.take() {
                            dead.shutdown_socket();
                        }
                        Err(GatewayError::from(err))
                    }
                },
                None => Err(GatewayError::NotConnected),
            }
        };

        if let Err(err) = write_result {
            self.pending_rpcs
                .lock()
                .expect("pending RPC map poisoned")
                .remove(&seq_id);
            return Err(err);
        }

        match rx.recv_timeout(self.rpc_timeout) {
            Ok(Ok(resp)) => check_response(resp, expected_resp),
            Ok(Err(err)) => Err(err),
            Err(RecvTimeoutError::Timeout) => {
                self.pending_rpcs
                    .lock()
                    .expect("pending RPC map poisoned")
                    .remove(&seq_id);
                Err(GatewayError::RpcTimeout)
            }
            Err(RecvTimeoutError::Disconnected) => Err(GatewayError::Disconnected),
        }
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn alloc_seq(counter: &AtomicU32) -> u32 {
    loop {
        let cur = counter.fetch_add(1, Ordering::Relaxed);
        if cur != 0 {
            return cur;
        }
    }
}

fn check_response(incoming: Frame, expected_resp: MessageType) -> Result<Frame, GatewayError> {
    if incoming.is_error() || incoming.msg_type == MessageType::Error {
        let err = v1::ErrorPayload::decode(incoming.payload.as_slice())?;
        return Err(ClientError::ServerError {
            code: err.code,
            message: err.message,
        }
        .into());
    }
    if incoming.msg_type != expected_resp {
        return Err(ClientError::UnexpectedResponse {
            expected: expected_resp,
            actual: incoming.msg_type,
        }
        .into());
    }
    Ok(incoming)
}

fn fail_pending_rpcs(pending: &Mutex<PendingRpcMap>) {
    let mut guard = pending.lock().expect("pending RPC map poisoned");
    for (_, tx) in guard.drain() {
        let _ = tx.send(Err(GatewayError::Disconnected));
    }
}

fn spawn_action_writer(
    actions_rx: Receiver<ActionOutput>,
    session_id: Arc<AtomicU64>,
    active_writer: Arc<Mutex<Option<ActiveWriter>>>,
    next_seq: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("litmus-gateway-writer".to_string())
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match actions_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(action) => {
                        if action.session_id != session_id.load(Ordering::Acquire) {
                            continue;
                        }
                        let seq_id = alloc_seq(&next_seq);
                        let frame = Frame::request(
                            MessageType::BotActionFrame,
                            seq_id,
                            action.frame.encode_to_vec(),
                        );
                        let mut guard = active_writer.lock().expect("active writer poisoned");
                        if let Some(active) = guard.as_mut()
                            && active.session_id == action.session_id
                            && write_frame(&mut active.writer, &frame).is_err()
                            && let Some(dead) = guard.take()
                        {
                            dead.shutdown_socket();
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .expect("spawn litmus gateway writer thread")
}

#[allow(clippy::too_many_arguments)]
fn spawn_reader(
    session_id: u64,
    mut reader: BufReader<UnixStream>,
    buffered_pushes: Vec<Frame>,
    active_writer: Arc<Mutex<Option<ActiveWriter>>>,
    pending_rpcs: Arc<Mutex<PendingRpcMap>>,
    world: Arc<SharedWorld>,
    router: Router,
    disconnect_tx: SyncSender<DisconnectReason>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("litmus-gateway-reader".to_string())
        .spawn(move || {
            for frame in buffered_pushes {
                if let Some(reason) = dispatch_incoming(frame, &pending_rpcs, &world, &router) {
                    cleanup_reader(
                        session_id,
                        &active_writer,
                        &pending_rpcs,
                        &disconnect_tx,
                        reason,
                    );
                    return;
                }
            }

            let reason = loop {
                match read_frame(&mut reader) {
                    Ok(frame) => {
                        if let Some(stop_reason) =
                            dispatch_incoming(frame, &pending_rpcs, &world, &router)
                        {
                            break stop_reason;
                        }
                    }
                    Err(FrameError::Io(err))
                        if matches!(
                            err.kind(),
                            io::ErrorKind::UnexpectedEof
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::BrokenPipe
                        ) =>
                    {
                        break DisconnectReason::Closed;
                    }
                    Err(err) => {
                        break DisconnectReason::Error(err.to_string());
                    }
                }
            };

            cleanup_reader(
                session_id,
                &active_writer,
                &pending_rpcs,
                &disconnect_tx,
                reason,
            );
        })
        .expect("spawn litmus gateway reader thread")
}

fn dispatch_incoming(
    frame: Frame,
    pending_rpcs: &Mutex<PendingRpcMap>,
    world: &SharedWorld,
    router: &Router,
) -> Option<DisconnectReason> {
    if frame.msg_type == MessageType::ServerShutdown {
        let msg = v1::ServerShutdown::decode(frame.payload.as_slice())
            .map(|s| s.reason)
            .unwrap_or_else(|_| "server shutdown".to_string());
        return Some(DisconnectReason::ServerShutdown(msg));
    }
    if frame.is_response() {
        if let Some(tx) = pending_rpcs
            .lock()
            .expect("pending RPC map poisoned")
            .remove(&frame.seq_id)
        {
            let _ = tx.send(Ok(frame));
        }
        return None;
    }
    match ServerPush::decode_frame(&frame) {
        Ok(ServerPush::PaletteSync(sync)) => world.apply_palette(&sync),
        Ok(ServerPush::ShmSectionBatch(batch)) => {
            world.ingest_shm_batch(&batch);
        }
        Ok(ServerPush::EntitySnapshot(batch)) => world.ingest_entities(&batch),
        Ok(ServerPush::BotEventBatch(batch)) => {
            router.route_events(batch);
        }
        Ok(ServerPush::BotTickState(state)) => {
            router.route_state(StateInput {
                state,
                advancement: Advancement::Realtime,
            });
        }
        Ok(ServerPush::ServerShutdown(s)) => {
            return Some(DisconnectReason::ServerShutdown(s.reason));
        }
        Ok(ServerPush::ChunkSectionData(_) | ServerPush::BlockDeltaBatch(_)) => {}
        Err(err) => return Some(DisconnectReason::Error(err.to_string())),
    }
    None
}

fn cleanup_reader(
    session_id: u64,
    active_writer: &Mutex<Option<ActiveWriter>>,
    pending_rpcs: &Mutex<PendingRpcMap>,
    disconnect_tx: &SyncSender<DisconnectReason>,
    reason: DisconnectReason,
) {
    {
        let mut guard = active_writer.lock().expect("active writer poisoned");
        if guard.as_ref().is_some_and(|w| w.session_id == session_id)
            && let Some(active) = guard.take()
        {
            active.shutdown_socket();
        }
    }
    fail_pending_rpcs(pending_rpcs);
    let _ = disconnect_tx.try_send(reason);
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64};
    use std::time::{SystemTime, UNIX_EPOCH};

    use memmap2::MmapMut;

    use super::*;
    use crate::engine::{BotCommand, CommandError, CommandReply, EngineConfig};
    use crate::nav::BlockPos;
    use crate::operation::{
        InterruptReason, MoveToRequest, OperationRejection, OperationStatus, WaitRequest,
    };
    use crate::runtime::{BotId, OperationRequest, StartError};
    use crate::vision::{
        HEADER_SIZE, LIGHT_PLANE_BYTES, MASK_PLANE_BYTES, META_STRIDE, SHM_MAGIC, SHM_VERSION,
        SLOT_STRIDE, STATE_ID_PLANE_BYTES, SectionKey, SemanticFlags, local_index,
    };

    struct TempSocket {
        path: PathBuf,
    }

    impl TempSocket {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "litmus_gw_{label}_{}_{}_{}.sock",
                std::process::id(),
                nanos,
                id
            ));
            let _ = std::fs::remove_file(&path);
            Self { path }
        }
    }

    impl Drop for TempSocket {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    struct TempShm {
        path: PathBuf,
        mmap: MmapMut,
        meta_offset: usize,
        masks_offset: usize,
        state_ids_offset: usize,
        total_bytes: usize,
        slot_count: u32,
    }

    impl Drop for TempShm {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    impl TempShm {
        fn create(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "litmus_gw_shm_{label}_{}_{}_{}.shm",
                std::process::id(),
                nanos,
                id
            ));
            let slot_count = 4u32;
            let slots = slot_count as usize;
            let meta_offset = HEADER_SIZE;
            let masks_offset =
                (meta_offset + slots * META_STRIDE).div_ceil(HEADER_SIZE) * HEADER_SIZE;
            let state_ids_offset = masks_offset + slots * MASK_PLANE_BYTES;
            let sky_light_offset = state_ids_offset + slots * STATE_ID_PLANE_BYTES;
            let block_light_offset = sky_light_offset + slots * LIGHT_PLANE_BYTES;
            let total_bytes = block_light_offset + slots * LIGHT_PLANE_BYTES;

            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            file.set_len(total_bytes as u64).unwrap();

            let mut mmap = unsafe { MmapMut::map_mut(&file).unwrap() };
            mmap[0..8].copy_from_slice(&SHM_MAGIC.to_le_bytes());
            mmap[8..12].copy_from_slice(&SHM_VERSION.to_le_bytes());
            mmap[12..16].copy_from_slice(&slot_count.to_le_bytes());
            mmap[16..20].copy_from_slice(&(SLOT_STRIDE as u32).to_le_bytes());
            mmap[20..24].copy_from_slice(&(META_STRIDE as u32).to_le_bytes());
            mmap[24..32].copy_from_slice(&(meta_offset as u64).to_le_bytes());
            mmap[32..40].copy_from_slice(&(masks_offset as u64).to_le_bytes());
            mmap[56..64].copy_from_slice(&(masks_offset as u64).to_le_bytes());
            mmap[64..72].copy_from_slice(&(state_ids_offset as u64).to_le_bytes());
            mmap[72..80].copy_from_slice(&(sky_light_offset as u64).to_le_bytes());
            mmap[80..88].copy_from_slice(&(block_light_offset as u64).to_le_bytes());

            let mut shm = Self {
                path,
                mmap,
                meta_offset,
                masks_offset,
                state_ids_offset,
                total_bytes,
                slot_count,
            };
            shm.write_floor(0, 2, SectionKey::new(0, 0, 3, 0), 15);
            shm
        }

        fn info(&self) -> v1::ShmArenaInfo {
            v1::ShmArenaInfo {
                path: self.path.to_string_lossy().into_owned(),
                size_bytes: self.total_bytes as u64,
                meta_offset: self.meta_offset as u64,
                data_offset: self.masks_offset as u64,
                slot_count: self.slot_count,
                slot_stride: SLOT_STRIDE as u32,
            }
        }

        fn write_floor(&mut self, slot: u32, generation: u64, key: SectionKey, local_y: usize) {
            let meta = self.meta_offset + (slot as usize) * META_STRIDE;
            let mask_base = self.masks_offset + (slot as usize) * MASK_PLANE_BYTES;
            let state_base = self.state_ids_offset + (slot as usize) * STATE_ID_PLANE_BYTES;

            let gen_atom = unsafe { &*(self.mmap.as_ptr().add(meta) as *const AtomicU64) };
            gen_atom.store(generation - 1, Ordering::Release);
            self.mmap[meta + 8..meta + 12].copy_from_slice(&key.dim_id.to_le_bytes());
            self.mmap[meta + 12..meta + 16].copy_from_slice(&key.chunk_x.to_le_bytes());
            self.mmap[meta + 16..meta + 20].copy_from_slice(&key.section_y.to_le_bytes());
            self.mmap[meta + 20..meta + 24].copy_from_slice(&key.chunk_z.to_le_bytes());
            let flags = unsafe { &*(self.mmap.as_ptr().add(meta + 24) as *const AtomicU32) };
            flags.store(0, Ordering::Release);

            let mut count = 0u16;
            for lz in 0..16 {
                for lx in 0..16 {
                    let idx = local_index(lx, local_y, lz);
                    let m =
                        unsafe { &*(self.mmap.as_ptr().add(mask_base + idx) as *const AtomicU8) };
                    m.store(SemanticFlags::SOLID.bits(), Ordering::Relaxed);
                    let s = unsafe {
                        &*(self.mmap.as_ptr().add(state_base + idx * 2) as *const AtomicU16)
                    };
                    s.store(1, Ordering::Relaxed);
                    count += 1;
                }
            }
            let non_empty = unsafe { &*(self.mmap.as_ptr().add(meta + 28) as *const AtomicU16) };
            non_empty.store(count, Ordering::Release);
            gen_atom.store(generation, Ordering::Release);
        }
    }

    fn push_frame<M: Message>(writer: &mut UnixStream, msg_type: MessageType, msg: &M) {
        let frame = Frame::request(msg_type, 0, msg.encode_to_vec());
        write_frame(writer, &frame).unwrap();
    }

    fn accept_and_auth(listener: &UnixListener, shm_info: v1::ShmArenaInfo) -> UnixStream {
        let (mut stream, _) = listener.accept().unwrap();
        let req = read_frame(&mut stream).unwrap();
        assert_eq!(req.msg_type, MessageType::AuthReq);
        let auth = v1::AuthRequest::decode(req.payload.as_slice()).unwrap();
        assert_eq!(auth.token, "secret-test-token");
        assert!(auth.supports_shm);

        let resp = v1::AuthResponse {
            server_version: "test".to_string(),
            mc_version: "1.20.1".to_string(),
            tps_target: 20.0,
            dimensions: vec!["minecraft:overworld".to_string()],
            palette_hash: 1,
            shm_arena: Some(shm_info),
        };
        write_frame(
            &mut stream,
            &Frame::response(MessageType::AuthOk, req.seq_id, resp.encode_to_vec()),
        )
        .unwrap();
        stream
    }

    fn tick_state(bot_id: u32, tick: u64) -> v1::BotTickState {
        v1::BotTickState {
            bot_id,
            server_tick: tick,
            dimension: "minecraft:overworld".to_string(),
            x: 2.5,
            y: 64.0,
            z: 2.5,
            yaw: 0.0,
            pitch: 35.0,
            is_alive: true,
            on_ground: true,
            health: 20.0,
            air: 300,
            ..Default::default()
        }
    }

    fn wait_for_start(
        mgr: &BotManager,
        handle: crate::engine::BotHandle,
        request: OperationRequest,
    ) -> crate::runtime::ExecutionId {
        for _ in 0..100 {
            let epoch = mgr.query_epoch(handle.bot_id).unwrap();
            match mgr.send_command(BotCommand::Start {
                handle,
                epoch,
                request,
            }) {
                Ok(CommandReply::Started { execution_id, .. }) => return execution_id,
                Err(CommandError::Start(StartError::Rejected(
                    OperationRejection::MissingObservation,
                ))) => {
                    thread::sleep(Duration::from_millis(5));
                }
                other => panic!("unexpected start result: {other:?}"),
            }
        }
        panic!("timed out waiting for first observation");
    }

    #[test]
    fn stalled_reads_do_not_block_outgoing_stop_and_two_bots_stay_isolated() {
        let sock = TempSocket::new("stalled_reads");
        let shm = TempShm::create("stalled_reads");
        let listener = UnixListener::bind(&sock.path).unwrap();
        let shm_info = shm.info();

        let peer = thread::spawn(move || {
            let mut stream = accept_and_auth(&listener, shm_info);
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();

            // Interleave pushes before answering BotList RPC.
            push_frame(
                &mut stream,
                MessageType::PaletteSync,
                &v1::PaletteSync {
                    palette_hash: 1,
                    entries: vec![v1::PaletteEntry {
                        state_id: 1,
                        block_name: "minecraft:stone".to_string(),
                        semantic_mask: SemanticFlags::SOLID.bits() as u32,
                    }],
                },
            );

            // Handle BotList RPC.
            let rpc = read_frame(&mut stream).unwrap();
            assert_eq!(rpc.msg_type, MessageType::BotList);
            push_frame(&mut stream, MessageType::BotTickState, &tick_state(1, 1));
            push_frame(&mut stream, MessageType::BotTickState, &tick_state(2, 1));
            let list = v1::BotListResponse {
                bots: vec![
                    v1::BotSummary {
                        bot_id: 1,
                        name: "b1".to_string(),
                        ..Default::default()
                    },
                    v1::BotSummary {
                        bot_id: 2,
                        name: "b2".to_string(),
                        ..Default::default()
                    },
                ],
            };
            // Use the reply as a reader fence: both ticks are routed before
            // list_bots returns. Stall all further writes while reading stops.
            push_frame(&mut stream, MessageType::BotTickState, &tick_state(1, 2));
            push_frame(&mut stream, MessageType::BotTickState, &tick_state(2, 2));
            write_frame(
                &mut stream,
                &Frame::response(MessageType::BotList, rpc.seq_id, list.encode_to_vec()),
            )
            .unwrap();

            let mut received = Vec::new();
            for _ in 0..2 {
                let frame = read_frame(&mut stream).unwrap();
                assert_eq!(frame.msg_type, MessageType::BotActionFrame);
                let action = v1::BotActionFrame::decode(frame.payload.as_slice()).unwrap();
                received.push(action);
            }
            received
        });

        let world = Arc::new(SharedWorld::default());
        let (actions_tx, actions_rx) = mpsc::sync_channel(128);
        let (events_tx, events_rx) = mpsc::sync_channel(128);
        let mut mgr = BotManager::new(
            EngineConfig {
                workers: 2,
                max_pending_events_per_bot: 16,
            },
            Arc::clone(&world),
            actions_tx,
            events_tx,
        )
        .unwrap();
        let mut gw = Gateway::new(
            actions_rx,
            mgr.session_id(),
            Arc::clone(&world),
            mgr.router(),
        );

        let cfg = GatewayConfig::new(&sock.path, "secret-test-token");
        // Verify Debug redacts token.
        assert!(!format!("{cfg:?}").contains("secret-test-token"));

        gw.connect(&cfg, mgr.current_session()).unwrap();

        let h1 = mgr.add_bot(BotId(1)).unwrap();
        let h2 = mgr.add_bot(BotId(2)).unwrap();

        let bots = gw.list_bots().unwrap();
        assert_eq!(bots.len(), 2);
        mgr.sync(); // Tick 2 must not race admission and emit a pre-cancel movement.

        // Start MoveTo on bot 1 and Wait on bot 2.
        let exec1 = wait_for_start(
            &mgr,
            h1,
            OperationRequest::MoveTo(MoveToRequest::walking(BlockPos::new(2, 64, 5))),
        );
        let exec2 = wait_for_start(&mgr, h2, OperationRequest::Wait(WaitRequest { ticks: 50 }));

        // Peer is now stalled on writes (reader thread blocked in read_frame).
        // Cancel both bots and verify both stop frames still arrive promptly!
        let e1 = mgr.query_epoch(BotId(1)).unwrap();
        mgr.send_command(BotCommand::Cancel {
            handle: h1,
            epoch: e1,
            execution_id: exec1,
        })
        .unwrap();
        let e2 = mgr.query_epoch(BotId(2)).unwrap();
        mgr.send_command(BotCommand::Cancel {
            handle: h2,
            epoch: e2,
            execution_id: exec2,
        })
        .unwrap();

        let received = peer.join().unwrap();
        assert_eq!(received.len(), 2);
        let mut bot_ids: Vec<u32> = received.iter().map(|a| a.bot_id).collect();
        bot_ids.sort_unstable();
        assert_eq!(bot_ids, vec![1, 2]);
        assert!(received.iter().all(|a| a.has_movement && a.forward == 0.0));

        let ev1 = events_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let ev2 = events_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(ev1.result.unwrap().status, OperationStatus::Cancelled);
        assert_eq!(ev2.result.unwrap().status, OperationStatus::Cancelled);

        gw.shutdown();
        mgr.shutdown();
    }

    #[test]
    fn disconnect_and_reconnect_drops_stale_frames_and_waits_for_fresh_state() {
        let sock = TempSocket::new("reconnect");
        let shm = TempShm::create("reconnect");
        let listener = UnixListener::bind(&sock.path).unwrap();
        let shm_info1 = shm.info();
        let shm_info2 = shm.info();

        let (first_tx, first_rx) = mpsc::sync_channel::<()>(1);
        let (peer_drop_tx, peer_drop_rx) = mpsc::sync_channel::<()>(1);
        let (peer_s2_tick_tx, peer_s2_tick_rx) = mpsc::sync_channel::<()>(1);

        let peer = thread::spawn(move || {
            // Session 1: auth, send tick 1, wait for signal, then send ServerShutdown & close.
            {
                let mut s1 = accept_and_auth(&listener, shm_info1);
                first_rx.recv().unwrap();
                push_frame(&mut s1, MessageType::BotTickState, &tick_state(1, 10));
                peer_drop_rx.recv().unwrap();
                push_frame(
                    &mut s1,
                    MessageType::ServerShutdown,
                    &v1::ServerShutdown {
                        reason: "restart".to_string(),
                    },
                );
            }

            // Session 2: accept reconnect, wait until client verifies MissingObservation,
            // then send fresh tick 1 and read the stop frame from session 2.
            let mut s2 = accept_and_auth(&listener, shm_info2);
            s2.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            peer_s2_tick_rx.recv().unwrap();
            push_frame(&mut s2, MessageType::BotTickState, &tick_state(1, 1));
            let frame = read_frame(&mut s2).unwrap();
            assert_eq!(frame.msg_type, MessageType::BotActionFrame);
            v1::BotActionFrame::decode(frame.payload.as_slice()).unwrap()
        });

        let world = Arc::new(SharedWorld::default());
        let (actions_tx, actions_rx) = mpsc::sync_channel(128);
        let (events_tx, events_rx) = mpsc::sync_channel(128);
        let mut mgr = BotManager::new(
            EngineConfig {
                workers: 2,
                max_pending_events_per_bot: 16,
            },
            Arc::clone(&world),
            actions_tx,
            events_tx,
        )
        .unwrap();
        let mut gw = Gateway::new(
            actions_rx,
            mgr.session_id(),
            Arc::clone(&world),
            mgr.router(),
        );
        let cfg = GatewayConfig::new(&sock.path, "secret-test-token");

        // Session 1
        gw.connect(&cfg, mgr.current_session()).unwrap();
        let h1 = mgr.add_bot(BotId(1)).unwrap();
        first_tx.send(()).unwrap();
        let _exec1 = wait_for_start(&mgr, h1, OperationRequest::Wait(WaitRequest { ticks: 50 }));

        // Trigger server shutdown on session 1.
        peer_drop_tx.send(()).unwrap();
        let reason = gw
            .disconnect_rx()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            reason,
            DisconnectReason::ServerShutdown("restart".to_string())
        );

        let next_session = gw.disconnect_and_reset(&mut mgr).unwrap();
        assert_eq!(next_session, 2);
        let ev = events_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(
            ev.result.unwrap().status,
            OperationStatus::Interrupted(InterruptReason::ControllerStop)
        );

        // Reconnect on session 2 with reused BotId(1).
        gw.connect(&cfg, mgr.current_session()).unwrap();
        let h2 = mgr.add_bot(BotId(1)).unwrap();
        assert_ne!(h2.actor_gen, h1.actor_gen);

        // Before any session-2 state arrives, Start must fail with MissingObservation.
        let epoch2 = mgr.query_epoch(BotId(1)).unwrap();
        assert_eq!(
            mgr.send_command(BotCommand::Start {
                handle: h2,
                epoch: epoch2,
                request: OperationRequest::Wait(WaitRequest { ticks: 5 }),
            }),
            Err(CommandError::Start(StartError::Rejected(
                OperationRejection::MissingObservation
            )))
        );

        // Let peer send fresh session-2 tick, then start & cancel to verify session-2 actions work.
        peer_s2_tick_tx.send(()).unwrap();
        let exec2 = wait_for_start(&mgr, h2, OperationRequest::Wait(WaitRequest { ticks: 5 }));
        mgr.send_command(BotCommand::Cancel {
            handle: h2,
            epoch: epoch2,
            execution_id: exec2,
        })
        .unwrap();

        let action = peer.join().unwrap();
        assert_eq!(action.bot_id, 1);
        assert!(action.has_movement && action.forward == 0.0);

        gw.shutdown();
        mgr.shutdown();
    }

    #[test]
    fn stalled_write_disconnects_and_reconnect_rejects_queued_old_actions() {
        let sock = TempSocket::new("blocked");
        let shm = TempShm::create("blocked");
        let listener = UnixListener::bind(&sock.path).unwrap();
        let info = shm.info();
        let peer = thread::spawn(move || {
            // Keep the first peer alive but never read another byte from it.
            let _stalled = accept_and_auth(&listener, info.clone());
            let mut fresh = accept_and_auth(&listener, info);
            fresh
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let frame = read_frame(&mut fresh).unwrap();
            assert_eq!(frame.msg_type, MessageType::BotActionFrame);
            v1::BotActionFrame::decode(frame.payload.as_slice()).unwrap()
        });
        let world = Arc::new(SharedWorld::default());
        let (tx, rx) = mpsc::sync_channel(16);
        let (etx, _events) = mpsc::sync_channel(16);
        let mut mgr =
            BotManager::new(EngineConfig::default(), Arc::clone(&world), tx.clone(), etx).unwrap();
        let mut gw = Gateway::new(rx, mgr.session_id(), world, mgr.router());
        let mut cfg = GatewayConfig::new(&sock.path, "secret-test-token");
        cfg.write_timeout = Duration::from_millis(100);
        gw.connect(&cfg, 1).unwrap();
        let action = |session_id, forward| ActionOutput {
            session_id,
            frame: v1::BotActionFrame {
                bot_id: 1,
                has_movement: true,
                forward,
                ..Default::default()
            },
        };
        // Exceed the socket send buffer without blocking this test thread on send.
        let mut large = action(1, 1.);
        large.frame.discrete_actions.push(v1::DiscreteAction {
            action: Some(v1::discrete_action::Action::SendChat(v1::SendChat {
                text: "x".repeat(4 << 20),
            })),
        });
        tx.send(large).unwrap();
        gw.disconnect_rx()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let start = std::time::Instant::now();
        let new_session = gw.disconnect_and_reset(&mut mgr).unwrap();
        gw.connect(&cfg, new_session).unwrap();
        tx.send(action(1, 1.)).unwrap();
        tx.send(action(new_session, 0.)).unwrap();
        let received = peer.join().unwrap();
        assert_eq!(received.bot_id, 1);
        assert!(received.has_movement && received.forward == 0.);
        eprintln!(
            "test peer disconnect notification to fresh stop: {:?}",
            start.elapsed()
        );
        gw.shutdown();
        mgr.shutdown();
    }

    #[test]
    fn pending_rpc_fails_promptly_on_disconnect_and_server_error() {
        let sock = TempSocket::new("rpc_err");
        let shm = TempShm::create("rpc_err");
        let listener = UnixListener::bind(&sock.path).unwrap();
        let shm_info = shm.info();

        let peer = thread::spawn(move || {
            let mut stream = accept_and_auth(&listener, shm_info);
            // First RPC: reply with an explicit ServerError frame.
            let r1 = read_frame(&mut stream).unwrap();
            assert_eq!(r1.msg_type, MessageType::BotList);
            let err_payload = v1::ErrorPayload {
                code: 404,
                message: "nope".to_string(),
            };
            let mut err_frame =
                Frame::response(MessageType::Error, r1.seq_id, err_payload.encode_to_vec());
            err_frame.flags |= crate::ipc::FLAG_IS_ERROR;
            write_frame(&mut stream, &err_frame).unwrap();

            // Second RPC: drop socket immediately without replying.
            let r2 = read_frame(&mut stream).unwrap();
            assert_eq!(r2.msg_type, MessageType::BotList);
            drop(stream);
        });

        let world = Arc::new(SharedWorld::default());
        let (actions_tx, actions_rx) = mpsc::sync_channel(16);
        let (events_tx, _events_rx) = mpsc::sync_channel(16);
        let mut mgr = BotManager::new(
            EngineConfig {
                workers: 1,
                max_pending_events_per_bot: 8,
            },
            Arc::clone(&world),
            actions_tx,
            events_tx,
        )
        .unwrap();
        let mut gw = Gateway::new(
            actions_rx,
            mgr.session_id(),
            Arc::clone(&world),
            mgr.router(),
        );
        let cfg = GatewayConfig::new(&sock.path, "secret-test-token");
        gw.connect(&cfg, mgr.current_session()).unwrap();

        match gw.list_bots() {
            Err(GatewayError::Client(ClientError::ServerError { code: 404, message })) => {
                assert_eq!(message, "nope");
            }
            other => panic!("expected ServerError, got {other:?}"),
        }

        // Second RPC fails promptly with Disconnected rather than waiting for 5s timeout.
        assert!(matches!(gw.list_bots(), Err(GatewayError::Disconnected)));
        assert_eq!(
            gw.disconnect_rx()
                .recv_timeout(Duration::from_secs(1))
                .unwrap(),
            DisconnectReason::Closed
        );

        peer.join().unwrap();
        gw.shutdown();
        mgr.shutdown();
    }
}
