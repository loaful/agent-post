mod events;
mod native;

use crate::{
    kernel::{self, Fault, Kind, Principal, Result},
    runtime::{Paths, euid, runtime_fault},
    store::Store,
    wire::{self, Hello, Id, Peer, Request},
};
use events::{CursorCodec, Fence, NEXT_POLL_MS, Stream, Subscribe};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env, io,
    os::unix::net::UnixListener,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    signal::unix::{SignalKind, signal},
    sync::mpsc,
    task::JoinSet,
};

const TICK: Duration = Duration::from_millis(20);
const OUTPUT_FRAMES: usize = 96;
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);

pub fn serve(listener: UnixListener, paths: &Paths) -> Result<u8> {
    listener.set_nonblocking(true).map_err(runtime_fault)?;
    let mut hub = Hub::open(paths)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(runtime_fault)?
        .block_on(async move {
            let listener = tokio::net::UnixListener::from_std(listener).map_err(runtime_fault)?;
            hub.run(listener).await
        })
}

type Connection = u64;

#[derive(Default)]
struct Presence {
    streams: HashMap<String, (Principal, usize)>,
    polls: HashMap<String, (Principal, Instant)>,
}

impl Presence {
    fn online(&self, who: &Principal) -> bool {
        self.streams.contains_key(who.as_str()) || self.polls.contains_key(who.as_str())
    }

    fn attach(&mut self, who: &Principal, stream: bool, store: &mut Store) -> Result<()> {
        if !self.online(who) {
            store.attached(who, kernel::now())?;
        }
        if stream {
            self.streams
                .entry(who.as_str().into())
                .or_insert_with(|| (who.clone(), 0))
                .1 += 1;
        } else {
            self.polls.insert(
                who.as_str().into(),
                (
                    who.clone(),
                    Instant::now() + Duration::from_millis(3 * NEXT_POLL_MS),
                ),
            );
        }
        Ok(())
    }

    fn end_stream(&mut self, who: &Principal, store: &mut Store) -> Result<()> {
        let Some((_, count)) = self.streams.get_mut(who.as_str()) else {
            return Err(Fault::new(
                Kind::Runtime,
                "An active stream has no presence record.",
            ));
        };
        *count -= 1;
        if *count == 0 {
            self.streams.remove(who.as_str());
            if !self.online(who) {
                store.detached(who, kernel::now())?;
            }
        }
        Ok(())
    }

    fn expire(&mut self, store: &mut Store) -> Result<()> {
        let now = Instant::now();
        let expired: Vec<_> = self
            .polls
            .values()
            .filter(|(_, end)| *end <= now)
            .cloned()
            .collect();
        for (who, end) in expired {
            self.polls.remove(who.as_str());
            if !self.online(&who) {
                let late = now.saturating_duration_since(end).as_millis() as i64;
                store.detached(&who, kernel::now().saturating_sub(late))?;
            }
        }
        Ok(())
    }
}

struct Channel {
    peer: Option<Peer>,
    streams: HashMap<Id, Stream>,
    output: mpsc::Sender<Outgoing>,
    broken: bool,
}

impl Channel {
    fn send(&mut self, value: Value, fence: Option<Fence>) {
        if self.output.try_send(Outgoing { value, fence }).is_err() {
            self.broken = true;
        }
    }
}

struct Outgoing {
    value: Value,
    fence: Option<Fence>,
}

impl Outgoing {
    fn live_value(self) -> Option<Value> {
        self.fence
            .as_ref()
            .is_none_or(Fence::live)
            .then_some(self.value)
    }
}

enum Input {
    Frame(Connection, Vec<u8>),
    Disconnected(Connection),
}

struct Hub {
    store: Store,
    codec: CursorCodec,
    channels: HashMap<Connection, Channel>,
    presence: Presence,
    identity: String,
    grace: i64,
    linger: Duration,
    stopped: bool,
}

impl Hub {
    fn open(paths: &Paths) -> Result<Self> {
        let mut store = Store::open(&paths.home.join("post.db"))?;
        store.boot(kernel::now())?;
        Ok(Self {
            codec: CursorCodec::new(&store.id()?, paths.identity()),
            store,
            channels: HashMap::new(),
            presence: Presence::default(),
            identity: paths.identity().into(),
            grace: duration_env("AGENT_POST_GRACE_MS", 10_000)?,
            linger: Duration::from_millis(duration_env("AGENT_POST_IDLE_MS", 30_000)? as u64),
            stopped: false,
        })
    }

    async fn run(&mut self, listener: tokio::net::UnixListener) -> Result<u8> {
        let (send, mut input) = mpsc::channel(192);
        let mut sockets = JoinSet::new();
        let mut next = 0;
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut stop = signal(SignalKind::terminate()).map_err(runtime_fault)?;
        let mut interrupt = signal(SignalKind::interrupt()).map_err(runtime_fault)?;
        let mut idle = None;
        let code = loop {
            tokio::select! {
                _ = stop.recv() => break 143,
                _ = interrupt.recv() => break 130,
                accepted = listener.accept() => {
                    let (socket,_) = accepted.map_err(runtime_fault)?;
                    if !socket.peer_cred().is_ok_and(|cred|cred.uid() == euid()) { continue; }
                    next += 1;
                    let (out,frames) = mpsc::channel(OUTPUT_FRAMES);
                    sockets.spawn(socket_task(socket,next,send.clone(),frames));
                    self.channels.insert(next,Channel {peer:None,streams:HashMap::new(),output:out,broken:false});
                    idle = None;
                }
                incoming = input.recv() => {
                    self.timers()?;
                    match incoming {
                        Some(Input::Frame(id,line)) => self.frame(id,&line)?,
                        Some(Input::Disconnected(id)) => self.disconnect(id)?,
                        None => break 0,
                    }
                    if self.stopped { break 0; }
                    self.flush()?;
                }
                _ = sockets.join_next(), if !sockets.is_empty() => {}
                _ = tick.tick() => {
                    self.timers()?;
                    self.flush()?;
                    if self.channels.is_empty() && self.store.next_notice()?.is_none() && self.presence.polls.is_empty() {
                        if idle.get_or_insert_with(Instant::now).elapsed()>=self.linger { break 0; }
                    } else { idle = None; }
                }
            }
        };
        drop(listener);
        self.store.boot(kernel::now())?;
        self.channels.clear();
        let drain = async { while sockets.join_next().await.is_some() {} };
        let _ = tokio::time::timeout(WRITE_TIMEOUT, drain).await;
        Ok(code)
    }

    fn timers(&mut self) -> Result<()> {
        self.presence.expire(&mut self.store)?;
        self.store.depart_due(kernel::now(), self.grace)
    }

    fn disconnect(&mut self, id: Connection) -> Result<()> {
        if let Some(mut connection) = self.channels.remove(&id) {
            for (_, stream) in connection.streams.drain() {
                stream.fence.cancel();
                if let Some(who) = connection
                    .peer
                    .as_ref()
                    .and_then(|peer| stream.topic.host(peer))
                {
                    self.presence.end_stream(who, &mut self.store)?;
                }
            }
        }
        Ok(())
    }

    fn frame(&mut self, connection_id: Connection, line: &[u8]) -> Result<()> {
        let Some(mut channel) = self.channels.remove(&connection_id) else {
            return Ok(());
        };
        match Request::decode(line) {
            Ok(request) => self.request(&mut channel, request),
            Err(error) => channel.send(error, None),
        }
        self.channels.insert(connection_id, channel);
        Ok(())
    }

    fn request(&mut self, channel: &mut Channel, request: Request) {
        let Some(id) = request.id else {
            if request.method == "notifications/cancelled"
                && let Err(_error) = self.cancel(channel, request.params)
            {
                channel.broken = true;
            }
            return;
        };
        if channel.streams.contains_key(&id) {
            channel.send(
                wire::fault(
                    &id,
                    &Fault::new(Kind::Conflict, "The request ID already owns a stream."),
                    false,
                ),
                None,
            );
            return;
        }
        let mut params = request.params;
        if request.method.starts_with("events/") {
            if let Some(error) = events::check_version(&params, &id) {
                channel.send(error, None);
                return;
            }
            if let Some(params) = params.as_object_mut() {
                params.remove("_meta");
            }
        }
        let outcome = self.respond(channel, &id, &request.method, params);
        match outcome {
            Ok(Some(data)) => {
                let response = wire::result(&id, data);
                if serde_json::to_vec(&response).is_ok_and(|frame| frame.len() < wire::FRAME_BYTES)
                {
                    channel.send(response, None);
                } else {
                    channel.send(
                        wire::fault(
                            &id,
                            &Fault::usage(
                                "The result exceeds the frame limit. Request a smaller page.",
                            ),
                            false,
                        ),
                        None,
                    );
                }
            }
            Ok(None) => {}
            Err(error) => channel.send(
                wire::fault(&id, &error, request.method.starts_with("events/")),
                None,
            ),
        }
    }

    fn respond(
        &mut self,
        channel: &mut Channel,
        id: &Id,
        method: &str,
        args: Value,
    ) -> Result<Option<Value>> {
        if method == "hello" {
            if channel.peer.is_some() {
                return Err(Fault::new(
                    Kind::Conflict,
                    "The connection role is already bound.",
                ));
            }
            let peer = wire::params::<Hello>(args)?.bind(&self.identity)?;
            let role = peer.role;
            channel.peer = Some(peer);
            return Ok(Some(json!({"generation":wire::GENERATION,"role":role})));
        }
        let peer = channel.peer.as_ref().ok_or_else(|| {
            Fault::new(
                Kind::PermissionDenied,
                "The connection requires native hello first.",
            )
        })?;
        match method {
            "rpc.discover" => Ok(Some(wire::openrpc())),
            "server/discover" => Ok(Some(events::discovery())),
            "events/list" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct List {
                    cursor: Option<String>,
                }
                let args = wire::params::<List>(args)?;
                if args.cursor.is_some() {
                    return Err(Fault::usage("events/list has only one page."));
                }
                Ok(Some(events::list(peer.role)))
            }
            "events/subscribe" | "events/unsubscribe" => Err(Fault::new(
                Kind::Unsupported,
                "Webhook event delivery is unsupported.",
            )),
            "events/poll" | "events/stream" => {
                let push = method == "events/stream";
                let request = wire::params::<Subscribe>(args)?.resolve(peer, push)?;
                if !push {
                    let result = self.codec.poll(&self.store, &request)?;
                    if let Some(who) = request.topic.host(peer) {
                        self.presence.attach(who, false, &mut self.store)?;
                    }
                    return Ok(Some(result));
                }
                let (position, truncated) = self.codec.resolve(&self.store, &request)?;
                if let Some(who) = request.topic.host(peer) {
                    self.presence.attach(who, true, &mut self.store)?;
                }
                let stream = Stream {
                    topic: request.topic,
                    position,
                    max_age_ms: request.max_age_ms,
                    heartbeat: Duration::from_millis(request.heartbeat_ms),
                    last_sent: Instant::now(),
                    fence: Fence::fresh(),
                };
                channel.send(
                    self.codec.active(&stream, id, truncated),
                    Some(stream.fence.clone()),
                );
                channel.streams.insert(id.clone(), stream);
                Ok(None)
            }
            _ if method.starts_with("ap.") => self.native(peer, method, args).map(Some),
            _ => Err(Fault::new(Kind::Unsupported, "Method not found.")),
        }
    }

    fn cancel(&mut self, channel: &mut Channel, args: Value) -> Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Cancel {
            request_id: Id,
        }
        let Ok(params) = wire::params::<Cancel>(args) else {
            return Ok(());
        };
        if let Some(stream) = channel.streams.remove(&params.request_id) {
            stream.fence.cancel();
            if let Some(who) = channel
                .peer
                .as_ref()
                .and_then(|peer| stream.topic.host(peer))
            {
                self.presence.end_stream(who, &mut self.store)?;
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        let mut close = Vec::new();
        for (&connection, channel) in &mut self.channels {
            for (id, stream) in &mut channel.streams {
                if channel.broken {
                    break;
                }
                let frames = stream_frames(&self.codec, &self.store, id, stream)?;
                for frame in frames {
                    if channel
                        .output
                        .try_send(Outgoing {
                            value: frame,
                            fence: Some(stream.fence.clone()),
                        })
                        .is_err()
                    {
                        channel.broken = true;
                        break;
                    }
                }
            }
            if channel.broken {
                close.push(connection);
            }
        }
        for connection in close {
            self.disconnect(connection)?;
        }
        Ok(())
    }
}

fn stream_frames(
    codec: &CursorCodec,
    store: &Store,
    id: &Id,
    stream: &mut Stream,
) -> Result<Vec<Value>> {
    let mut frames = Vec::new();
    while stream.position < store.head()? {
        let batch = codec.batch(store, &stream.topic, stream.position, stream.max_age_ms, 64)?;
        stream.position = batch.position;
        if batch.truncated {
            frames.push(codec.active(stream, id, true));
            break;
        }
        for mut event in batch.events {
            event["_meta"] = events::correlation(id);
            frames.push(wire::notification("notifications/events/event", event));
        }
        if !batch.more || frames.len() >= 64 {
            break;
        }
    }
    if frames.is_empty() && stream.last_sent.elapsed() >= stream.heartbeat {
        frames.push(codec.heartbeat(stream, id));
    }
    if !frames.is_empty() {
        stream.last_sent = Instant::now();
    }
    Ok(frames)
}

fn duration_env(name: &str, default: i64) -> Result<i64> {
    match env::var(name) {
        Ok(value) => value
            .parse()
            .ok()
            .filter(|n| (1..=3_600_000).contains(n))
            .ok_or_else(|| {
                Fault::usage(format!("Set {name} to milliseconds between 1 and 3600000."))
            }),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(_) => Err(Fault::usage(format!(
            "Set {name} to an ASCII duration in milliseconds."
        ))),
    }
}

async fn read_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
) -> io::Result<bool> {
    line.clear();
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return if line.is_empty() {
                Ok(false)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        let end = buf.iter().position(|&byte| byte == b'\n');
        let size = end.map_or(buf.len(), |index| index + 1);
        wire::append_frame(line, &buf[..size])?;
        reader.consume(size);
        if end.is_some() {
            return Ok(true);
        }
    }
}

async fn socket_task(
    socket: UnixStream,
    id: Connection,
    input: mpsc::Sender<Input>,
    mut outgoing: mpsc::Receiver<Outgoing>,
) {
    let (read, mut write) = socket.into_split();
    let incoming = async {
        let mut reader = BufReader::new(read);
        let mut frame = Vec::new();
        while matches!(read_frame(&mut reader, &mut frame).await, Ok(true)) {
            if input
                .send(Input::Frame(id, std::mem::take(&mut frame)))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = input.send(Input::Disconnected(id)).await;
    };
    let output = async {
        while let Some(frame) = outgoing.recv().await {
            let Some(value) = frame.live_value() else {
                continue;
            };
            let mut line = serde_json::to_vec(&value).expect("Value is serializable");
            line.push(b'\n');
            if !matches!(
                tokio::time::timeout(WRITE_TIMEOUT, write.write_all(&line)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
    };
    tokio::pin!(incoming, output);
    tokio::select! {
        _ = &mut incoming => output.await,
        _ = &mut output => { let _ = input.send(Input::Disconnected(id)).await; }
    }
}
